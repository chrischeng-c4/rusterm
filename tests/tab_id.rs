//! Issue #57: every tab has a stable id (`RUSTERM_TAB_ID`) and its environment
//! says which Rusterm version runs it.

mod support;

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use rusterm::cli::run_with_io;
use rusterm::control::send_request;
use rusterm::daemon::{DaemonLayout, DaemonServer, SpawnSessionRequest};
use rusterm::daemon_client::DaemonClient;
use rusterm::terminal::SpawnOptions;
use rusterm::Launch;
use serde_json::{json, Value};
use support::home::Alone;
use support::PATIENCE;
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const UNKNOWN: &str = "00000000-0000-4000-8000-000000000000";

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rusterm-tab-id-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(fs::canonicalize(&dir).expect("canonicalize temp dir"))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn shell() -> Launch {
    let mut options = SpawnOptions::new("/bin/sh", "/tmp")
        .env("PATH", "/usr/bin:/bin")
        .env("PS1", "$ ");
    options.alone();
    Launch {
        options,
        fallback: false,
    }
}

struct Window {
    harness: Harness,
    socket: PathBuf,
}

impl Window {
    fn open(file: Option<PathBuf>) -> Self {
        Self::launching(file, || Ok(shell()))
    }

    fn launching(
        file: Option<PathBuf>,
        launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
    ) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let socket = PathBuf::from(format!("/tmp/hg-tid-{}-{n}.sock", std::process::id()));
        let _ = fs::remove_file(&socket);
        let for_app = socket.clone();
        let harness = Harness::open(1000., 600., move |wake| {
            rusterm::live_app_with_control(
                move || wake.wake(),
                launch,
                Clipboard::memory(),
                file,
                for_app,
            )
        });
        Self { harness, socket }
    }

    /// Runs `work` off this thread while the window keeps taking wakes.
    fn pump<T: Send + 'static>(&mut self, work: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(work());
        });
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Ok(result) = rx.try_recv() {
                return result;
            }
            assert!(Instant::now() < deadline, "the window did not answer");
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let socket = self.socket.clone();
        let method = method.to_owned();
        self.pump(move || send_request(&socket, &method, params))
    }

    fn ok(&mut self, method: &str, params: Value) -> Value {
        self.rpc(method, params)
            .unwrap_or_else(|err| panic!("RPC {method} failed: {err}"))
    }

    fn tabs(&mut self) -> Vec<Value> {
        self.ok("tab.list", json!({}))["tabs"]
            .as_array()
            .expect("tabs")
            .clone()
    }

    fn ids(&mut self) -> Vec<String> {
        self.tabs().iter().map(tab_id).collect()
    }

    fn open_tab(&mut self, cwd: &Path) -> u64 {
        self.ok("tab.open", json!({ "cwd": cwd }))["session_id"]
            .as_u64()
            .expect("session_id")
    }

    /// Waits for a line of the screen of `tab` that is exactly `line`.
    fn see(&mut self, tab: &Value, line: &str) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let read = self.ok("tab.read", json!({ "session_id": tab, "lines": 80 }));
            let text = read["text"].as_str().unwrap_or("").to_owned();
            if text.lines().any(|l| l.trim_end() == line) {
                return;
            }
            assert!(Instant::now() < deadline, "no line {line:?}:\n{text}");
            self.harness.take_wake(Duration::from_millis(20));
        }
    }

    /// The environment of the shell of `tab` is that of tab `id`.
    fn assert_environment(&mut self, tab: &Value, id: &str) {
        self.ok(
            "tab.send",
            json!({
                "session_id": tab,
                "text": "printf '%s\\n' \"a=$RUSTERM_TAB_ID\" \"b=$TERM_PROGRAM\" \
                         \"c=$TERM_PROGRAM_VERSION\" \"d=$LC_TERMINAL\" \"e=$LC_TERMINAL_VERSION\"",
            }),
        );
        for line in [
            format!("a={id}"),
            "b=rusterm".to_owned(),
            format!("c={VERSION}"),
            "d=rusterm".to_owned(),
            format!("e={VERSION}"),
        ] {
            self.see(tab, &line);
        }
    }
}

