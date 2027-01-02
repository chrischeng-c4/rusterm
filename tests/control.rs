//! End-to-end integration tests for Rusterm's Unix-socket control plane and
//! workspace/worktree discovery.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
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

#[path = "support/rusterm_bin.rs"]
mod rusterm_bin;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rusterm-ctl-it-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(fs::canonicalize(&dir).expect("canonicalize temp dir"))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_repo(dir: &Path, branch: &str) {
    fs::create_dir_all(dir).expect("mkdir repo");
    run_git(dir, &["init", "-b", branch]);
    fs::write(dir.join("README.md"), "hello\n").expect("write README");
    run_git(dir, &["add", "README.md"]);
    run_git(
        dir,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "init",
        ],
    );
}

struct ControlWindow {
    harness: Harness,
    socket: PathBuf,
}

impl ControlWindow {
    fn open(label: &str, file: Option<PathBuf>) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let socket = PathBuf::from(format!(
            "/tmp/rusterm-ctl-it-{label}-{}-{n}.sock",
            std::process::id()
        ));
        let _ = fs::remove_file(&socket);
        let sock_for_app = socket.clone();
        let harness = Harness::open(1000., 600., move |wake| {
            rusterm::sign_in_env_of_the_next_window(
                vec![home::home().join(".local/bin")],
                Duration::from_secs(12),
            );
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
                file,
                sock_for_app,
            )
        });
        Self { harness, socket }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let sock = self.socket.clone();
        let method = method.to_owned();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let res = send_request(&sock, &method, params);
            let _ = tx.send(res);
        });
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(res) = rx.try_recv() {
                return res;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for control RPC response"
            );
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn rpc_ok(&mut self, method: &str, params: Value) -> Value {
        self.rpc(method, params)
            .unwrap_or_else(|err| panic!("RPC {method} failed: {err}"))
    }

    fn wait_screen_contains(&mut self, session_id: u64, needle: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut last_text = String::new();
        while Instant::now() < deadline {
            let res = self.rpc_ok("tab.read", json!({ "session_id": session_id, "lines": 80 }));
            let text = res["text"].as_str().unwrap_or("").to_owned();
            if text.contains(needle) {
                return res;
            }
            last_text = text;
            self.harness.take_wake(Duration::from_millis(20));
        }
        panic!(
            "timed out waiting for session {session_id} screen to contain {needle:?};\nlast screen:\n{last_text}"
        );
    }
}

#[test]
fn full_rpc_round_trip_workspaces_tabs_read_send_focus_close() {
    let tmp = TempDir::new("roundtrip");
    let group_dir = tmp.path().join("platform-group");
    let api_dir = group_dir.join("api");
    let web_dir = group_dir.join("web");
    init_repo(&api_dir, "main");
    init_repo(&web_dir, "develop");

    let store_file = tmp.path().join("workspaces.json");
    let mut win = ControlWindow::open("roundtrip", Some(store_file));

    // Initial workspace.list has default "home" workspace.
    let list0 = win.rpc_ok("workspace.list", json!({}));
    assert_eq!(list0["workspaces"].as_array().unwrap().len(), 1);
    assert_eq!(list0["workspaces"][0]["name"], "home");
    assert_eq!(list0["workspaces"][0]["selected"], true);

    // workspace.create with Group directory.
    let created = win.rpc_ok(
        "workspace.create",
        json!({
            "folder": group_dir.to_string_lossy(),
            "name": "platform",
            "select": true,
        }),
    );
    assert_eq!(created["index"], 1);
    assert_eq!(created["name"], "platform");
    assert_eq!(created["kind"], "group");
    assert_eq!(created["selected"], true);
    assert_eq!(created["tab_count"], 1);

    // workspace.select by name then back by 0-based index.
    let sel_home = win.rpc_ok("workspace.select", json!({ "workspace": "home" }));
    assert_eq!(sel_home["name"], "home");
    assert_eq!(sel_home["selected"], true);

    let sel_plat = win.rpc_ok("workspace.select", json!({ "workspace": 1 }));
    assert_eq!(sel_plat["name"], "platform");
    assert_eq!(sel_plat["selected"], true);

    // workspace.discover reports group with 2 child repos.
    let disc = win.rpc_ok("workspace.discover", json!({ "workspace": "platform" }));
    assert_eq!(disc["kind"], "group");
    let repos = disc["repos"].as_array().unwrap();
    assert_eq!(repos.len(), 2);
    assert_eq!(repos[0]["name"], "api");
    assert_eq!(repos[0]["branch"], "main");
    assert_eq!(repos[1]["name"], "web");
    assert_eq!(repos[1]["branch"], "develop");

    // tab.open in api repo with initial command.
    let api_tab = win.rpc_ok(
        "tab.open",
        json!({
            "workspace": "platform",
            "cwd": api_dir.to_string_lossy(),
            "cmd": "echo rusterm_ctl_ok",
            "focus": true,
        }),
    );
    assert_eq!(api_tab["reused"], false);
    assert_eq!(api_tab["workspace"], "platform");
    assert_eq!(api_tab["branch"], "main");
    let api_sid = api_tab["session_id"].as_u64().unwrap();

    // tab.read sees command output.
    let read_res = win.wait_screen_contains(api_sid, "rusterm_ctl_ok");
    assert_eq!(read_res["session_id"], api_sid);
    assert!(!read_res["lines"].as_array().unwrap().is_empty());

    // workspace.discover enriches api with open_session_ids.
    let disc2 = win.rpc_ok("workspace.discover", json!({ "workspace": "platform" }));
    let api_open: Vec<u64> = disc2["repos"][0]["open_session_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap())
        .collect();
    assert!(
        api_open.contains(&api_sid),
        "expected {api_sid} in {api_open:?}"
    );

    // tab.open with reuse_existing: true returns the existing tab.
    let reused = win.rpc_ok(
        "tab.open",
        json!({
            "workspace": "platform",
            "cwd": api_dir.to_string_lossy(),
            "reuse_existing": true,
            "focus": true,
        }),
    );
    assert_eq!(reused["reused"], true);
    assert_eq!(reused["session_id"], api_sid);

    // tab.open with focus: false starts PTY immediately in the background.
    let bg_tab = win.rpc_ok(
        "tab.open",
        json!({
            "workspace": "platform",
            "cwd": web_dir.to_string_lossy(),
            "cmd": "echo bg_tab_ran",
            "focus": false,
        }),
    );
    assert_eq!(bg_tab["reused"], false);
    assert_eq!(bg_tab["branch"], "develop");
    let bg_sid = bg_tab["session_id"].as_u64().unwrap();
    assert_ne!(bg_sid, api_sid);

    // Background tab ran its command without stealing focus.
    win.wait_screen_contains(bg_sid, "bg_tab_ran");
    let api_status = win.rpc_ok("tab.status", json!({ "session_id": api_sid }));
    assert_eq!(api_status["active"], true);
    let bg_status = win.rpc_ok("tab.status", json!({ "session_id": bg_sid }));
    assert_eq!(bg_status["active"], false);
    assert_eq!(bg_status["branch"], "develop");

    // tab.send writes input to the background tab.
    let sent = win.rpc_ok(
        "tab.send",
        json!({
            "session_id": bg_sid,
            "text": "echo sent_via_rpc",
            "enter": true,
        }),
    );
    assert_eq!(sent["sent"], true);
    win.wait_screen_contains(bg_sid, "sent_via_rpc");

    // tab.focus activates bg_sid.
    let focused = win.rpc_ok("tab.focus", json!({ "session_id": bg_sid }));
    assert_eq!(focused["active"], true);
    let api_status2 = win.rpc_ok("tab.status", json!({ "session_id": api_sid }));
    assert_eq!(api_status2["active"], false);

    // tab.list filtered vs all.
    let plat_tabs = win.rpc_ok("tab.list", json!({ "workspace": "platform" }));
    assert_eq!(plat_tabs["tabs"].as_array().unwrap().len(), 3);
    let all_tabs = win.rpc_ok("tab.list", json!({}));
    assert_eq!(all_tabs["tabs"].as_array().unwrap().len(), 4);

    // tab.close removes the tab and frees its session_id.
    let closed = win.rpc_ok("tab.close", json!({ "session_id": bg_sid }));
    assert_eq!(closed["closed"], true);
    assert!(win
        .rpc("tab.status", json!({ "session_id": bg_sid }))
        .is_err());
    let plat_tabs_after = win.rpc_ok("tab.list", json!({ "workspace": "platform" }));
    assert_eq!(plat_tabs_after["tabs"].as_array().unwrap().len(), 2);
}

#[test]
fn tab_open_worktree_creates_sibling_and_discovers_open_session() {
    let tmp = TempDir::new("worktree");
    let repo_dir = tmp.path().join("sample-chain-platform");
    init_repo(&repo_dir, "main");

    let mut win = ControlWindow::open("worktree", None);
    let ws = win.rpc_ok(
        "workspace.create",
        json!({
            "folder": repo_dir.to_string_lossy(),
            "name": "scp",
        }),
    );
    assert_eq!(ws["kind"], "repo");

    let wt_tab = win.rpc_ok(
        "tab.open",
        json!({
            "workspace": "scp",
            "worktree": "m3-inventory",
            "cmd": "pwd",
        }),
    );
    assert_eq!(wt_tab["reused"], false);
    assert_eq!(wt_tab["branch"], "m3-inventory");
    let wt_sid = wt_tab["session_id"].as_u64().unwrap();
    let expected_wt = tmp.path().join("sample-chain-platform-wt/m3-inventory");
    assert_eq!(PathBuf::from(wt_tab["path"].as_str().unwrap()), expected_wt);
    win.wait_screen_contains(wt_sid, "sample-chain-platform-wt/m3-inventory");

    // Discovery shows both main and linked worktree with open_session_ids populated.
    let disc = win.rpc_ok("workspace.discover", json!({ "workspace": "scp" }));
    assert_eq!(disc["kind"], "repo");
    let wts = disc["worktrees"].as_array().unwrap();
    assert_eq!(wts.len(), 2);
    assert_eq!(wts[0]["is_main"], true);
    assert_eq!(wts[1]["is_main"], false);
    assert_eq!(wts[1]["name"], "m3-inventory");
    assert_eq!(wts[1]["branch"], "m3-inventory");
    let open_ids: Vec<u64> = wts[1]["open_session_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap())
        .collect();
    assert!(open_ids.contains(&wt_sid), "open_ids: {open_ids:?}");

    // Second call with worktree + reuse_existing is idempotent and reuses the tab.
    let reused = win.rpc_ok(
        "tab.open",
        json!({
            "workspace": "scp",
            "worktree": "m3-inventory",
            "reuse_existing": true,
        }),
    );
    assert_eq!(reused["reused"], true);
    assert_eq!(reused["session_id"], wt_sid);
}

#[test]
fn env_vars_are_injected_and_bracketed_paste_works() {
    let tmp = TempDir::new("env-paste");
    let mut win = ControlWindow::open("env-paste", None);
    let expected_sock = win.socket.to_string_lossy().into_owned();

    let ws = win.rpc_ok(
        "workspace.create",
        json!({
            "folder": tmp.path().to_string_lossy(),
            "name": "env-ws",
        }),
    );
    let sid = ws["session_id"].as_u64().unwrap();

    win.rpc_ok(
        "tab.send",
        json!({
            "session_id": sid,
            "text": "printf 'ENV:%s|%s|%s\\n' \"$RUSTERM_SOCKET\" \"$RUSTERM_WORKSPACE\" \"$RUSTERM_SESSION_ID\"; test \"$RUSTERM_TAB_SOCKET\" = \"$RUSTERM_SOCKET\" && echo OWNER_OK",
            "enter": true,
        }),
    );
    let expected_line = format!("ENV:{expected_sock}|env-ws|{sid}");
    win.wait_screen_contains(sid, &expected_line);
    win.wait_screen_contains(sid, "\nOWNER_OK");

    // Test paste: true wraps text in bracketed paste markers (\x1b[200~ ... \x1b[201~).
    let paste_tab = win.rpc_ok(
        "tab.open",
        json!({
            "workspace": "env-ws",
            "cmd": "stty -echo -icanon; echo READY_PASTE; exec cat -v",
        }),
    );
    let paste_sid = paste_tab["session_id"].as_u64().unwrap();
    win.wait_screen_contains(paste_sid, "READY_PASTE");

    win.rpc_ok(
        "tab.send",
        json!({
            "session_id": paste_sid,
            "text": "hello paste",
            "enter": false,
            "paste": true,
        }),
    );
    win.wait_screen_contains(paste_sid, "^[[200~hello paste^[[201~");
}

#[test]
fn mcp_serve_io_end_to_end_against_live_control_socket() {
    use std::io::Cursor;

    let tmp = TempDir::new("mcp-e2e");
    let group_dir = tmp.path().join("mcp-group");
    let svc_dir = group_dir.join("service-a");
    init_repo(&svc_dir, "main");

    let mut win = ControlWindow::open("mcp-e2e", None);
    let _ws = win.rpc_ok(
        "workspace.create",
        json!({
            "folder": group_dir.to_string_lossy(),
            "name": "mcp-ws",
            "select": true,
        }),
    );

    let mcp_call = |win: &mut ControlWindow, req: Value| -> Value {
        let sock = win.socket.clone();
        let mut input = serde_json::to_string(&req).expect("encode mcp request");
        input.push('\n');
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut out = Vec::new();
            let res = rusterm::mcp::serve_io(Cursor::new(input.into_bytes()), &mut out, &sock)
                .map(|()| String::from_utf8(out).expect("utf-8 mcp output"));
            let _ = tx.send(res);
        });
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(res) = rx.try_recv() {
                let raw = res.expect("serve_io ok");
                let line = raw.lines().next().expect("single JSON-RPC response line");
                return serde_json::from_str(line).expect("valid JSON-RPC response");
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for MCP serve_io response"
            );
            win.harness.take_wake(Duration::from_millis(10));
        }
    };

    // 1. tools/list advertises tab controls. Hive stays hidden by default.
    let list_resp = mcp_call(
        &mut win,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    );
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 30);
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"rusterm_update_workspace"));
    assert!(names.contains(&"rusterm_pin_workspace"));
    assert!(names.contains(&"rusterm_sort_workspaces"));
    assert!(names.contains(&"rusterm_discover_workspace"));
    assert!(names.contains(&"rusterm_open_tab"));
    assert!(names.contains(&"rusterm_pin_tab"));
    assert!(names.contains(&"rusterm_move_tab"));
    assert!(names.contains(&"rusterm_sort_tabs"));
    assert!(names.contains(&"rusterm_read_screen"));
    assert!(names.contains(&"rusterm_close_tab"));

    // 2. rusterm_discover_workspace returns the group + service-a repo.
    let disc_resp = mcp_call(
        &mut win,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "rusterm_discover_workspace",
                "arguments": { "workspace": "mcp-ws" }
            }
        }),
    );
    assert_eq!(disc_resp["result"]["isError"], false);
    let disc_text = disc_resp["result"]["content"][0]["text"].as_str().unwrap();
    let disc_json: Value = serde_json::from_str(disc_text).expect("discover JSON");
    assert_eq!(disc_json["kind"], "group");
    assert_eq!(disc_json["repos"][0]["name"], "service-a");
    assert_eq!(disc_json["repos"][0]["branch"], "main");

    // 3. rusterm_open_tab opens a tab in service-a with cmd.
    let open_resp = mcp_call(
        &mut win,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "rusterm_open_tab",
                "arguments": {
                    "workspace": "mcp-ws",
                    "cwd": svc_dir.to_string_lossy(),
                    "cmd": "echo rusterm_mcp_e2e_ok"
                }
            }
        }),
    );
    assert_eq!(open_resp["result"]["isError"], false);
    let open_json: Value =
        serde_json::from_str(open_resp["result"]["content"][0]["text"].as_str().unwrap())
            .expect("open_tab JSON");
    let sid = open_json["session_id"].as_u64().unwrap();
    assert_eq!(open_json["workspace"], "mcp-ws");
    assert_eq!(open_json["branch"], "main");

    // 4. rusterm_read_screen sees the command output as plain screen text.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut last_screen = String::new();
    let mut saw_marker = false;
    while Instant::now() < deadline {
        let read_resp = mcp_call(
            &mut win,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "rusterm_read_screen",
                    "arguments": { "session_id": sid, "lines": 80 }
                }
            }),
        );
        assert_eq!(read_resp["result"]["isError"], false);
        let text = read_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        if text.contains("rusterm_mcp_e2e_ok") {
            saw_marker = true;
            break;
        }
        last_screen = text;
        win.harness.take_wake(Duration::from_millis(20));
    }
    assert!(
        saw_marker,
        "timed out waiting for MCP rusterm_read_screen output;\nlast:\n{last_screen}"
    );

    // 5. rusterm_close_tab closes the session and subsequent status returns isError: true.
    let close_resp = mcp_call(
        &mut win,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "rusterm_close_tab",
                "arguments": { "session_id": sid }
            }
        }),
    );
    assert_eq!(close_resp["result"]["isError"], false);
    let close_json: Value =
        serde_json::from_str(close_resp["result"]["content"][0]["text"].as_str().unwrap())
            .expect("close_tab JSON");
    assert_eq!(close_json["closed"], true);

    let missing_resp = mcp_call(
        &mut win,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "rusterm_tab_status",
                "arguments": { "session_id": sid }
            }
        }),
    );
    assert_eq!(missing_resp["result"]["isError"], true);

    // 6. rusterm_update_workspace updates the workspace name and folder via MCP.
    let new_dir = tmp.path().join("mcp-renamed-dir");
    init_repo(&new_dir, "main");
    let update_resp = mcp_call(
        &mut win,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "rusterm_update_workspace",
                "arguments": {
                    "workspace": "mcp-ws",
                    "name": "mcp-updated",
                    "folder": new_dir.to_string_lossy()
                }
            }
        }),
    );
    assert_eq!(update_resp["result"]["isError"], false);
    let update_json: Value = serde_json::from_str(
        update_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .expect("update_workspace JSON");
    assert_eq!(update_json["name"], "mcp-updated");
    assert_eq!(update_json["folder"], new_dir.to_string_lossy().as_ref());
    assert_eq!(update_json["kind"], "repo");
}

#[test]
fn workspace_update_rpc_validates_updates_and_persists_without_disturbing_tabs() {
    let tmp = TempDir::new("ws-update");
    let dir_a = tmp.path().join("alpha-folder");
    let dir_b = tmp.path().join("beta-repo");
    fs::create_dir_all(&dir_a).unwrap();
    init_repo(&dir_b, "main");
    let store_file = tmp.path().join("workspaces.json");

    let mut win = ControlWindow::open("ws-update", Some(store_file.clone()));
    let created = win.rpc_ok(
        "workspace.create",
        json!({
            "folder": dir_a.to_string_lossy(),
            "name": "original",
            "select": true,
        }),
    );
    let orig_sid = created["session_id"].as_u64().unwrap();
    assert_eq!(created["kind"], "folder");

    // Requires at least one of name or folder.
    let err = win
        .rpc("workspace.update", json!({ "workspace": "original" }))
        .unwrap_err();
    assert!(err.contains("at least one"), "{err}");

    // Invalid folder is rejected without mutating state.
    let missing = tmp.path().join("no-such-dir");
    assert!(win
        .rpc(
            "workspace.update",
            json!({ "workspace": "original", "folder": missing.to_string_lossy() })
        )
        .is_err());

    // Update folder only (defaults to selected workspace) -> keeps existing name and updates kind.
    let updated = win.rpc_ok(
        "workspace.update",
        json!({ "folder": dir_b.to_string_lossy() }),
    );
    assert_eq!(updated["index"], 1);
    assert_eq!(updated["name"], "original");
    assert_eq!(updated["folder"], dir_b.to_string_lossy().as_ref());
    assert_eq!(updated["kind"], "repo");
    assert_eq!(updated["tab_count"], 1);

    // Existing running tab is untouched and still responds to tab.status.
    let status = win.rpc_ok("tab.status", json!({ "session_id": orig_sid }));
    assert_eq!(status["session_id"], orig_sid);

    // Update name explicitly to "" -> derives basename from updated folder ("beta-repo").
    let derived = win.rpc_ok("workspace.update", json!({ "workspace": 1, "name": "" }));
    assert_eq!(derived["name"], "beta-repo");
    assert_eq!(derived["folder"], dir_b.to_string_lossy().as_ref());

    // Update name to a custom value.
    let renamed = win.rpc_ok(
        "workspace.update",
        json!({ "workspace": "beta-repo", "name": "  Renamed Repo  " }),
    );
    assert_eq!(renamed["name"], "Renamed Repo");

    // Verify persistence to workspaces.json.
    let deadline = Instant::now() + Duration::from_secs(10);
    let expected_folder = dir_b.to_string_lossy().into_owned();
    loop {
        if let Ok(bytes) = fs::read(&store_file) {
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                if val["workspaces"][1]["name"] == "Renamed Repo"
                    && val["workspaces"][1]["folder"] == expected_folder
                {
                    break;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for workspace.update persistence"
        );
        win.harness.take_wake(Duration::from_millis(10));
    }
}

#[test]
fn rpc_tab_pin_reorders_reports_in_list_and_blocks_close() {
    let mut win = ControlWindow::open("tab-pin", None);
    let opened = win.rpc_ok("tab.open", json!({ "focus": true }));
    let sid1 = opened["session_id"].as_u64().unwrap();

    // Initially unpinned.
    let list = win.rpc_ok("tab.list", json!({}));
    let tabs = list["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 2);
    assert_eq!(tabs[0]["pinned"], false);
    assert_eq!(tabs[1]["pinned"], false);
    assert_eq!(tabs[1]["session_id"], sid1);

    // Pin second tab -> moves to index 0 with pinned: true.
    let pinned = win.rpc_ok("tab.pin", json!({ "session_id": sid1, "pinned": true }));
    assert_eq!(pinned["session_id"], sid1);
    assert_eq!(pinned["pinned"], true);
    assert_eq!(pinned["index"], 0);

    // tab.close must refuse pinned tab.
    let close_err = win
        .rpc("tab.close", json!({ "session_id": sid1 }))
        .unwrap_err();
    assert!(
        close_err.contains("pinned"),
        "expected pinned error, got: {close_err}"
    );

    // Toggle (omit pinned) -> unpins tab.
    let toggled = win.rpc_ok("tab.pin", json!({ "session_id": sid1 }));
    assert_eq!(toggled["pinned"], false);

    // Now tab.close succeeds.
    let closed = win.rpc_ok("tab.close", json!({ "session_id": sid1 }));
    assert_eq!(closed["closed"], true);
}

#[test]
fn rpc_workspace_and_tab_pin_move_sort_enforce_strict_partition() {
    let tmp = TempDir::new("ws-tab-sort");
    let d10 = tmp.path().join("qa-10");
    let d2 = tmp.path().join("qa-2");
    let d1 = tmp.path().join("qa-1");
    let dev = tmp.path().join("devops");
    for d in [&d10, &d2, &d1, &dev] {
        fs::create_dir_all(d).unwrap();
    }

    let mut win = ControlWindow::open("ws-tab-sort", None);
    for (dir, name) in [(&d10, "qa-10"), (&d2, "qa-2"), (&dev, "devops")] {
        win.rpc_ok(
            "workspace.create",
            json!({ "folder": dir.to_string_lossy(), "name": name, "select": false }),
        );
    }

    // Pin "devops" -> moves to index 0; list reports workspace_sort, pinned, tab_sort.
    let pinned_ws = win.rpc_ok(
        "workspace.pin",
        json!({ "workspace": "devops", "pinned": true }),
    );
    assert_eq!(pinned_ws["index"], 0);
    assert_eq!(pinned_ws["pinned"], true);

    // Moving unpinned workspace into pinned index 0 is rejected.
    assert!(win
        .rpc(
            "workspace.move",
            json!({ "workspace": "qa-10", "index": 0 })
        )
        .is_err());

    // Sort workspaces by name -> pinned "devops" stays at 0; unpinned are ["home", "qa-2", "qa-10"].
    let sorted_ws = win.rpc_ok("workspace.sort", json!({ "order": "name" }));
    assert_eq!(sorted_ws["workspace_sort"], "name");
    let ws_names: Vec<&str> = sorted_ws["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap())
        .collect();
    assert_eq!(ws_names, vec!["devops", "home", "qa-2", "qa-10"]);

    // workspace.list reports workspace_sort: "name", pinned, and tab_sort.
    let listed = win.rpc_ok("workspace.list", json!({}));
    assert_eq!(listed["workspace_sort"], "name");
    assert_eq!(listed["workspaces"][0]["pinned"], true);
    assert_eq!(listed["workspaces"][0]["tab_sort"], "manual");

    // Manual move in unpinned zone switches workspace_sort back to "manual".
    let moved_ws = win.rpc_ok(
        "workspace.move",
        json!({ "workspace": "qa-10", "delta": -1 }),
    );
    assert_eq!(moved_ws["moved"], true);
    assert_eq!(moved_ws["index"], 2);
    assert_eq!(moved_ws["workspace_sort"], "manual");

    // Open tabs in "qa-10" (qa-10, qa-2, qa-1), pin the first tab, sort tabs by name.
    let t2 = win.rpc_ok(
        "tab.open",
        json!({ "workspace": "qa-10", "cwd": d2.to_string_lossy(), "focus": false }),
    );
    let t1 = win.rpc_ok(
        "tab.open",
        json!({ "workspace": "qa-10", "cwd": d1.to_string_lossy(), "focus": false }),
    );
    let sid2 = t2["session_id"].as_u64().unwrap();
    let sid1 = t1["session_id"].as_u64().unwrap();

    // Pin initial qa-10 tab (tab 0 of qa-10).
    let ms10_tabs = win.rpc_ok("tab.list", json!({ "workspace": "qa-10" }));
    let sid0 = ms10_tabs["tabs"][0]["session_id"].as_u64().unwrap();
    win.rpc_ok("tab.pin", json!({ "session_id": sid0, "pinned": true }));

    // Sort tabs by name -> pinned qa-10 stays at 0; unpinned become qa-1 (1), qa-2 (2).
    let sorted_tabs = win.rpc_ok("tab.sort", json!({ "workspace": "qa-10", "order": "name" }));
    assert_eq!(sorted_tabs["tab_sort"], "name");
    let tab_sids: Vec<u64> = sorted_tabs["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["session_id"].as_u64().unwrap())
        .collect();
    assert_eq!(tab_sids, vec![sid0, sid1, sid2]);

    // Moving unpinned tab into pinned index 0 fails.
    assert!(win
        .rpc("tab.move", json!({ "session_id": sid2, "index": 0 }))
        .is_err());

    // Moving unpinned tab left within unpinned zone switches tab_sort back to manual.
    let moved_tab = win.rpc_ok("tab.move", json!({ "session_id": sid2, "delta": -1 }));
    assert_eq!(moved_tab["moved"], true);
    assert_eq!(moved_tab["index"], 1);
    assert_eq!(moved_tab["tab_sort"], "manual");
}

#[test]
fn tab_close_soft_vs_force_closed_list_and_reopen_roundtrip() {
    let tmp = TempDir::new("reopen-rpc");
    let proj_dir = tmp.path().join("proj-a");
    fs::create_dir_all(&proj_dir).unwrap();

    let mut win = ControlWindow::open("reopen-rpc", None);

    // Initially no closed tabs; tab.reopen errors cleanly.
    let closed0 = win.rpc_ok("tab.closed", json!({}));
    assert_eq!(closed0["closed"].as_array().unwrap().len(), 0);
    assert!(win.rpc("tab.reopen", json!({})).is_err());

    let ws = win.rpc_ok(
        "workspace.create",
        json!({
            "folder": proj_dir.to_string_lossy(),
            "name": "proj-a",
            "select": true,
        }),
    );
    assert_eq!(ws["name"], "proj-a");

    // Open a tab, set an env var, and verify it's live.
    let tab = win.rpc_ok(
        "tab.open",
        json!({
            "workspace": "proj-a",
            "cwd": proj_dir.to_string_lossy(),
            // Output need not start a line: a shell that was resized while it
            // started draws its input again and leaves out the line break. So the
            // line that is looked for begins with a break of its own, and does
            // not go over the edge of the grid.
            "cmd": "KEEP_RPC=still_here_99; printf '%070d' 0; echo; echo \"START:$$:$KEEP_RPC\"",
        }),
    );
    let sid = tab["session_id"].as_u64().unwrap();
    let read_start = win.wait_screen_contains(sid, ":still_here_99");
    let start_pid = read_start["lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .find_map(|line| {
            // The typed command shows `START:$$`, which is no pid.
            line.split("START:").skip(1).find_map(|rest| {
                let (pid, after) = rest.split_once(':')?;
                let printed = !pid.is_empty()
                    && pid.bytes().all(|b| b.is_ascii_digit())
                    && after.starts_with("still_here_99");
                printed.then(|| pid.to_owned())
            })
        })
        .expect("START:<pid>:still_here_99 line present");

    // Soft-close (default force: false) -> parked: true, listed as live: true in tab.closed.
    let soft_closed = win.rpc_ok("tab.close", json!({ "session_id": sid }));
    assert_eq!(soft_closed["closed"], true);
    assert_eq!(soft_closed["forced"], false);
    assert_eq!(soft_closed["parked"], true);

    let closed_list = win.rpc_ok("tab.closed", json!({}));
    let entries = closed_list["closed"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["index"], 0);
    assert_eq!(entries[0]["workspace"], "proj-a");
    assert_eq!(entries[0]["live"], true);

    // Switch away to "home" workspace to verify LIFO reopen switches back to "proj-a".
    win.rpc_ok("workspace.select", json!({ "workspace": "home" }));

    // Reopen via tab.reopen -> Tier 1 live revival with same session_id, PID, and shell var!
    let reopened = win.rpc_ok("tab.reopen", json!({}));
    assert_eq!(reopened["session_id"], sid);
    assert_eq!(reopened["workspace"], "proj-a");
    assert_eq!(reopened["revived_live"], true);
    assert_eq!(reopened["resumed_claude"], false);

    win.rpc_ok(
        "tab.send",
        json!({
            "session_id": sid,
            "text": "echo \"AFTER:$$:$KEEP_RPC\"",
            "enter": true,
        }),
    );
    let expected_after = format!("AFTER:{start_pid}:still_here_99");
    win.wait_screen_contains(sid, &expected_after);

    // Now hard-close with force: true -> parked: false, listed as live: false in tab.closed.
    let force_closed = win.rpc_ok("tab.close", json!({ "session_id": sid, "force": true }));
    assert_eq!(force_closed["closed"], true);
    assert_eq!(force_closed["forced"], true);
    assert_eq!(force_closed["parked"], false);

    let closed_list2 = win.rpc_ok("tab.closed", json!({}));
    let entries2 = closed_list2["closed"].as_array().unwrap();
    assert_eq!(entries2.len(), 1);
    assert_eq!(entries2[0]["live"], false);

    // Reopening after force close does Tier 2 cold reopen (new session_id, revived_live: false).
    let cold = win.rpc_ok("tab.reopen", json!({}));
    let cold_sid = cold["session_id"].as_u64().unwrap();
    assert_ne!(cold_sid, sid);
    assert_eq!(cold["workspace"], "proj-a");
    assert_eq!(cold["revived_live"], false);
    assert_eq!(cold["resumed_claude"], false);
    let cold_status = win.rpc_ok("tab.status", json!({ "session_id": cold_sid }));
    assert_eq!(
        PathBuf::from(cold_status["path"].as_str().unwrap()),
        proj_dir
    );
}

#[test]
fn control_plane_auto_nudge_msg_hub_and_target_resolution() {
    let dir = TempDir::new("nudge-msg");
    let ws_a = dir.path().join("alpha");
    let ws_b = dir.path().join("beta");
    fs::create_dir_all(&ws_a).unwrap();
    fs::create_dir_all(&ws_b).unwrap();

    let mut win = ControlWindow::open("nudge-msg", None);

    // Unknown control method returns an error.
    assert!(win.rpc("no.such.method", json!({})).is_err());

    // Create two workspaces so we can test cross-workspace close, target resolution, and @all.
    win.rpc_ok(
        "workspace.create",
        json!({ "folder": ws_a.to_string_lossy(), "name": "alpha" }),
    );
    win.rpc_ok(
        "workspace.create",
        json!({ "folder": ws_b.to_string_lossy(), "name": "beta" }),
    );

    // Open a second tab in alpha so alpha has 2 live sessions with the same folder name ("alpha"),
    // while beta has exactly 1 tab so `beta:beta` resolves uniquely.
    let t1 = win.rpc_ok("tab.open", json!({ "workspace": "alpha" }));
    let sid1 = t1["session_id"].as_u64().unwrap();
    let t2 = win.rpc_ok("tab.open", json!({ "workspace": "alpha" }));
    let sid2 = t2["session_id"].as_u64().unwrap();
    let beta_tabs = win.rpc_ok("tab.list", json!({ "workspace": "beta" }));
    let sid3 = beta_tabs["tabs"][0]["session_id"].as_u64().unwrap();

    // `config.auto_nudge`: query, string "on"/"off", bool true/false, invalid values.
    assert_eq!(
        win.rpc_ok("config.auto_nudge", json!({}))["auto_nudge"],
        false
    );
    assert_eq!(
        win.rpc_ok("config.auto_nudge", json!({ "enabled": "on" }))["auto_nudge"],
        true
    );
    assert_eq!(
        win.rpc_ok("config.auto_nudge", json!({ "enabled": "off" }))["auto_nudge"],
        false
    );
    assert_eq!(
        win.rpc_ok("config.auto_nudge", json!({ "enabled": true }))["auto_nudge"],
        true
    );
    assert!(win
        .rpc("config.auto_nudge", json!({ "enabled": "maybe" }))
        .is_err());
    assert!(win
        .rpc("config.auto_nudge", json!({ "enabled": 123 }))
        .is_err());

    // `workspace.update` with `auto_nudge` (on/off/inherit + invalid + empty).
    let upd = win.rpc_ok(
        "workspace.update",
        json!({ "workspace": "alpha", "auto_nudge": "off" }),
    );
    assert_eq!(upd["auto_nudge"], "off");
    assert!(win
        .rpc(
            "workspace.update",
            json!({ "workspace": "alpha", "auto_nudge": "bogus" })
        )
        .is_err());
    assert!(win
        .rpc(
            "workspace.update",
            json!({ "workspace": "alpha", "auto_nudge": 42 })
        )
        .is_err());
    assert!(win
        .rpc("workspace.update", json!({ "workspace": "alpha" }))
        .is_err());

    // `tab.auto_nudge`: by session_id, by numeric string target, by `ws:name`,
    // ambiguous target, not-found target, invalid mode.
    let tn = win.rpc_ok(
        "tab.auto_nudge",
        json!({ "session_id": sid1, "mode": "on" }),
    );
    assert_eq!(tn["auto_nudge"], "on");
    assert_eq!(tn["auto_nudge_effective"], true);
    let tn2 = win.rpc_ok(
        "tab.auto_nudge",
        json!({ "target": sid3.to_string(), "mode": "off" }),
    );
    assert_eq!(tn2["auto_nudge_effective"], false);
    assert!(win
        .rpc(
            "tab.auto_nudge",
            json!({ "target": "alpha:alpha", "mode": "inherit" })
        )
        .unwrap_err()
        .contains("ambiguous_target"));
    assert!(win
        .rpc(
            "tab.auto_nudge",
            json!({ "target": "no-such-tab", "mode": "on" })
        )
        .unwrap_err()
        .contains("not found"));
    assert!(win
        .rpc("tab.auto_nudge", json!({ "target": "1", "mode": "bad" }))
        .is_err());
    assert!(win
        .rpc("tab.auto_nudge", json!({ "session_id": sid1 }))
        .is_err());
    assert!(win.rpc("tab.auto_nudge", json!({ "mode": "on" })).is_err());

    // `tab.wait` (routes to tab_status via resolve_target_session).
    let w = win.rpc_ok(
        "tab.wait",
        json!({ "target": "beta:beta", "caller_workspace": "beta" }),
    );
    assert_eq!(w["workspace"], "beta");

    // `msg.send` to single target and `@all` (with `from_session_id`, `from_label`, `caller_workspace`),
    // plus missing params errors, plus `msg.history` filtering.
    assert!(win.rpc("msg.send", json!({ "message": "hi" })).is_err());
    assert!(win.rpc("msg.send", json!({ "to": "1" })).is_err());

    let sent_one = win.rpc_ok(
        "msg.send",
        json!({
            "to": sid3.to_string(),
            "message": "echo MSG_ONE",
            "from_session_id": sid1,
            "from_label": "worker-1",
            "caller_workspace": "alpha",
        }),
    );
    assert_eq!(sent_one["deliveries"].as_array().unwrap().len(), 1);
    assert_eq!(sent_one["deliveries"][0]["status"], "delivered");

    let sent_all = win.rpc_ok(
        "msg.send",
        json!({
            "to": "@all",
            "message": "echo MSG_ALL",
            "from_session_id": sid1,
            "caller_workspace": "alpha",
        }),
    );
    // alpha has at least 2 sessions; excluding from_session_id=sid1 leaves >= 1 delivery.
    assert!(!sent_all["deliveries"].as_array().unwrap().is_empty());

    let sent_no_from = win.rpc_ok(
        "msg.send",
        json!({
            "to": sid2.to_string(),
            "message": "echo MSG_ANON",
        }),
    );
    assert_eq!(sent_no_from["deliveries"][0]["status"], "delivered");

    let hist_all = win.rpc_ok("msg.history", json!({ "limit": 20 }));
    assert!(hist_all["messages"].as_array().unwrap().len() >= 3);
    let hist_ws = win.rpc_ok(
        "msg.history",
        json!({ "workspace": "beta", "session_id": sid3, "limit": 5 }),
    );
    assert!(!hist_ws["messages"].as_array().unwrap().is_empty());

    // Closing a tab in a non-selected workspace exercises the background-workspace close path.
    win.rpc_ok("workspace.select", json!({ "workspace": "beta" }));
    let closed_bg = win.rpc_ok("tab.close", json!({ "session_id": sid2 }));
    assert_eq!(closed_bg["closed"], true);

    // Invalid workspace selector errors (`resolve_workspace_index`).
    assert!(win
        .rpc("workspace.select", json!({ "workspace": 999 }))
        .is_err());
    assert!(win
        .rpc("workspace.select", json!({ "workspace": "nope" }))
        .is_err());
    assert!(win
        .rpc("workspace.select", json!({ "workspace": true }))
        .is_err());
    assert!(win
        .rpc("workspace.select", json!({ "workspace": "0" }))
        .is_ok());
}

#[test]
fn tab_list_and_reuse_existing_start_unstarted_restored_tab() {
    let dir = TempDir::new("reuse-cold");
    let ws0 = dir.path().join("ws0");
    let ws1 = dir.path().join("ws1");
    fs::create_dir_all(&ws0).unwrap();
    fs::create_dir_all(&ws1).unwrap();

    // Persist a saved file with 2 workspaces where ws1 is selected, leaving ws0's tab unstarted.
    let store_path = dir.path().join("workspaces.json");
    let saved = json!({
        "version": 1,
        "selected": 1,
        "workspaces": [
            {
                "name": "cold-ws",
                "folder": ws0.to_string_lossy(),
                "selected": 0,
                "tabs": [
                    { "folder": ws0.to_string_lossy() }
                ]
            },
            {
                "name": "active-ws",
                "folder": ws1.to_string_lossy(),
                "selected": 0,
                "tabs": [
                    { "folder": ws1.to_string_lossy() }
                ]
            }
        ]
    });
    fs::write(&store_path, serde_json::to_vec_pretty(&saved).unwrap()).unwrap();

    let mut win = ControlWindow::open("reuse-cold", Some(store_path));

    // Listing tabs in cold-ws reports the unstarted restored tab (`session_id: null`).
    let listed = win.rpc_ok("tab.list", json!({ "workspace": "cold-ws" }));
    assert_eq!(listed["tabs"].as_array().unwrap().len(), 1);
    assert!(listed["tabs"][0]["session_id"].is_null());

    // `tab.open` with `reuse_existing: true` and `cwd: ws0` starts the unstarted tab in place!
    let reused = win.rpc_ok(
        "tab.open",
        json!({
            "workspace": "cold-ws",
            "cwd": ws0.to_string_lossy(),
            "reuse_existing": true,
            "focus": false,
            "cmd": "echo REUSED_COLD",
        }),
    );
    assert_eq!(reused["reused"], true);
    let sid = reused["session_id"].as_u64().unwrap();
    win.wait_screen_contains(sid, "REUSED_COLD");

    // Reusing an ALREADY-LIVE tab with `focus: true` and `cmd` exercises the live-reuse path.
    let reused_live = win.rpc_ok(
        "tab.open",
        json!({
            "workspace": "cold-ws",
            "cwd": ws0.to_string_lossy(),
            "reuse_existing": true,
            "focus": true,
            "cmd": "echo REUSED_LIVE",
        }),
    );
    assert_eq!(reused_live["reused"], true);
    assert_eq!(reused_live["session_id"].as_u64().unwrap(), sid);
    win.wait_screen_contains(sid, "REUSED_LIVE");

    // Additional control-plane error & validation branches across workspace.* and tab.*.
    assert!(win.rpc("tab.reopen", json!({})).is_err());
    assert!(win
        .rpc("tab.focus", json!({ "session_id": 99999 }))
        .is_err());
    assert!(win
        .rpc("tab.pin", json!({ "session_id": 99999, "pinned": true }))
        .is_err());
    assert!(win
        .rpc("tab.move", json!({ "session_id": 99999, "delta": 1 }))
        .is_err());
    assert!(win
        .rpc("tab.close", json!({ "session_id": 99999 }))
        .is_err());
    assert!(win
        .rpc("tab.status", json!({ "session_id": 99999 }))
        .is_err());
    assert!(win.rpc("tab.read", json!({ "session_id": 99999 })).is_err());
    assert!(win
        .rpc("tab.send", json!({ "session_id": 99999, "text": "x" }))
        .is_err());
    assert!(win.rpc("tab.send", json!({ "session_id": sid })).is_err());
    assert!(win
        .rpc(
            "tab.send",
            json!({ "session_id": sid, "text": "pasted", "paste": true, "enter": false })
        )
        .is_ok());
    assert!(win
        .rpc("tab.read", json!({ "session_id": sid, "lines": 5 }))
        .is_ok());
    assert!(win
        .rpc(
            "workspace.create",
            json!({ "folder": "/nonexistent-dir-xyz-999" })
        )
        .is_err());
    assert!(win
        .rpc(
            "workspace.create",
            json!({ "folder": ws1.to_string_lossy(), "name": "bg-ws", "select": false })
        )
        .is_ok());
    assert!(win
        .rpc("workspace.sort", json!({ "order": "bogus" }))
        .is_err());
    assert!(win
        .rpc(
            "tab.sort",
            json!({ "workspace": "cold-ws", "order": "bogus" })
        )
        .is_err());
    assert!(win
        .rpc("workspace.move", json!({ "workspace": "cold-ws" }))
        .is_err());
    assert!(win
        .rpc(
            "workspace.move",
            json!({ "workspace": "cold-ws", "delta": 1, "index": 0 })
        )
        .is_err());
    assert!(win.rpc("tab.move", json!({ "session_id": sid })).is_err());
    assert!(win
        .rpc(
            "tab.move",
            json!({ "session_id": sid, "delta": 1, "index": 0 })
        )
        .is_err());
    assert!(win
        .rpc(
            "workspace.update",
            json!({ "workspace": "cold-ws", "folder": "/nonexistent-dir-xyz-999" })
        )
        .is_err());
    assert!(win
        .rpc(
            "workspace.update",
            json!({ "workspace": "cold-ws", "name": "" })
        )
        .is_ok());

    // `workspace.create` without `name` derives a free name from folder basename
    // (`cold-ws` was just cleared to `ws0`, so the second gets `ws0-2`).
    let unnamed = win.rpc_ok(
        "workspace.create",
        json!({ "folder": ws0.to_string_lossy() }),
    );
    assert_eq!(unnamed["name"], "ws0-2");

    // Pin/unpin toggles (`pinned: null`), pinned-zone move errors, and out-of-range index errors.
    let wp = win.rpc_ok("workspace.pin", json!({ "workspace": 0 }));
    assert_eq!(wp["pinned"], true);
    assert!(win
        .rpc("workspace.move", json!({ "workspace": 0, "index": 99 }))
        .is_err());
    assert!(win
        .rpc("workspace.move", json!({ "workspace": 0, "index": 1 }))
        .is_err());
    assert!(win
        .rpc("workspace.move", json!({ "workspace": 1, "index": 0 }))
        .is_err());
    let wp2 = win.rpc_ok("workspace.pin", json!({ "workspace": 0 }));
    assert_eq!(wp2["pinned"], false);

    // Tab pin toggle, pinned tab close refusal without `force: true`, and tab move zone errors.
    let extra = win.rpc_ok("tab.open", json!({ "workspace": "ws0" }));
    let extra_sid = extra["session_id"].as_u64().unwrap();
    let tp = win.rpc_ok("tab.pin", json!({ "session_id": extra_sid }));
    assert_eq!(tp["pinned"], true);
    assert!(win
        .rpc("tab.close", json!({ "session_id": extra_sid }))
        .is_err());
    assert!(win
        .rpc("tab.move", json!({ "session_id": extra_sid, "index": 99 }))
        .is_err());
    assert!(win
        .rpc("tab.move", json!({ "session_id": extra_sid, "index": 1 }))
        .is_err());
    let tp2 = win.rpc_ok("tab.pin", json!({ "session_id": extra_sid }));
    assert_eq!(tp2["pinned"], false);
    assert!(win
        .rpc(
            "tab.close",
            json!({ "session_id": extra_sid, "force": true })
        )
        .is_ok());

    // `workspace.discover` with numeric index and missing workspace error.
    assert!(win
        .rpc("workspace.discover", json!({ "workspace": 0 }))
        .is_ok());
    assert!(win
        .rpc("workspace.discover", json!({ "workspace": 999 }))
        .is_err());

    // `tab.open` error branches: non-existent cwd, worktree on non-git folder.
    assert!(win
        .rpc(
            "tab.open",
            json!({ "workspace": "ws0", "cwd": "/nonexistent-rusterm-cwd-xyz" })
        )
        .is_err());
    assert!(win
        .rpc(
            "tab.open",
            json!({ "workspace": "ws0", "worktree": "wt-fail" })
        )
        .is_err());
    // `tab.sort` across all 4 orders on `ws0` + `workspace.sort` across all 4 orders.
    for order in ["status", "name", "recent", "manual"] {
        assert!(win
            .rpc("tab.sort", json!({ "workspace": "ws0", "order": order }))
            .is_ok());
        assert!(win.rpc("workspace.sort", json!({ "order": order })).is_ok());
    }
    // `tab.move` and `workspace.move` with explicit valid `index`.
    assert!(win
        .rpc("workspace.move", json!({ "workspace": 1, "index": 0 }))
        .is_ok());
    assert!(win
        .rpc("tab.move", json!({ "session_id": sid, "index": 0 }))
        .is_ok());
    // `workspace.update` with valid new `folder` only (no `name`).
    assert!(win
        .rpc(
            "workspace.update",
            json!({ "workspace": "ws0", "folder": ws1.to_string_lossy() })
        )
        .is_ok());
}

fn start_tty(win: &ControlWindow, cwd: &Path, caller: u64, script: &str) -> std::process::Child {
    start_tty_in(win, cwd, caller, "default", script)
}

fn start_tty_in(
    win: &ControlWindow,
    cwd: &Path,
    caller: u64,
    profile: &str,
    script: &str,
) -> std::process::Child {
    use std::process::Stdio;
    assert!(
        rusterm::cli::parse_command(&["rusterm".into(), "tty".into(), "--help".into()], None)
            .is_some()
    );
    Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .current_dir(cwd)
        .alone()
        .env("PATH", "/usr/bin:/bin")
        .env("RUSTERM_SOCKET", &win.socket)
        .env("RUSTERM_SESSION_ID", caller.to_string())
        .env("RUSTERM_PROFILE_ID", profile)
        .args([
            "tty",
            "--",
            "/bin/sh",
            "-c",
            script,
            "test",
            "$(touch injected)",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn tty_result(win: &mut ControlWindow, mut child: std::process::Child, expected: i32) -> String {
    let until = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > until {
            let _ = child.kill();
            let said = child.wait_with_output();
            let tabs = win.rpc("tab.list", json!({}));
            panic!("tty command did not return: {said:?}, tabs {tabs:?}");
        }
        win.harness.take_wake(Duration::from_millis(10));
    }
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
    assert_eq!(out.status.code(), Some(expected), "{text}");
    assert!(
        !text.contains("private") && !text.contains("fixture-input"),
        "{text}"
    );
    text
}

fn wait_for_tty(win: &mut ControlWindow, ready: &Path) -> u64 {
    let until = Instant::now() + Duration::from_secs(5);
    while !ready.exists() {
        if Instant::now() > until {
            // With a second tab the program runs and is late, without one the
            // command did not get that far.
            let tabs = win.rpc("tab.list", json!({}));
            panic!("interactive program did not start: tabs {tabs:?}");
        }
        win.harness.take_wake(Duration::from_millis(10));
    }
    let tabs = win.rpc_ok("tab.list", json!({}));
    tabs["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["active"] == true)
        .unwrap()["session_id"]
        .as_u64()
        .unwrap()
}

#[test]
fn tty_waits_for_real_keyboard_input_and_returns_only_the_status() {
    use surface_app::{Event, Key, KeyPress, Modifiers};
    let tmp = TempDir::new("tty");
    let dir = tmp.path().join("space and 'quote");
    fs::create_dir(&dir).unwrap();
    let mut win = ControlWindow::open("tty", None);
    let caller = win.rpc_ok("tab.list", json!({}))["tabs"][0]["session_id"]
        .as_u64()
        .unwrap();
    let child = start_tty(
        &win,
        &dir,
        caller,
        r#"
        set -eu
        test -t 0 && test -t 1 && test -t 2 || exit 3
        test "$1" = '$(touch injected)' || exit 4
        stty -echo
        echo private-output
        echo private-error >&2
        echo started >> ready
        IFS= read -r answer
        test "$answer" = fixture-input || exit 5
        exit 37
    "#,
    );
    let tty_id = wait_for_tty(&mut win, &dir.join("ready"));
    assert_ne!(tty_id, caller);
    win.rpc_ok("config.auto_nudge", json!({"enabled":true}));
    let status = win.rpc_ok("tab.status", json!({"session_id":tty_id}));
    assert_eq!(status["auto_nudge_effective"], false);
    assert_eq!(status["auto_nudge"], "off");
    for (method, params) in [
        ("tab.read", json!({"session_id":tty_id})),
        ("tab.send", json!({"session_id":tty_id,"text":"bad"})),
        ("tab.auto_nudge", json!({"session_id":tty_id,"mode":"on"})),
        ("msg.send", json!({"to":tty_id.to_string(),"message":"bad"})),
    ] {
        assert!(
            win.rpc(method, params).is_err(),
            "{method} must not access a private TTY"
        );
    }
    let rt = win.harness.runtime_mut();
    rt.dispatch(Event::Text("fixture-input".into())).unwrap();
    assert!(rt
        .key(&KeyPress::new(Key::Enter, Modifiers::default()))
        .unwrap());
    let summary = tty_result(&mut win, child, 37);
    assert!(summary.contains("exit 37"), "{summary}");
    assert_eq!(fs::read_to_string(dir.join("ready")).unwrap(), "started\n");
    assert!(!dir.join("injected").exists());
    let tabs = win.rpc_ok("tab.list", json!({}));
    assert_eq!(tabs["tabs"].as_array().unwrap().len(), 1);
    assert_eq!(tabs["tabs"][0]["session_id"], caller);
    assert_eq!(tabs["tabs"][0]["active"], true);
    assert_eq!(win.rpc_ok("tab.closed", json!({}))["closed"], json!([]));
}

#[test]
fn tty_exits_cancels_and_restores_only_its_own_focus() {
    let dir = TempDir::new("tty-cancel");
    let mut win = ControlWindow::open("ttycancel", None);
    let caller = win.rpc_ok("tab.list", json!({}))["tabs"][0]["session_id"]
        .as_u64()
        .unwrap();
    for (script, code) in [("printf private", 0), ("kill -TERM $$", 143)] {
        let child = start_tty(&win, dir.path(), caller, script);
        let summary = tty_result(&mut win, child, code);
        assert!(!summary.trim().is_empty());
    }
    let child = start_tty(&win, dir.path(), caller, "touch ready; read x");
    let tty_id = wait_for_tty(&mut win, &dir.path().join("ready"));
    for method in ["tab.close", "tab.focus", "tab.move", "tab.pin", "tab.wait"] {
        let error = win
            .rpc(method, json!({"session_id":tty_id,"delta":-1}))
            .unwrap_err();
        assert!(error.contains("private"), "{method}: {error}");
    }
    // The person at the window still closes it.
    let tabs = win.rpc_ok("tab.list", json!({}))["tabs"].clone();
    let index = tabs
        .as_array()
        .unwrap()
        .iter()
        .position(|t| t["session_id"] == tty_id)
        .unwrap();
    win.harness.draw();
    win.harness
        .runtime_mut()
        .activate(&format!("session-{index}"))
        .unwrap();
    win.harness.draw();
    win.harness
        .runtime_mut()
        .activate(&format!("close-{index}"))
        .unwrap();
    win.harness.draw();
    let result = tty_result(&mut win, child, 130);
    assert!(result.contains("cancel"), "{result}");
    assert_eq!(
        win.rpc_ok("tab.status", json!({"session_id":caller}))["active"],
        true
    );
    assert_eq!(win.rpc_ok("tab.closed", json!({}))["closed"], json!([]));
    let mut abandoned = start_tty(&win, dir.path(), caller, "touch waiting; read x");
    let temp_id = wait_for_tty(&mut win, &dir.path().join("waiting"));
    // The person went to another tab; losing the caller keeps them there.
    let other = win.rpc_ok("tab.open", json!({}))["session_id"]
        .as_u64()
        .unwrap();
    abandoned.kill().unwrap();
    abandoned.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while win.rpc("tab.status", json!({"session_id":temp_id})).is_ok() {
        assert!(
            Instant::now() < deadline,
            "lost caller left command running"
        );
        win.harness.take_wake(Duration::from_millis(20));
    }
    assert_eq!(
        win.rpc_ok("tab.status", json!({"session_id":other}))["active"],
        true
    );
}

#[test]
fn terminal_button_waits_in_the_original_claude_bash_command() {
    use std::os::unix::fs::symlink;
    use surface_app::{Event, Key, KeyPress, Modifiers, PointerButton, PointerInput, PointerPhase};
    let dir = TempDir::new("tty-claude");
    symlink(env!("CARGO_BIN_EXE_rusterm"), dir.path().join("rusterm")).unwrap();
    // A minimal !-mode stand-in. Its child gets no stdin. Only the temporary
    // tab, running the real command, should be able to read the keyboard.
    fs::write(
        dir.path().join("agent"),
        r#"
        export PATH="$PWD:/usr/bin:/bin"
        stty -echo
        printf '\033]7501;app=claude-code:state=blocked\007'
        # A shell that is resized while it starts this draws its line again and
        # leaves out the line break.
        printf '%s' '$ exec /bin/sh ./agent'
        echo
        printf '%s\n' "  ! /bin/sh ./login 'two words' && printf private" READY
        IFS= read -r cmd
        case "$cmd" in '!rusterm tty -- '*) ;; *) echo WRONG_MODE; exit 8;; esac
        /bin/sh -c "${cmd#?}" < /dev/null
        echo "original result $?"
        read x
    "#,
    )
    .unwrap();
    fs::write(
        dir.path().join("login"),
        r#"
        set -eu
        test -t 0
        test "$1" = 'two words'
        stty -echo
        printf 'private prompt'
        echo run >> ready
        IFS= read -r val
        test "$val" = fixture-input
    "#,
    )
    .unwrap();
    let mut win = ControlWindow::open("tty-claude", None);
    let original = win.rpc_ok(
        "tab.open",
        json!({"cwd":dir.path(),"cmd":"exec /bin/sh ./agent"}),
    )["session_id"]
        .as_u64()
        .unwrap();
    win.wait_screen_contains(original, "READY");
    let button = format!("bang-tty-{original}-0");
    let deadline = Instant::now() + Duration::from_secs(5);
    while win.harness.runtime().dom().by_id(&button).is_none() {
        if Instant::now() > deadline {
            let screen = win.rpc("tab.read", json!({"session_id":original}));
            panic!("missing Terminal button: {screen:?}");
        }
        win.harness.take_wake(Duration::from_millis(10));
    }
    let rt = win.harness.runtime_mut();
    let index = rt.dom().by_id(&button).unwrap().index();
    let rect = rt.computed().unwrap().nodes[index].bounds;
    for phase in [PointerPhase::Down, PointerPhase::Up] {
        rt.dispatch_pointer_input(PointerInput {
            phase,
            button: Some(PointerButton::Primary),
            position: (rect.x + rect.width / 2., rect.y + rect.height / 2.),
            bounds: surface::Rect::default(),
            modifiers: Modifiers::default(),
            click_count: 1,
        })
        .unwrap();
    }
    let id = wait_for_tty(&mut win, &dir.path().join("ready"));
    assert_ne!(id, original);
    let rt = win.harness.runtime_mut();
    assert_eq!(rt.focused(), Some(format!("terminal-input-{id}").as_str()));
    rt.dispatch(Event::Text("fixture-input".into())).unwrap();
    rt.key(&KeyPress::new(Key::Enter, Modifiers::default()))
        .unwrap();
    let screen = win.wait_screen_contains(original, "original result 0");
    let text = screen["text"].as_str().unwrap();
    assert!(text.contains("completed (exit 0)"), "{text}");
    assert!(!text.contains("private prompt") && !text.contains("fixture-input"));
    assert_eq!(
        fs::read_to_string(dir.path().join("ready")).unwrap(),
        "run\n"
    );
    assert_eq!(
        win.harness.runtime().focused(),
        Some(format!("terminal-input-{original}").as_str())
    );
}

#[test]
fn tty_cancels_if_its_source_tab_is_closed() {
    let dir = TempDir::new("tty-parent");
    let mut win = ControlWindow::open("tty-parent", None);
    let caller = win.rpc_ok("tab.list", json!({}))["tabs"][0]["session_id"]
        .as_u64()
        .unwrap();
    let child = start_tty(&win, dir.path(), caller, "touch ready; read x");
    let id = wait_for_tty(&mut win, &dir.path().join("ready"));
    win.rpc_ok("tab.close", json!({"session_id":caller}));
    assert!(win.rpc("tab.status", json!({"session_id":id})).is_err());
    tty_result(&mut win, child, 130);
}

#[test]
fn tty_rejects_a_stale_caller_or_bad_launch_without_running_elsewhere() {
    let dir = TempDir::new("tty-missing");
    let mut win = ControlWindow::open("tty-missing", None);
    let before = win.rpc_ok("tab.list", json!({}));
    let caller = before["tabs"][0]["session_id"].as_u64().unwrap();
    let child = start_tty(&win, dir.path(), caller + 1, "touch should-not-run");
    let message = tty_result(&mut win, child, 125);
    assert!(message.contains("originating"), "{message}");
    assert!(!dir.path().join("should-not-run").exists());
    for params in [
        json!({"argv":[],"cwd":dir.path(),"caller":caller}),
        json!({"argv":["/bin/true"],"cwd":".","caller":caller}),
        json!({"argv":["./no-such-program","private"],"cwd":dir.path(),"caller":caller}),
    ] {
        let error = win.rpc("tty.run", params).unwrap_err();
        assert!(!error.contains("private"), "{error}");
    }
    assert_eq!(win.rpc_ok("tab.list", json!({})), before);
}

#[test]
fn tty_keyboard_ctrl_c_interrupts_the_pty_and_returns_130() {
    use surface_app::{Key, KeyPress, Modifiers};
    let dir = TempDir::new("tty-sigint");
    let mut win = ControlWindow::open("tty-sigint", None);
    let caller = win.rpc_ok("tab.list", json!({}))["tabs"][0]["session_id"]
        .as_u64()
        .unwrap();
    // The shell makes the file itself and then becomes the program. While it waits
    // for another one (`touch ready`), it leaves the signal to that program, and goes on
    // as if nothing had come when that one ends with 0.
    let script = "stty -echo; : > ready; exec /bin/cat";
    let child = start_tty(&win, dir.path(), caller, script);
    let tty_id = wait_for_tty(&mut win, &dir.path().join("ready"));
    assert_ne!(tty_id, caller);
    let control = Modifiers {
        control: true,
        ..Modifiers::default()
    };
    assert!(win
        .harness
        .runtime_mut()
        .key(&KeyPress::new(Key::Character("c".into()), control))
        .unwrap());
    assert_eq!(
        tty_result(&mut win, child, 130),
        "rusterm tty cancelled (exit 130)\n"
    );
    assert_eq!(
        win.rpc_ok("tab.status", json!({"session_id":caller}))["active"],
        true
    );
}

#[test]
fn profile_control_lifecycle_and_private_cli_login() {
    // Run the real shell and OAuth UX against a fake CLI in a process-local
    // HOME. No installed login, user's settings or live daemon is involved.
    const TEST: &str = "profile_control_lifecycle_and_private_cli_login";
    if std::env::var_os("RUSTERM_TEST_ISOLATED_HOME").is_none() {
        let home = TempDir::new("profile-auth");
        let bin = home.path().join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        let fake = bin.join("claude");
        fs::write(
            &fake,
            r#"#!/bin/sh
case "$*" in
  'auth login') echo 'Continue in test browser'; /bin/sleep 0.4; exit 0;;
  'auth status --json') echo '{"loggedIn":true,"authMethod":"claude.ai"}';;
  'auth logout') exit 0;;
  *) exit 10;;
esac
"#,
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        let fake_agy = bin.join("agy");
        fs::write(
            &fake_agy,
            "#!/bin/sh\necho 'Signed in as test@example.invalid (Google OAuth).'\n",
        )
        .unwrap();
        fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o700)).unwrap();
        let fake_codex = bin.join("codex");
        fs::write(
            &fake_codex,
            "#!/bin/sh\necho 'Logged in using ChatGPT' >&2\n",
        )
        .unwrap();
        fs::set_permissions(&fake_codex, fs::Permissions::from_mode(0o700)).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .alone()
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("RUSTERM_TEST_ISOLATED_HOME", "1");
        if let Some(path) = std::env::var_os("LLVM_PROFILE_FILE") {
            child.env("LLVM_PROFILE_FILE", path);
        }
        let out = child
            .args(["--exact", TEST, "--nocapture"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{} {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    fn click(win: &mut ControlWindow, id: &str) {
        win.harness.draw();
        assert!(
            win.harness.runtime().dom().by_id(id).is_some(),
            "Missing {id}"
        );
        win.harness.runtime_mut().activate(id).unwrap();
        win.harness.draw();
        win.harness.draw();
    }
    fn wait_button(win: &mut ControlWindow, id: &str) {
        // The rows stay while a check runs, so also wait for its end.
        win.harness.wait(id, Duration::from_secs(6), |w| {
            let dom = w.runtime().dom();
            let mut stack = vec![dom.by_id("window").expect("window node")];
            while let Some(node) = stack.pop() {
                if dom.get(node).unwrap().name().contains("Checking…") {
                    return false;
                }
                stack.extend(dom.children(node));
            }
            dom.by_id(id).is_some()
        });
        win.harness.draw();
    }
    assert!(PathBuf::from(std::env::var_os("HOME").unwrap())
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("rusterm-ctl-it-profile-auth-"));
    let root = TempDir::new("profile-control");
    let path = root.path().join("workspaces.json");
    let repo = root.path().join("main");
    init_repo(&repo, "main");
    let original = json!({"version":1,"selected":0,"workspaces":[{"name":"main","folder":repo,"selected":0,"tabs":[{"folder":repo}]}]});
    fs::write(&path, original.to_string()).unwrap();
    let mut w = ControlWindow::open("profile", Some(path.clone()));
    assert_eq!(w.rpc_ok("profile.current", json!({}))["name"], "Default");
    let one = w.rpc_ok("tab.list", json!({}))["tabs"][0]["session_id"].clone();
    let default_caller = json!({"profile_id":"default","session_id":one});
    assert!(w
        .rpc("profile.select", json!({"profile":"absent"}))
        .is_err());
    assert!(w
        .rpc(
            "profile.current",
            json!({"_caller":{"session_id":888,"profile_id":"none"}})
        )
        .is_err());
    assert!(w
        .rpc(
            "profile.current",
            json!({"_caller":{"session_id":one,"profile_id":"wrong"}})
        )
        .is_err());
    click(&mut w, "profile-menu-button");
    click(&mut w, "profile-add");
    click(&mut w, "profile-confirm");
    click(&mut w, "profile-close");
    click(&mut w, "profile-menu-button");
    click(&mut w, "profile-add");
    w.harness
        .runtime_mut()
        .dispatch(surface_app::Event::Text("Work".into()))
        .unwrap();
    w.harness.draw();
    click(&mut w, "profile-confirm");
    wait_button(&mut w, "profile-login");
    click(&mut w, "profile-login");
    wait_button(&mut w, "login-cancel");
    assert!(w.rpc("tab.list", json!({})).is_err());
    click(&mut w, "login-cancel");
    wait_button(&mut w, "profile-login");
    click(&mut w, "profile-login");
    wait_button(&mut w, "login-cancel");
    assert!(!w.harness.runtime_mut().request_close().unwrap());
    wait_button(&mut w, "profile-login");
    click(&mut w, "profile-login");
    wait_button(&mut w, "profile-login");
    click(&mut w, "profile-check");
    wait_button(&mut w, "profile-login");
    click(&mut w, "profile-logout");
    click(&mut w, "profile-confirm");
    wait_button(&mut w, "profile-login");
    click(&mut w, "profile-login");
    wait_button(&mut w, "profile-login");
    click(&mut w, "profile-auto-nudge-on");
    click(&mut w, "profile-copy");
    click(&mut w, "copy-all");
    click(&mut w, "copy-none");
    click(&mut w, "copy-next");
    click(&mut w, "copy-item-0");
    click(&mut w, "profile-confirm");
    click(&mut w, "profile-close");
    let current = w.rpc_ok("profile.current", json!({}));
    assert_eq!(current["name"], "Work");
    let id = current["profile_id"].clone();
    assert_eq!(
        w.rpc_ok("profile.list", json!({}))["profiles"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(w.rpc("tab.read", json!({"session_id":one})).is_err());
    let work = w.rpc_ok("tab.list", json!({}))["tabs"][0].clone();
    assert_eq!(work["auth_source"], "oauth");
    assert_eq!(work["auto_nudge_source"], "profile");
    let two = work["session_id"].clone();
    let caller = json!({"profile_id":id,"session_id":two});
    assert!(w
        .rpc(
            "tab.read",
            json!({"session_id":two,"_caller":default_caller})
        )
        .is_err());
    assert!(w
        .rpc(
            "profile.select",
            json!({"_caller":caller,"profile":"default"})
        )
        .is_err());
    assert!(w
        .rpc(
            "config.auto_nudge",
            json!({"_caller":caller,"enabled":"off"})
        )
        .is_err());
    assert_eq!(
        w.rpc_ok("profile.list", json!({"_caller":default_caller}))["profiles"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        w.rpc_ok("profile.current", json!({"_caller":default_caller}))["name"],
        "Default"
    );
    assert_eq!(
        w.rpc_ok("workspace.update", json!({"worktree_layout":"alongside"}))["worktree_layout"],
        "alongside"
    );
    let result = w.rpc_ok(
        "tab.open",
        json!({"worktree":"wt-probe","auth_source":"api_key","branch":"feat/test","base":"main"}),
    );
    assert_eq!(
        result["path"],
        root.path().join("wt-probe").to_str().unwrap()
    );
    assert_eq!(
        w.rpc_ok("tab.status", json!({"session_id":result["session_id"]}))["auth_source"],
        "api_key"
    );
    // A caller that disconnects during a sign-in still cancels its terminal.
    let parent = two.as_u64().unwrap();
    let mut child = start_tty_in(
        &w,
        root.path(),
        parent,
        id.as_str().unwrap(),
        "touch tty-ready; read x",
    );
    let tty = wait_for_tty(&mut w, &root.path().join("tty-ready"));
    click(&mut w, "profile-menu-button");
    click(&mut w, "profile-manage");
    wait_button(&mut w, "profile-login");
    click(&mut w, "profile-login");
    wait_button(&mut w, "login-cancel");
    child.kill().unwrap();
    child.wait().unwrap();
    for _ in 0..40 {
        w.harness.take_wake(Duration::from_millis(20));
    }
    if w.harness.runtime().dom().by_id("login-cancel").is_some() {
        click(&mut w, "login-cancel");
    }
    wait_button(&mut w, "profile-login");
    click(&mut w, "profile-close");
    let tabs = w.rpc_ok("tab.list", json!({}));
    assert!(
        !tabs["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["session_id"] == tty),
        "{tabs}"
    );
    w.rpc_ok("profile.select", json!({"profile":"default"}));
    assert!(w.rpc("tab.open", json!({"auth_source":"api_key"})).is_err());
    assert_eq!(
        w.rpc_ok("workspace.list", json!({}))["workspaces"][0]["worktree_layout"],
        "grouped"
    );
    assert_eq!(
        w.rpc_ok("tab.status", json!({"session_id":two,"_caller":caller}))["profile_id"],
        id
    );
    assert_eq!(
        w.rpc_ok("profile.current", json!({}))["profile_id"],
        "default"
    );
    w.rpc_ok("profile.select", json!({"profile":id}));
    drop(w);
    assert_eq!(
        fs::read_to_string(path.with_extension("json.v1.bak")).unwrap(),
        original.to_string()
    );
    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["version"], 2);
    assert_eq!(saved["profile"]["id"], id);
    assert_eq!(saved["inactive"][0]["profile"]["id"], "default");
    assert_eq!(saved["workspaces"][0]["tabs"].as_array().unwrap().len(), 2);
    assert!(!saved.to_string().contains("Continue in test browser"));
    let mut restored = ControlWindow::open("profile-restored", Some(path));
    assert_eq!(
        restored.rpc_ok("profile.current", json!({}))["name"],
        "Work"
    );
    assert_eq!(
        restored.rpc_ok("tab.list", json!({}))["tabs"][1]["auth_source"],
        "api_key"
    );
    click(&mut restored, "profile-menu-button");
    click(&mut restored, "profile-manage");
    click(&mut restored, "profile-remove");
    click(&mut restored, "profile-confirm");
    assert!(restored
        .harness
        .runtime()
        .dom()
        .by_id("profile-confirm")
        .is_some());
}

/// Settings can choose another account, so a profile refuses them. Those of the
/// status line are from Rusterm itself (docs/context-usage.md, 2.2).
#[test]
fn claude_shim_lets_only_the_status_line_through() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let home = TempDir::new("profile-line");
    let shim = home.path().join("claude");
    let binary = home.path().join(".local/bin/claude");
    fs::create_dir_all(binary.parent().unwrap()).unwrap();
    symlink(env!("CARGO_BIN_EXE_rusterm"), &shim).unwrap();
    let body = r#"#!/bin/sh
case "$*" in
"auth status --json") printf '{"loggedIn":true,"authMethod":"claude.ai"}';;
*) printf '%s\n' "$@";;
esac
"#;
    fs::write(&binary, body).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let run = |args: &[&str]| {
        let mut cmd = Command::new(&shim);
        cmd.alone()
            .env("HOME", home.path())
            .env("RUSTERM_PROFILE_ID", "c".repeat(32))
            .env("RUSTERM_AUTH_SOURCE", "oauth");
        if let Some(path) = std::env::var_os("LLVM_PROFILE_FILE") {
            cmd.env("LLVM_PROFILE_FILE", path);
        }
        cmd.args(args).output().unwrap()
    };
    let line = r#"{"statusLine":{"command":"'/a b' statusline-tap","padding":3,"type":"command"}}"#;
    let joined = format!("--settings={line}");
    let file = home.path().join("line.json");
    fs::write(&file, line).unwrap();
    for args in [
        &["--settings", line, "--resume", "abc"][..],
        &["--resume", "abc", "--settings", line],
    ] {
        let out = run(args);
        let text = String::from_utf8(out.stdout).unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {error}");
        let got: Vec<&str> = text.lines().collect();
        assert_eq!(got.len(), 4, "{text}");
        assert_eq!(
            (got[0], &got[2..]),
            ("--settings", &["--resume", "abc"][..])
        );
        let (got, want): (Value, Value) = (
            serde_json::from_str(got[1]).unwrap(),
            serde_json::from_str(line).unwrap(),
        );
        assert_eq!(got, want);
    }
    let more = r#"{"apiKeyHelper":"y","statusLine":{"command":"x","type":"command"}}"#;
    let twice = r#"{"statusLine":{"command":"x"},"statusLine":{"command":"y"}}"#;
    let twice_inside = r#"{"statusLine":{"command":"x","command":"y"}}"#;
    for args in [
        &["--settings", more][..],
        &["--settings", twice],
        &["--settings", twice_inside],
        &["--settings", r#"{"env":{}}"#],
        &["--settings", r#"{"statusLine":"x"}"#],
        &["--settings", &line[..line.len() - 1]],
        &["--settings", file.to_str().unwrap()],
        &["--settings", ""],
        &["--settings"],
        &[&joined],
        &["--settings", line, "--settings", line],
        &["--settings", line, &joined],
        &["--settings", line, "--bare"],
    ] {
        let out = run(args);
        assert!(!out.status.success(), "{args:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("Conflicting"));
    }
}

#[test]
fn claude_shim_checks_identity_before_forwarding_commands() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let home = TempDir::new("profile-shim");
    let shim = home.path().join("claude");
    let binary = home.path().join(".local/bin/claude");
    fs::create_dir_all(binary.parent().unwrap()).unwrap();
    symlink(env!("CARGO_BIN_EXE_rusterm"), &shim).unwrap();
    fs::write(&binary,r#"#!/bin/sh
test -z "$ANTHROPIC_API_KEY$CLAUDE_CODE_OAUTH_TOKEN$ANTHROPIC_AUTH_TOKEN$ANTHROPIC_BASE_URL" || exit 23
case "$*" in
"auth status --json") printf '{"loggedIn":true,"authMethod":"%s","configDirectory":"%s"}' "$METHOD" "$CLAUDE_CONFIG_DIR";;
"auth login"|"--version"|"-p hello") printf '%s' "$CLAUDE_CONFIG_DIR";;
*) exit 9;;
esac
"#).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let id = "b".repeat(32);
    let dir = home
        .path()
        .join(".rusterm/profiles")
        .join(&id)
        .join("claude");
    let cmd = || {
        let mut cmd = Command::new(&shim);
        cmd.alone()
            .env("HOME", home.path())
            .env("METHOD", "claude.ai")
            .env("RUSTERM_PROFILE_ID", &id)
            .env("RUSTERM_AUTH_SOURCE", "oauth")
            .env("CLAUDE_CONFIG_DIR", "/wrong")
            .env("ANTHROPIC_API_KEY", "fake")
            .env("ANTHROPIC_AUTH_TOKEN", "fake")
            .env("CLAUDE_CODE_OAUTH_TOKEN", "fake")
            .env("ANTHROPIC_BASE_URL", "https://example.invalid");
        if let Some(path) = std::env::var_os("LLVM_PROFILE_FILE") {
            cmd.env("LLVM_PROFILE_FILE", path);
        }
        cmd
    };
    let status = cmd().args(["auth", "status", "--json"]).output().unwrap();
    let body: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(body["configDirectory"], dir.to_str().unwrap());
    for args in [&["--version"][..], &["auth", "login"], &["-p", "hello"]] {
        let out = cmd().args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            dir.to_str().unwrap()
        );
    }
    for args in [
        &["--bare"][..],
        &["--settings", "{}"],
        &["--settings={}"],
        &["--allow-account-switch"],
    ] {
        let out = cmd().args(args).output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("Conflicting"));
    }
    for mut c in [
        {
            let mut c = cmd();
            c.env("METHOD", "api_key_helper");
            c
        },
        {
            let mut c = cmd();
            c.env("RUSTERM_PROFILE_ID", "../bad");
            c
        },
        {
            let mut c = cmd();
            c.env_remove("RUSTERM_PROFILE_ID");
            c
        },
        {
            let mut c = cmd();
            c.env_remove("RUSTERM_AUTH_SOURCE");
            c
        },
        {
            let mut c = cmd();
            c.env("RUSTERM_PROFILE_ID", "default")
                .env("RUSTERM_AUTH_SOURCE", "native");
            c
        },
    ] {
        let out = c.args(["-p", "hello"]).output().unwrap();
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("fake"));
    }
    let out = rusterm_bin::command(env!("CARGO_BIN_EXE_rusterm"))
        .env("HOME", home.path())
        .env("CLAUDE_CONFIG_DIR", &dir)
        .env("ANTHROPIC_BASE_URL", "https://api.anthropic.com")
        .args(["__claude-key", &id])
        .output()
        .unwrap();
    assert!(!out.status.success() && out.stdout.is_empty());
}