fn tab_id(tab: &Value) -> String {
    let id = tab["tab_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no tab_id in {tab}"));
    assert_uuid(id);
    id.to_owned()
}

/// A version 4 UUID in lower case.
#[track_caller]
fn assert_uuid(id: &str) {
    let parts: Vec<&str> = id.split('-').collect();
    assert_eq!(
        parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
        [8, 4, 4, 4, 12],
        "{id}"
    );
    assert!(
        parts
            .iter()
            .all(|p| p.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))),
        "{id}"
    );
    assert!(parts[2].starts_with('4'), "{id}");
    assert!(parts[3].starts_with(['8', '9', 'a', 'b']), "{id}");
}

#[test]
fn a_new_tab_has_its_id_and_the_version_in_its_environment() {
    let mut window = Window::open(None);
    let tab = window.tabs()[0].clone();
    let id = tab_id(&tab);
    window.assert_environment(&tab["session_id"], &id);
}

#[test]
fn every_tab_has_its_own_id_also_in_the_same_folder() {
    let tmp = TempDir::new("same-folder");
    let mut window = Window::open(None);
    let first = window.open_tab(&tmp.0);
    let second = window.open_tab(&tmp.0);
    let ids = window.ids();
    let mut unique = ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!((ids.len(), unique.len()), (3, 3), "{ids:?}");
    window.assert_environment(&json!(first), &ids[1]);
    window.assert_environment(&json!(second), &ids[2]);
}