/// Keep a GUI-owned private PTY open across a real Rush daemon handoff.
/// The old daemon is idle because the fixture opens the CLI directly.
#[test]
#[ignore = "requires TEST_RUSH_OLD and TEST_RUSH_NEW protocol 2 executables"]
fn tty_survives_rush_upgrade_while_waiting() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use surface_app::{Event, Key, KeyPress, Modifiers};
    struct Service(std::process::Child);
    impl Drop for Service {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let tmp = TempDir::new("upgrade");
    let dir = tmp.path();
    let runtime = PathBuf::from(format!("/tmp/rusterm-tty-upgrade-{}", std::process::id()));
    fs::create_dir(&runtime).unwrap();
    let socket = runtime.join("rpc.sock");
    let rpc = |op: &str, pid: u32| {
        let mut s = UnixStream::connect(&socket).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        writeln!(s, "{}", json!({"op":op,"pid":pid,"limit":17})).unwrap();
        let mut resp = String::new();
        BufReader::new(s).read_line(&mut resp).unwrap();
        serde_json::from_str::<Value>(&resp).unwrap()
    };
    let start = |key: &str| {
        let mut cmd = Command::new(std::env::var_os(key).unwrap());
        cmd.arg("--daemon").arg("--dir").arg(&runtime);
        if key == "TEST_RUSH_NEW" {
            cmd.arg("--candidate");
        }
        let mut service = Service(cmd.spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while UnixStream::connect(&socket).is_err() {
            assert!(Instant::now() < deadline && service.0.try_wait().unwrap().is_none());
            thread::sleep(Duration::from_millis(20));
        }
        service
    };
    let mut old = start("TEST_RUSH_OLD");
    let pid = old.0.id();
    let before = rpc("status", pid);
    assert_eq!(before["daemon_pid"], pid);
    assert_eq!(rpc("set_gate", pid)["ok"], true);
    let mut win = ControlWindow::open("upgrade", None);
    let caller = win.rpc_ok("tab.list", json!({}))["tabs"][0]["session_id"]
        .as_u64()
        .unwrap();
    let mut cli = start_tty(
        &win,
        dir,
        caller,
        "stty -echo; echo once >> ready; read -r value; test \"$value\" = private-fixture",
    );
    let tty = wait_for_tty(&mut win, &dir.join("ready"));
    let deadline = Instant::now() + Duration::from_secs(16);
    while Instant::now() < deadline {
        win.harness.take_wake(Duration::from_millis(40));
    }
    assert_eq!(rpc("prepare_upgrade", pid)["ok"], true);
    assert_eq!(rpc("shutdown_for_upgrade", pid)["ok"], true);
    assert!(old.0.wait().unwrap().success());
    let new = start("TEST_RUSH_NEW");
    let next = new.0.id();
    let after = rpc("status", next);
    assert_ne!(before["build"]["build_id"], after["build"]["build_id"]);
    assert_eq!(after["state_ok"], true);
    assert_eq!(after["gate_limit"], 17);
    assert_eq!(rpc("activate", next)["ok"], true);
    assert!(cli.try_wait().unwrap().is_none());
    assert_eq!(
        win.rpc_ok("tab.status", json!({"session_id":tty}))["session_id"],
        tty
    );
    let rt = win.harness.runtime_mut();
    rt.dispatch(Event::Text("private-fixture".into())).unwrap();
    assert!(rt
        .key(&KeyPress::new(Key::Enter, Modifiers::default()))
        .unwrap());
    let status = tty_result(&mut win, cli, 0);
    assert!(!status.contains("private-fixture"));
    assert_eq!(fs::read_to_string(dir.join("ready")).unwrap(), "once\n");
    drop(new);
    fs::remove_dir_all(runtime).unwrap();
}

/// Sends one MCP tool call to the window and returns what the tool gives.
fn mcp_tool(win: &mut ControlWindow, tool: &str, arguments: Value) -> Value {
    let socket = win.socket.clone();
    let request = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    });
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut out = Vec::new();
        let input = std::io::Cursor::new(format!("{request}\n").into_bytes());
        let served = rusterm::mcp::serve_io(input, &mut out, &socket);
        let _ = tx.send(served.map(|()| String::from_utf8(out).unwrap()));
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    let raw = loop {
        if let Ok(served) = rx.try_recv() {
            break served.expect("MCP is served");
        }
        assert!(Instant::now() < deadline, "no MCP answer");
        win.harness.take_wake(Duration::from_millis(10));
    };
    let answer: Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
    assert_ne!(answer["result"]["isError"], true, "{answer}");
    serde_json::from_str(answer["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

/// Runs a command line of the `rusterm` CLI against the window.
fn cli(win: &mut ControlWindow, args: &[&str]) -> Value {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    match rusterm::cli::parse_command(&args, None) {
        Some(Ok(rusterm::cli::Command::Rpc(call))) => win.rpc_ok(call.method, call.params),
        other => panic!("not a call: {other:?}"),
    }
}

/// `<root>/shop/main` with the linked worktree `<root>/shop/linked`.
fn shop(root: &Path) -> (PathBuf, PathBuf) {
    let main = root.join("shop/main");
    init_repo(&main, "main");
    let linked = root.join("shop/linked");
    run_git(
        &main,
        &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
    );
    (main, linked)
}

#[test]
fn a_new_workspace_takes_its_name_and_layout_from_a_folder_named_main() {
    let tmp = TempDir::new("named-main");
    let (main, linked) = shop(tmp.path());
    let inside = main.join("docs");
    fs::create_dir(&inside).unwrap();
    let other = tmp.path().join("plain");
    init_repo(&other, "main");
    // A linked worktree may be named `main` too. Its main checkout is not.
    let trunk = tmp.path().join("depot/trunk");
    init_repo(&trunk, "trunk");
    let depot = tmp.path().join("depot/main");
    run_git(
        &trunk,
        &["worktree", "add", "-b", "main", depot.to_str().unwrap()],
    );
    let no_repo = tmp.path().join("notes/main");
    fs::create_dir_all(&no_repo).unwrap();

    let mut win = ControlWindow::open("named-main", None);
    for (folder, name, layout) in [
        (&main, "shop", "alongside"),
        (&linked, "linked", "alongside"),
        (&inside, "docs", "alongside"),
        (&other, "plain", "grouped"),
        (&trunk, "trunk", "grouped"),
        (&depot, "depot", "grouped"),
        (&no_repo, "notes", "alongside"),
    ] {
        let folder = folder.to_str().unwrap();
        let made = [
            win.rpc_ok("workspace.create", json!({ "folder": folder })),
            win.rpc_ok(
                "workspace.create",
                json!({ "folder": folder, "name": "  ", "select": false }),
            ),
            cli(&mut win, &["rusterm", "ws", "create", folder]),
            mcp_tool(
                &mut win,
                "rusterm_create_workspace",
                json!({ "folder": folder }),
            ),
        ];
        for (i, (way, ws)) in ["rpc", "background", "cli", "mcp"]
            .iter()
            .zip(made)
            .enumerate()
        {
            let expected = if i == 0 {
                name.to_owned()
            } else {
                format!("{name}-{}", i + 1)
            };
            assert_eq!(ws["name"], expected, "{way}: {folder}");
            assert_eq!(ws["worktree_layout"], layout, "{way}: {folder}");
        }
    }
}

/// The window keeps a folder as it was typed, so a workspace can be on a link.
#[test]
fn a_link_gives_the_name_of_the_folder_that_it_leads_to() {
    let tmp = TempDir::new("link-main");
    let (main, _) = shop(tmp.path());
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&main, &link).unwrap();
    let file = tmp.path().join("workspaces.json");
    let saved = json!({
        "version": 1,
        "selected": 0,
        "workspaces": [{
            "name": "kept", "folder": link, "selected": 0, "tabs": [{ "folder": link }],
        }],
    });
    fs::write(&file, saved.to_string()).unwrap();
    let mut win = ControlWindow::open("link-main", Some(file));

    let made = win.rpc_ok(
        "workspace.create",
        json!({ "folder": link, "select": false }),
    );
    assert_eq!(made["name"], "shop");
    assert_eq!(made["worktree_layout"], "alongside");

    let before = rusterm::discover::looks_of_this_thread();
    let cleared = win.rpc_ok(
        "workspace.update",
        json!({ "workspace": "kept", "name": " ", "auto_nudge": "off" }),
    );
    assert_eq!(cleared["name"], "shop-2");
    assert_eq!(cleared["index"], 0);
    assert_eq!(cleared["auto_nudge"], "off");
    assert_eq!(cleared["folder"], link.to_str().unwrap());
    // The window does not wait for the disk.
    assert_eq!(rusterm::discover::looks_of_this_thread(), before);
}

#[test]
fn a_given_name_or_layout_wins_over_a_folder_named_main() {
    let tmp = TempDir::new("given");
    let (main, _) = shop(tmp.path());
    let folder = main.to_str().unwrap();
    let mut win = ControlWindow::open("given", None);

    let named = win.rpc_ok(
        "workspace.create",
        json!({ "folder": folder, "name": "main" }),
    );
    assert_eq!(named["name"], "main");
    assert_eq!(named["worktree_layout"], "alongside");
    let cleared = win.rpc_ok(
        "workspace.update",
        json!({ "workspace": named["index"], "name": "" }),
    );
    assert_eq!(cleared["name"], "shop");

    for (ws, expected) in [
        (
            cli(
                &mut win,
                &[
                    "rusterm",
                    "ws",
                    "create",
                    folder,
                    "--worktree-layout",
                    "grouped",
                ],
            ),
            "shop-2",
        ),
        (
            mcp_tool(
                &mut win,
                "rusterm_create_workspace",
                json!({ "folder": folder, "worktree_layout": "grouped" }),
            ),
            "shop-3",
        ),
    ] {
        assert_eq!(ws["name"], expected);
        assert_eq!(ws["worktree_layout"], "grouped");
        // Neither a cleared name nor a new folder changes a layout.
        let updated = win.rpc_ok(
            "workspace.update",
            json!({ "workspace": ws["index"], "name": "", "folder": folder }),
        );
        assert_eq!(updated["worktree_layout"], "grouped");
    }
}

#[test]
fn a_worktree_goes_to_the_same_place_from_the_command_and_mcp() {
    for (layout, place) in [("grouped", "shop/main-wt"), ("alongside", "shop")] {
        let tmp = TempDir::new("place");
        let (main, linked) = shop(tmp.path());
        let mut win = ControlWindow::open("place", None);
        win.rpc_ok(
            "workspace.create",
            json!({ "folder": main, "name": "ws", "worktree_layout": layout }),
        );
        let linked = linked.to_str().unwrap();
        let open = ["rusterm", "tab", "open", "--worktree"];
        for (name, tab) in [
            ("a", cli(&mut win, &[&open[..], &["a"]].concat())),
            (
                "b",
                cli(&mut win, &[&open[..], &["b", "--cwd", linked]].concat()),
            ),
            (
                "c",
                mcp_tool(&mut win, "rusterm_open_tab", json!({ "worktree": "c" })),
            ),
            (
                "d",
                mcp_tool(
                    &mut win,
                    "rusterm_open_tab",
                    json!({ "worktree": "d", "cwd": linked }),
                ),
            ),
        ] {
            let expected = tmp.path().join(place).join(name);
            assert_eq!(tab["path"], expected.to_str().unwrap(), "{layout}: {name}");
        }
    }
}

/// A window without `rustermd` starts the shell itself (#268).
#[test]
fn without_rustermd_a_folder_that_is_gone_does_not_hide_the_older_closed_tabs() {
    let dir = TempDir::new("gone");
    let mut win = ControlWindow::open("gone", None);
    let [older, gone] = ["older", "gone"].map(|name| dir.path().join(name));
    for folder in [&older, &gone] {
        fs::create_dir(folder).unwrap();
        let tab = win.rpc_ok("tab.open", json!({"cwd": folder}));
        let named = json!({"session_id": tab["session_id"], "force": true});
        win.rpc_ok("tab.close", named);
    }
    fs::remove_dir(&gone).unwrap();
    let failed = win.rpc_ok("tab.reopen", json!({}));
    assert!(failed["shell_error"].is_string(), "{failed}");
    let next = win.rpc_ok("tab.reopen", json!({}));
    assert!(next["shell_error"].is_null(), "{next}");
    assert_eq!(win.rpc_ok("tab.closed", json!({}))["closed"], json!([]));
}

// ---- Profile role defaults (#519) ----
// Socket tests: compiled with `cargoq test --tests --no-run`, run outside sandbox.

#[test]
fn profile_roles_read_set_reset_and_running_tabs_stay_untouched() {
    let mut win = ControlWindow::open("roles", None);
    let before = win.rpc_ok("profile.current", json!({}));
    assert_eq!(before["roles"]["console"]["agent"], "claude");
    assert_eq!(before["roles"]["console"]["effort"], "low");
    assert_eq!(before["roles"]["worker"]["agent"], "agy");
    assert_eq!(before["roles"]["reviewer"]["agent"], "codex");
    assert_eq!(before["roles"]["reviewer"]["read_only"], false);
    assert_eq!(before["roles"]["planner"]["agent"], "claude");
    assert_eq!(before["roles"]["planner"]["model"], "opus");
    assert_eq!(before["roles"]["planner"]["effort"], "high");
    assert_eq!(before["roles"]["planner"]["read_only"], false);

    // Unknown role error names all four roles for both set and reset.
    for action in ["set", "reset"] {
        let mut params = json!({"action": action, "role": "bogus-role"});
        if action == "set" {
            params["agent"] = json!("claude");
        }
        let err = win.rpc("profile.roles", params).unwrap_err();
        for role in ["console", "worker", "reviewer", "planner"] {
            assert!(
                err.contains(role),
                "profile.roles {action} error missing {role:?}: {err}"
            );
        }
    }

    // Set and reset work for planner.
    let planner_set = win.rpc_ok(
        "profile.roles",
        json!({
            "action": "set",
            "role": "planner",
            "agent": "claude",
            "model": "sonnet",
            "effort": "medium"
        }),
    );
    assert_eq!(planner_set["roles"]["planner"]["agent"], "claude");
    assert_eq!(planner_set["roles"]["planner"]["model"], "sonnet");
    assert_eq!(planner_set["roles"]["planner"]["effort"], "medium");
    assert_eq!(planner_set["roles"]["planner"]["source"], "profile");
    assert_eq!(planner_set["roles"]["planner"]["read_only"], false);

    let planner_reset = win.rpc_ok(
        "profile.roles",
        json!({
            "action": "reset",
            "role": "planner"
        }),
    );
    assert_eq!(planner_reset["roles"]["planner"]["agent"], "claude");
    assert_eq!(planner_reset["roles"]["planner"]["model"], "opus");
    assert_eq!(planner_reset["roles"]["planner"]["effort"], "high");
    assert_eq!(planner_reset["roles"]["planner"]["source"], "default");
    assert_eq!(planner_reset["roles"]["planner"]["read_only"], false);

    // CLI text output of `rusterm profile roles` lists all four roles.
    let sock = win.socket.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = rusterm::cli::run_with_io(
            &["rusterm".into(), "profile".into(), "roles".into()],
            &sock,
            None,
            &mut stdout,
            &mut stderr,
        );
        let _ = tx.send((code, stdout, stderr));
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    let (code, stdout, stderr) = loop {
        if let Ok(res) = rx.try_recv() {
            break res;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for profile roles CLI"
        );
        win.harness.take_wake(Duration::from_millis(10));
    };
    assert_eq!(code, Some(0), "{}", String::from_utf8_lossy(&stderr));
    let text = String::from_utf8_lossy(&stdout);
    for role in ["console", "worker", "reviewer", "planner"] {
        assert!(
            text.contains(role),
            "profile roles text missing {role:?}:\n{text}"
        );
    }

    let tabs_before = win.rpc_ok("tab.list", json!({}))["tabs"].clone();
    let set = win.rpc_ok(
        "profile.roles",
        json!({
            "action": "set",
            "role": "worker",
            "agent": "codex",
            "model": "gpt-6.3-astra",
            "effort": "high"
        }),
    );
    assert_eq!(set["roles"]["worker"]["agent"], "codex");
    assert_eq!(set["roles"]["worker"]["model"], "gpt-6.3-astra");
    assert_eq!(set["roles"]["worker"]["effort"], "high");
    assert_eq!(set["roles"]["worker"]["source"], "profile");

    // Existing running tabs are completely untouched.
    assert_eq!(win.rpc_ok("tab.list", json!({}))["tabs"], tabs_before);

    // Reset returns to built-in default.
    let reset = win.rpc_ok(
        "profile.roles",
        json!({
            "action": "reset",
            "role": "worker"
        }),
    );
    assert_eq!(reset["roles"]["worker"]["agent"], "agy");
    assert_eq!(reset["roles"]["worker"]["source"], "default");
}

#[test]
fn profile_roles_managed_caller_cannot_edit_other_profile() {
    let mut win = ControlWindow::open("roles-scope", None);
    let default_id = win.rpc_ok("profile.current", json!({}))["profile_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let first_tab = win.rpc_ok("tab.list", json!({}))["tabs"][0]["session_id"].clone();
    let caller = json!({"session_id": first_tab, "profile_id": default_id});

    let err = win
        .rpc(
            "profile.roles",
            json!({
                "_caller": caller,
                "profile": "other-profile"
            }),
        )
        .unwrap_err();
    assert!(err.contains("own profile"), "{err}");
}

#[test]
fn review_point_2_profile_roles_rejects_non_string_profile() {
    let mut win = ControlWindow::open("roles-bad-profile", None);
    let err = win.rpc("profile.roles", json!({"profile": 1})).unwrap_err();
    assert!(err.contains("string"), "{err}");

    let err = win
        .rpc(
            "profile.roles",
            json!({"profile": true, "action": "set", "role": "worker", "agent": "claude"}),
        )
        .unwrap_err();
    assert!(err.contains("string"), "{err}");

    let err = win.rpc("profile.roles", json!({"action": 1})).unwrap_err();
    assert!(err.contains("string"), "{err}");
}

#[test]
fn review_point_10_cross_profile_role_write_is_refused_and_leaves_other_profile_intact() {
    let mut win = ControlWindow::open("roles-cross-write", None);
    let default_id = win.rpc_ok("profile.current", json!({}))["profile_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let first_tab = win.rpc_ok("tab.list", json!({}))["tabs"][0]["session_id"].clone();
    let caller = json!({"session_id": first_tab, "profile_id": default_id});

    // Create a second profile ("Work") through the real UI switcher.
    fn click(win: &mut ControlWindow, id: &str) {
        assert!(
            win.harness.runtime().dom().by_id(id).is_some(),
            "missing {id}"
        );
        win.harness.runtime_mut().activate(id).unwrap();
        win.harness.draw();
        win.harness.draw();
    }
    click(&mut win, "profile-menu-button");
    click(&mut win, "profile-add");
    win.harness
        .runtime_mut()
        .dispatch(surface_app::Event::Text("Work".into()))
        .unwrap();
    win.harness.draw();
    click(&mut win, "profile-confirm");
    click(&mut win, "profile-close");
    let work_id = win.rpc_ok("profile.current", json!({}))["profile_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(default_id, work_id);

    // Managed caller from Default attempts to mutate Work's roles -> refused.
    let err = win
        .rpc(
            "profile.roles",
            json!({
                "_caller": caller,
                "profile": "Work",
                "action": "set",
                "role": "worker",
                "agent": "codex"
            }),
        )
        .unwrap_err();
    assert!(err.contains("own profile"), "{err}");

    // Work's roles must remain at built-in defaults.
    let work_roles = win.rpc_ok("profile.roles", json!({"profile": work_id}));
    assert_eq!(work_roles["roles"]["worker"]["agent"], "agy");
    assert_eq!(work_roles["roles"]["worker"]["source"], "default");

    // External caller pinning `profile_id` targets the pinned profile even when
    // another profile is currently selected.
    win.rpc_ok(
        "profile.roles",
        json!({"profile": default_id, "action": "set", "role": "worker", "agent": "claude"}),
    );
    let pinned_ws = win.rpc_ok("workspace.list", json!({"profile_id": default_id}));
    let work_ws = win.rpc_ok("workspace.list", json!({"profile_id": work_id}));
    let default_names: Vec<_> = pinned_ws["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap_or(""))
        .collect();
    let work_names: Vec<_> = work_ws["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap_or(""))
        .collect();
    assert!(!default_names.is_empty(), "Default has a workspace");
    assert!(
        work_names.is_empty(),
        "new Work profile has no workspaces: {work_names:?}"
    );
    assert_ne!(default_names, work_names);
    assert!(win
        .rpc("workspace.list", json!({"profile_id": 123}))
        .is_err());
    assert!(win
        .rpc("workspace.list", json!({"profile_id": "unknown-id"}))
        .is_err());
}