#[test]
fn a_restart_keeps_the_id_and_environment_of_every_tab() {
    let tmp = TempDir::new("restart");
    let file = tmp.0.join("workspaces.json");
    let before = {
        let mut window = Window::open(Some(file.clone()));
        window.open_tab(&tmp.0);
        window.open_tab(&tmp.0);
        window.ids()
    };
    let saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let kept: Vec<&str> = saved["workspaces"][0]["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tab| tab["tab_id"].as_str().expect("saved tab_id"))
        .collect();
    assert_eq!(kept, before);

    let mut window = Window::open(Some(file));
    assert_eq!(window.ids(), before);
    // The shown tab, and two that have no shell until something needs one.
    for id in &before {
        let shown = window.ok("tab.focus", json!({ "session_id": id }));
        assert_eq!(shown["tab_id"], json!(id));
        window.assert_environment(&shown["session_id"], id);
    }
}

#[test]
fn an_old_store_gives_every_tab_an_id_once() {
    let tmp = TempDir::new("old-store");
    let file = tmp.0.join("workspaces.json");
    let tab = json!({ "folder": tmp.0 });
    let old = json!({
        "version": 1,
        "selected": 0,
        "workspaces": [{ "name": "home", "folder": null, "selected": 0, "tabs": [tab, tab] }],
    });
    fs::write(&file, serde_json::to_vec(&old).unwrap()).unwrap();
    let first = {
        let mut window = Window::open(Some(file.clone()));
        window.ids()
    };
    assert_ne!(first[0], first[1]);
    // Kept although nothing else changed.
    let saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(saved["workspaces"][0]["tabs"][0]["tab_id"], json!(first[0]));
    assert_eq!(saved["workspaces"][0]["tabs"][1]["tab_id"], json!(first[1]));
    let mut window = Window::open(Some(file));
    assert_eq!(window.ids(), first);
}

#[test]
fn moving_pinning_and_sorting_keep_the_id() {
    let tmp = TempDir::new("order");
    for name in ["zeta", "alpha"] {
        fs::create_dir_all(tmp.0.join(name)).unwrap();
    }
    let mut window = Window::open(None);
    let zeta = window.open_tab(&tmp.0.join("zeta"));
    let alpha = window.open_tab(&tmp.0.join("alpha"));
    let by_number = |window: &mut Window| {
        let mut ids: Vec<(u64, String)> = window
            .tabs()
            .iter()
            .map(|tab| (tab["session_id"].as_u64().unwrap(), tab_id(tab)))
            .collect();
        ids.sort();
        ids
    };
    let before = by_number(&mut window);
    let order = window.ids();

    window.ok("tab.move", json!({ "session_id": alpha, "delta": -1 }));
    assert_ne!(window.ids(), order, "the tab moved");
    assert_eq!(by_number(&mut window), before);

    window.ok("tab.pin", json!({ "session_id": zeta, "pinned": true }));
    assert_eq!(by_number(&mut window), before);

    window.ok("tab.sort", json!({ "order": "name" }));
    assert_eq!(by_number(&mut window), before);
}

#[test]
fn a_reopened_tab_keeps_its_id() {
    let tmp = TempDir::new("reopen");
    let mut window = Window::open(None);
    let tab = window.open_tab(&tmp.0);
    let id = window.ids()[1].clone();

    for force in [false, true] {
        window.ok("tab.close", json!({ "session_id": id, "force": force }));
        assert_eq!(window.ids().len(), 1);
        let reopened = window.ok("tab.reopen", json!({}));
        assert_eq!(reopened["revived_live"], json!(!force));
        assert_eq!(window.ids()[1], id, "force={force}");
        window.assert_environment(&reopened["session_id"], &id);
    }
    assert_ne!(tab, window.tabs()[1]["session_id"].as_u64().unwrap());
}

#[test]
fn a_shell_that_is_tried_again_keeps_the_id() {
    let tries = AtomicUsize::new(0);
    let mut window = Window::launching(None, move || {
        match tries.fetch_add(1, Ordering::Relaxed) + 1 {
            1 => Err("not yet".to_owned()),
            _ => Ok(shell()),
        }
    });
    let id = window.ids()[0].clone();
    window.harness.runtime_mut().activate("try-again").unwrap();
    window.harness.draw();
    let tab = window.tabs()[0].clone();
    assert_eq!(tab_id(&tab), id);
    window.assert_environment(&tab["session_id"], &id);
}

#[test]
fn a_uuid_reaches_the_same_tab_as_the_number() {
    let tmp = TempDir::new("by-uuid");
    let mut window = Window::open(None);
    let number = window.open_tab(&tmp.0);
    let id = window.ids()[1].clone();

    let by_number = window.ok("tab.status", json!({ "session_id": number }));
    let by_uuid = window.ok("tab.status", json!({ "session_id": id }));
    assert_eq!(by_uuid["session_id"], json!(number));
    assert_eq!(by_uuid["tab_id"], by_number["tab_id"]);
    let upper = window.ok("tab.status", json!({ "target": id.to_uppercase() }));
    assert_eq!(upper["session_id"], json!(number));

    let sent = window.ok(
        "tab.send",
        json!({ "session_id": id, "text": "echo by-$((40+2))" }),
    );
    assert_eq!(sent["session_id"], json!(number));
    window.see(&json!(number), "by-42");

    for params in [
        json!({ "session_id": UNKNOWN }),
        json!({ "target": UNKNOWN }),
    ] {
        for method in ["tab.status", "tab.send", "tab.focus"] {
            let mut params = params.clone();
            params["text"] = json!("x");
            if method == "tab.focus" && params.get("target").is_some() {
                continue;
            }
            let error = window.rpc(method, params).unwrap_err();
            assert_eq!(error, format!("no tab with id {UNKNOWN}"), "{method}");
        }
    }
}

#[test]
fn a_restored_tab_without_a_shell_answers_to_its_uuid() {
    let tmp = TempDir::new("cold");
    let file = tmp.0.join("workspaces.json");
    let ids = {
        let mut window = Window::open(Some(file.clone()));
        window.open_tab(&tmp.0);
        window.ok("tab.focus", json!({ "session_id": 0 }));
        window.ids()
    };
    let mut window = Window::open(Some(file));
    let status = window.ok("tab.status", json!({ "session_id": ids[1] }));
    assert_eq!(status["tab_id"], json!(ids[1]));
    assert_eq!(status["session_id"], Value::Null, "status starts nothing");
    let waited = window.ok("tab.wait", json!({ "target": ids[1] }));
    assert_eq!(waited["session_id"], Value::Null);
    let history = window.ok("msg.history", json!({ "session_id": ids[1] }));
    assert_eq!(history["messages"], json!([]));
    let sent = window.ok(
        "tab.send",
        json!({ "session_id": ids[1], "text": "echo cold-$((1+1))" }),
    );
    window.see(&sent["session_id"], "cold-2");
}

#[test]
fn the_cli_shows_and_accepts_the_uuid() {
    let tmp = TempDir::new("cli");
    let mut window = Window::open(None);
    let number = window.open_tab(&tmp.0);
    let id = window.ids()[1].clone();

    let cli = |window: &mut Window, args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let socket = window.socket.clone();
        window.pump(move || {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run_with_io(&args, &socket, None, &mut out, &mut err);
            (
                code,
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        })
    };

    let (code, out, err) = cli(&mut window, &["rusterm", "tab", "status", &id, "--json"]);
    assert_eq!(code, Some(0), "{err}");
    let status: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(status["session_id"], json!(number));
    assert_eq!(status["tab_id"], json!(id));

    let (code, out, _) = cli(&mut window, &["rusterm", "tab", "status", &id]);
    assert_eq!(code, Some(0));
    assert!(out.contains(&format!("tab_id: {id}")), "{out}");

    let (code, out, _) = cli(&mut window, &["rusterm", "tab", "list", "--json"]);
    assert_eq!(code, Some(0));
    let list: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(list["tabs"][1]["tab_id"], json!(id));

    for args in [
        &["rusterm", "tab", "send", &id, "echo cli-$((2+3))"][..],
        &["rusterm", "tab", "read", &id],
        &["rusterm", "tab", "focus", &id],
        &["rusterm", "tab", "move", &id, "--left"],
        &["rusterm", "tab", "pin", &id],
        &["rusterm", "tab", "unpin", &id],
        &["rusterm", "msg", "send", &id, "# hello"],
        &["rusterm", "msg", "history", "--session", &id],
        &["rusterm", "tab", "close", &id],
    ] {
        let (code, _, err) = cli(&mut window, args);
        assert_eq!(code, Some(0), "{args:?}: {err}");
    }

    let (code, _, err) = cli(&mut window, &["rusterm", "tab", "send", UNKNOWN, "x"]);
    assert_ne!(code, Some(0));
    assert!(err.contains(&format!("no tab with id {UNKNOWN}")), "{err}");

    let (code, _, err) = cli(&mut window, &["rusterm", "tab", "status", "nonsense"]);
    assert_ne!(code, Some(0));
    assert!(err.contains("nonsense"), "{err}");
}

#[test]
fn the_mcp_tools_accept_the_uuid() {
    let tmp = TempDir::new("mcp");
    let mut window = Window::open(None);
    let number = window.open_tab(&tmp.0);
    let id = window.ids()[1].clone();

    let call = |window: &mut Window, name: &str, arguments: Value| -> (bool, String) {
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        });
        let mut input = serde_json::to_string(&request).unwrap();
        input.push('\n');
        let socket = window.socket.clone();
        let raw = window.pump(move || {
            let mut out = Vec::new();
            rusterm::mcp::serve_io(Cursor::new(input.into_bytes()), &mut out, &socket).unwrap();
            String::from_utf8(out).unwrap()
        });
        let response: Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
        let result = &response["result"];
        (
            result["isError"].as_bool().unwrap_or(true),
            result["content"][0]["text"]
                .as_str()
                .map_or_else(|| response.to_string(), str::to_owned),
        )
    };

    let by_id = |extra: Value| {
        let mut arguments = extra;
        arguments["session_id"] = json!(id);
        arguments
    };
    for (tool, arguments) in [
        ("rusterm_tab_status", by_id(json!({}))),
        ("rusterm_read_screen", by_id(json!({}))),
        ("rusterm_send_input", by_id(json!({ "text": "true" }))),
        ("rusterm_focus_tab", by_id(json!({}))),
        ("rusterm_move_tab", by_id(json!({ "delta": -1 }))),
        ("rusterm_pin_tab", by_id(json!({ "pinned": true }))),
        ("rusterm_pin_tab", by_id(json!({ "pinned": false }))),
        ("rusterm_wait_session", by_id(json!({}))),
        (
            "rusterm_rename_tab",
            by_id(json!({ "session_name": "by-id" })),
        ),
        (
            "rusterm_set_tab_auto_nudge",
            by_id(json!({ "mode": "off" })),
        ),
        (
            "rusterm_send_message",
            json!({ "to": id, "message": "# hi" }),
        ),
        ("rusterm_message_history", by_id(json!({}))),
        ("rusterm_close_tab", by_id(json!({}))),
    ] {
        let (failed, text) = call(&mut window, tool, arguments);
        assert!(!failed, "{tool}: {text}");
        if tool == "rusterm_tab_status" {
            let status: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(status["session_id"], json!(number));
            assert_eq!(status["tab_id"], json!(id));
        }
    }

    let (failed, text) = call(
        &mut window,
        "rusterm_tab_status",
        json!({ "session_id": UNKNOWN }),
    );
    assert!(failed && text.contains("no tab with id"), "{text}");
    let (failed, text) = call(
        &mut window,
        "rusterm_tab_status",
        json!({ "session_id": "nonsense" }),
    );
    assert!(failed && text.contains("session_id"), "{text}");
}

/// An older `rustermd` keeps a layout without tab ids.
#[test]
fn a_layout_without_ids_takes_them_from_the_file() {
    let tmp = TempDir::new("old-daemon");
    let file = tmp.0.join("workspaces.json");
    let id = "11111111-2222-4333-8444-555555555555";
    let store = json!({
        "version": 1,
        "selected": 0,
        "workspaces": [{ "name": "home", "folder": null, "selected": 0,
            "tabs": [{ "folder": "/tmp" }, { "tab_id": id, "folder": tmp.0 }] }],
    });
    fs::write(&file, serde_json::to_vec(&store).unwrap()).unwrap();

    let socket = PathBuf::from(format!("/tmp/hg-tid-old-{}.sock", std::process::id()));
    let _server = DaemonServer::start(&socket).expect("start daemon");
    let client = DaemonClient::connect(&socket).expect("connect daemon");
    let mut options = shell().options;
    options.args = vec!["-c".into(), "read x".into()];
    let live = client
        .spawn_session(SpawnSessionRequest::from_options(
            "home".to_owned(),
            options,
            false,
        ))
        .expect("spawn");
    let layout: DaemonLayout = serde_json::from_value(json!({
        "selected": 0,
        "workspaces": [{ "name": "home", "folder": null, "selected": 0,
            "tabs": [{ "folder": "/tmp", "live": live.id }, { "folder": tmp.0, "live": null }] }],
    }))
    .unwrap();
    client.save_layout(layout).expect("save layout");

    let gui = Harness::open(1000., 600., move |wake| {
        let control = socket.with_extension("ctl");
        rusterm::live_app_with_daemon_and_control(
            move || wake.wake(),
            || Ok(shell()),
            Clipboard::memory(),
            Some(file),
            Arc::new(rusterm::notify::NoopNotifier),
            socket,
            Some(control),
        )
    });
    // The window does not wait until rustermd has its layout (#352).
    let deadline = Instant::now() + PATIENCE;
    loop {
        let status = serde_json::to_value(client.status().expect("status")).unwrap();
        let told = &status["layout"]["workspaces"][0]["tabs"][1]["tab_id"];
        if *told == json!(id) {
            break;
        }
        assert!(Instant::now() < deadline, "{told}");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(gui);
    client.shutdown().expect("shutdown");
}

#[test]
fn the_id_survives_a_gui_that_attaches_to_the_daemon_again() {
    let socket = PathBuf::from(format!("/tmp/hg-tid-pty-{}.sock", std::process::id()));
    let _server = DaemonServer::start(&socket).expect("start daemon");
    let client = Arc::new(DaemonClient::connect(&socket).expect("connect daemon"));
    let attach = || {
        let socket = socket.clone();
        Harness::open(1000., 600., move |wake| {
            rusterm::live_app_with_daemon(
                move || wake.wake(),
                || Ok(shell()),
                Clipboard::memory(),
                None,
                Arc::new(rusterm::notify::NoopNotifier),
                socket,
            )
        })
    };
    // What the daemon holds, as it sends it.
    let status = || serde_json::to_value(client.status().expect("status")).unwrap();
    let held = |status: &Value| {
        (
            status["sessions"][0]["tab_id"].as_str().map(str::to_owned),
            status["layout"]["workspaces"][0]["tabs"][0]["tab_id"]
                .as_str()
                .map(str::to_owned),
        )
    };

    let mut first = attach();
    // The window does not wait for the start of the shell (#217).
    let deadline = Instant::now() + PATIENCE;
    let (session, layout) = loop {
        first.draw();
        let found = held(&status());
        // Neither for its layout (#352).
        if (found.0.is_some() && found.1.is_some()) || Instant::now() > deadline {
            break found;
        }
        first.take_wake(Duration::from_millis(15));
    };
    let id = session.expect("the daemon knows the tab id");
    assert_uuid(&id);
    assert_eq!(layout.as_deref(), Some(id.as_str()));
    drop(first);

    // Its end sends its layout. Before that the one of the first window can
    // still be there (#352).
    let second = attach();
    drop(second);
    assert_eq!(held(&status()), (Some(id.clone()), Some(id.clone())));

    let session = status()["sessions"][0]["id"].as_u64().unwrap();
    client
        .write_user(session, b"echo \"tab:$RUSTERM_TAB_ID\"\r")
        .expect("write");
    let deadline = Instant::now() + PATIENCE;
    let transport =
        rusterm::daemon_client::DaemonSessionTransport::new(Arc::clone(&client), session);
    loop {
        use rusterm::transport::SessionTransport;
        let lines = transport.tail_lines(100);
        if lines
            .iter()
            .any(|line| line.trim_end() == format!("tab:{id}"))
        {
            break;
        }
        assert!(Instant::now() < deadline, "{lines:?}");
        thread::sleep(Duration::from_millis(15));
    }
    client.shutdown().expect("shutdown");
}

#[test]
fn a_temporary_tty_tab_has_its_id_in_its_environment() {
    let dir = TempDir::new("tty");
    let out = dir.0.join("id");
    let mut window = Window::open(None);
    let socket = window.socket.clone();
    let params = json!({
        "argv": ["/bin/sh", "-c", "printf '%s\n' \"$RUSTERM_TAB_ID\" > \"$0\"; read x", out],
        "cwd": "/tmp",
    });
    let waiter = thread::spawn(move || send_request(&socket, "tty.run", params));
    let deadline = Instant::now() + PATIENCE;
    let written = loop {
        let written = fs::read_to_string(&out).unwrap_or_default();
        if written.ends_with('\n') {
            break written;
        }
        assert!(Instant::now() < deadline, "the program did not run");
        window.harness.take_wake(Duration::from_millis(10));
    };
    let tty = window
        .tabs()
        .into_iter()
        .find(|tab| tab["session_name"] == "Interactive TTY")
        .expect("the temporary tab");
    assert_eq!(written.trim_end(), tab_id(&tty));
    let index = window
        .tabs()
        .iter()
        .position(|tab| tab["session_name"] == "Interactive TTY")
        .unwrap();
    window.harness.draw();
    window
        .harness
        .runtime_mut()
        .activate(&format!("close-{index}"))
        .unwrap();
    window.harness.draw();
    let result = window.pump(move || waiter.join().expect("waiter"));
    assert_eq!(result.expect("tty.run")["cancelled"], true);
}
