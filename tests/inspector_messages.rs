//! Window tests for the `Messages` section in the Tab Inspector (#539 PR 2).
//!
//! Uses isolated temporary folders, sockets, and `/bin/sh` only.

#[path = "support/home.rs"]
mod home;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::cli::send_request;
use rusterm::terminal::SpawnOptions;
use rusterm::Launch;
use serde_json::{json, Value};
use surface::{Rect, Role};
use surface_app::{Event, Key, KeyOutcome, KeyPress, KeyStroke, Modifiers};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

const BIN: &str = env!("CARGO_BIN_EXE_rusterm");
const LIMIT: Duration = Duration::from_secs(20);
const WIDE: (f32, f32) = (1280., 800.);

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rusterm-imsg-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn socket_path(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = PathBuf::from(format!(
        "/tmp/rt-imsg-{label}-{}-{n}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

fn sh(script: &str, cwd: &Path) -> SpawnOptions {
    let mut options = SpawnOptions::new("/bin/sh", cwd)
        .args(["-c", script])
        .env("PATH", "/usr/bin:/bin")
        .env("PS1", "$ ");
    options.alone();
    options
}

fn fake_agent_options(cwd: &Path, flag: &Path) -> SpawnOptions {
    let exe = std::env::current_exe().expect("test executable");
    let mut options = SpawnOptions::new(exe, cwd)
        .args(["--exact", "stand_in_agent", "--ignored", "--nocapture"])
        .env("PATH", "/usr/bin:/bin")
        .env("RUST_TEST_THREADS", "1")
        .env("FAKE_READY_FLAG", flag);
    options.alone();
    options
}

#[test]
#[ignore = "stand-in agent process for inspector_messages tests"]
fn stand_in_agent() {
    let Ok(flag) = std::env::var("FAKE_READY_FLAG") else {
        return;
    };
    let flag = PathBuf::from(flag);
    // Put terminal in raw mode without echo.
    let mut orig: libc::termios = unsafe { std::mem::zeroed() };
    unsafe {
        libc::tcgetattr(0, &mut orig);
        let mut raw = orig;
        libc::cfmakeraw(&mut raw);
        libc::tcsetattr(0, libc::TCSANOW, &raw);
    }
    let draw = |state: &str, text: &str| {
        let cols = unsafe {
            let mut ws: libc::winsize = std::mem::zeroed();
            libc::ioctl(0, libc::TIOCGWINSZ, &mut ws);
            if ws.ws_col > 4 {
                ws.ws_col as usize
            } else {
                72
            }
        };
        let rule = "─".repeat(cols);
        let out = format!(
            "\x1b]7501;state={state}:app=claude-code\x1b\\\x1b[2J\x1b[1;1H{rule}\x1b[2;1H❯ {text}\x1b[K\x1b[3;1H{rule}\x1b[2;{}H",
            3 + text.chars().count()
        );
        let _ = std::io::stdout().write_all(out.as_bytes());
        let _ = std::io::stdout().flush();
    };
    let _ = std::io::stdout().write_all(b"\x1b[?2004h");
    draw("working", "");
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match std::io::stdin().read(&mut buf) {
                Ok(n @ 1..) => {
                    let _ = tx.send(buf[..n].to_vec());
                }
                _ => return,
            }
        }
    });
    let mut is_done = false;
    let mut line = String::new();
    let mut in_paste = false;
    let mut pending = Vec::<u8>::new();
    loop {
        if !is_done && flag.exists() {
            is_done = true;
            draw("done", &line);
        }
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(bytes) => {
                pending.extend(bytes);
                let mut i = 0;
                while i < pending.len() {
                    if pending[i..].starts_with(b"\x1b[200~") {
                        in_paste = true;
                        i += 6;
                    } else if pending[i..].starts_with(b"\x1b[201~") {
                        in_paste = false;
                        i += 6;
                    } else if !in_paste && (pending[i] == b'\r' || pending[i] == b'\n') {
                        line.clear();
                        i += 1;
                    } else if !in_paste && (pending[i] == 0x7f || pending[i] == 0x08) {
                        line.pop();
                        i += 1;
                    } else {
                        let ch = pending[i] as char;
                        if ch >= ' ' && ch != '\x7f' {
                            line.push(ch);
                        }
                        i += 1;
                    }
                }
                pending.clear();
                draw(if is_done { "done" } else { "working" }, &line);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    unsafe {
        libc::tcsetattr(0, libc::TCSANOW, &orig);
    }
}

struct MsgWindow {
    harness: Harness,
    socket: PathBuf,
    _scratch: Scratch,
}

impl MsgWindow {
    fn open(size: (f32, f32), tabs: Vec<Value>, script: &str) -> Self {
        let scratch = Scratch::new("win");
        let file = scratch.path().join("workspaces.json");
        let initial = json!({
            "version": 2,
            "profile": { "id": "default", "name": "Default" },
            "selected": 0,
            "inspector_open": true,
            "workspaces": [{
                "name": "home",
                "folder": null,
                "selected": 0,
                "tabs": tabs,
            }],
        });
        std::fs::write(&file, serde_json::to_vec(&initial).unwrap()).unwrap();
        let socket = socket_path("win");
        let for_app = socket.clone();
        let script = script.to_owned();
        let root_for_sh = scratch.path().to_path_buf();
        let harness = Harness::open(size.0, size.1, move |wake| {
            let script = script.clone();
            let root_for_sh = root_for_sh.clone();
            rusterm::live_app_with_control(
                move || wake.wake(),
                move || {
                    Ok(Launch {
                        options: sh(&script, &root_for_sh),
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                Some(file.clone()),
                for_app.clone(),
            )
        });
        Self {
            harness,
            socket,
            _scratch: scratch,
        }
    }

    fn open_with_agent(size: (f32, f32), tabs: Vec<Value>) -> Self {
        let scratch = Scratch::new("agent");
        let file = scratch.path().join("workspaces.json");
        let flag = scratch.path().join("ready");
        let initial = json!({
            "version": 2,
            "profile": { "id": "default", "name": "Default" },
            "selected": 0,
            "inspector_open": true,
            "workspaces": [{
                "name": "home",
                "folder": null,
                "selected": 0,
                "tabs": tabs,
            }],
        });
        std::fs::write(&file, serde_json::to_vec(&initial).unwrap()).unwrap();
        let socket = socket_path("agent");
        let for_app = socket.clone();
        let root_for_sh = scratch.path().to_path_buf();
        let harness = Harness::open(size.0, size.1, move |wake| {
            let root_for_sh = root_for_sh.clone();
            let flag = flag.clone();
            rusterm::live_app_with_control(
                move || wake.wake(),
                move || {
                    Ok(Launch {
                        options: fake_agent_options(&root_for_sh, &flag),
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                Some(file.clone()),
                for_app.clone(),
            )
        });
        Self {
            harness,
            socket,
            _scratch: scratch,
        }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let socket = self.socket.clone();
        let name = method.to_owned();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || tx.send(send_request(&socket, &name, params)));
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Ok(result) = rx.try_recv() {
                return result.unwrap_or_else(|why| panic!("{method}: {why}"));
            }
            assert!(Instant::now() < deadline, "no answer to {method}");
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn rpc_no_wait(&self, method: &str, params: Value) -> mpsc::Receiver<Result<Value, String>> {
        let socket = self.socket.clone();
        let name = method.to_owned();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(send_request(&socket, &name, params));
        });
        rx
    }

    fn wait_rpc(&mut self, rx: &mpsc::Receiver<Result<Value, String>>, what: &str) -> Value {
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Ok(result) = rx.try_recv() {
                return result.unwrap_or_else(|why| panic!("{what}: {why}"));
            }
            assert!(Instant::now() < deadline, "timeout waiting for {what}");
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn wait_for(&mut self, what: &str, mut done: impl FnMut(&Harness) -> bool) {
        let deadline = Instant::now() + LIMIT;
        while !done(&self.harness) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(self.harness.take_wake(left), "timed out waiting for {what}");
            self.harness.draw();
        }
    }

    fn shows(&mut self, id: &str) {
        self.wait_for(id, |h| has(h, id));
    }

    fn tab_list(&mut self) -> Vec<Value> {
        // Saved tabs after index 0 start on first show; activate session-1
        // once so both tabs spawn and report before returning to session-0.
        if has(&self.harness, "session-1") {
            press(&mut self.harness, "session-1");
            press(&mut self.harness, "session-0");
        }
        let deadline = Instant::now() + LIMIT;
        loop {
            let list = self.rpc("tab.list", json!({}));
            if let Some(tabs) = list["tabs"].as_array() {
                if !tabs.is_empty()
                    && tabs.iter().all(|t| {
                        t["session_id"].is_u64()
                            && matches!(t["status"].as_str(), Some("running" | "done"))
                    })
                {
                    return tabs.clone();
                }
            }
            assert!(Instant::now() < deadline, "tabs did not start");
            self.harness.take_wake(Duration::from_millis(20));
        }
    }

    fn msg_queue_cli(&mut self, sid: u64, profile: &str) -> Value {
        let socket = self.socket.clone();
        let profile = profile.to_owned();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut cmd = Command::new(BIN);
            cmd.alone();
            let out = cmd
                .env("RUSTERM_SOCKET", &socket)
                .env("RUSTERM_SESSION_ID", sid.to_string())
                .env("RUSTERM_PROFILE_ID", &profile)
                .args(["msg", "queue", "--json"])
                .stdin(Stdio::null())
                .output();
            let _ = tx.send(out);
        });
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Ok(res) = rx.try_recv() {
                let output = res.expect("run rusterm msg queue");
                assert!(
                    output.status.success(),
                    "msg queue failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                return serde_json::from_slice(&output.stdout).expect("json queue output");
            }
            assert!(Instant::now() < deadline, "msg queue cli timed out");
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn term_size(&mut self) -> (u32, u32) {
        let deadline = Instant::now() + LIMIT;
        loop {
            self.harness.draw();
            let dom = self.harness.runtime().dom();
            if let Some(bar) = dom.by_id("status-bar") {
                let mut stack = vec![bar];
                while let Some(cur) = stack.pop() {
                    let d = dom.get(cur).unwrap();
                    for text in [d.text_value().unwrap_or_default(), d.name()] {
                        if let Some((c, r)) = text.trim().split_once(" × ") {
                            if let (Ok(cols), Ok(rows)) = (c.parse::<u32>(), r.parse::<u32>()) {
                                return (cols, rows);
                            }
                        }
                    }
                    stack.extend(dom.children(cur));
                }
            }
            assert!(Instant::now() < deadline, "no terminal size in status bar");
            self.harness.take_wake(Duration::from_millis(10));
        }
    }
}

impl Drop for MsgWindow {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn has(h: &Harness, id: &str) -> bool {
    h.runtime().dom().by_id(id).is_some()
}

fn press(h: &mut Harness, id: &str) {
    h.runtime_mut()
        .activate(id)
        .unwrap_or_else(|err| panic!("activate {id}: {err:?}"));
    h.draw();
    h.draw();
}

fn key(h: &mut Harness, k: Key, modifiers: Modifiers) {
    let p = KeyPress::new(k.clone(), modifiers);
    if !h.runtime_mut().key(&p).unwrap() {
        let outcome = h
            .runtime_mut()
            .key_stroke(&KeyStroke::new(Some(k), modifiers), || None)
            .unwrap();
        if let KeyOutcome::Dispatch(event) = outcome {
            h.runtime_mut().dispatch(event).unwrap();
        }
    }
    h.draw();
    h.draw();
}

fn focus_id(h: &mut Harness, id: &str) {
    h.runtime_mut().queue().focus(id);
    h.runtime_mut().flush().expect("flush focus");
    h.draw();
}

fn expanded_of(h: &Harness, id: &str) -> Option<bool> {
    let dom = h.runtime().dom();
    let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
    dom.get(node).unwrap().expanded_state()
}

fn checked_of(h: &Harness, id: &str) -> Option<bool> {
    let dom = h.runtime().dom();
    let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
    dom.get(node).unwrap().is_checked()
}

fn role_of(h: &Harness, id: &str) -> Role {
    let dom = h.runtime().dom();
    let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
    dom.get(node).unwrap().role()
}

fn bounds_of(h: &Harness, id: &str) -> Rect {
    let dom = h.runtime().dom();
    let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
    h.runtime().computed().expect("layout").nodes[node.index()].bounds
}

fn texts_of(h: &Harness, id: &str) -> String {
    let dom = h.runtime().dom();
    let root = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(next) = stack.pop() {
        let data = dom.get(next).unwrap();
        if let Some(t) = data.text_value() {
            out.push(t.to_owned());
        }
        let children: Vec<_> = dom.children(next).collect();
        stack.extend(children.into_iter().rev());
    }
    out.join(" ")
}

fn term_input_id(h: &Harness) -> String {
    let dom = h.runtime().dom();
    dom.iter()
        .find_map(|(_, node)| {
            let id = node.stable_id()?;
            id.starts_with("terminal-input-").then(|| id.to_owned())
        })
        .expect("terminal-input node")
}

/// Stand-in agent that immediately reports idle/done with a prompt.
const IDLE_SCRIPT: &str = r#"stty -echo
printf '\033]7501;state=done:app=claude-code\033\\'
printf '\033]133;A\007❯ \033]133;B\007'
while IFS= read -r line; do
  case "$line" in
    exit) exit 0 ;;
  esac
done
"#;

#[test]
fn messages_section_header_badge_waiting_delivered_and_sent() {
    let dir = Scratch::new("dirs");
    let root = dir.path();
    let mut w = MsgWindow::open_with_agent(
        WIDE,
        vec![json!({ "folder": root }), json!({ "folder": root })],
    );
    w.shows("inspector-section-messages");
    assert_eq!(
        expanded_of(&w.harness, "inspector-section-messages"),
        Some(false),
        "Messages must be folded at first"
    );
    assert!(
        texts_of(&w.harness, "inspector-section-messages").contains("None waiting"),
        "empty folded header must say None waiting"
    );

    let tabs = w.tab_list();
    let sid0 = tabs[0]["session_id"].as_u64().unwrap();
    let sid1 = tabs[1]["session_id"].as_u64().unwrap();
    let profile = tabs[0]["profile_id"].as_str().unwrap().to_owned();

    // Unfold Messages on empty tab: shows single quiet empty line (matching design).
    press(&mut w.harness, "inspector-section-messages");
    w.shows("inspector-messages");
    assert!(
        texts_of(&w.harness, "inspector-messages")
            .contains("No messages. What other tabs send to this tab appears here."),
        "empty Messages section must match design empty copy"
    );
    press(&mut w.harness, "session-1");
    w.wait_for("beta busy", |h| has(h, "inspector-section-messages"));

    // Send a message from tab 0 to busy tab 1 -> queued.
    let send = w.rpc(
        "msg.send",
        json!({
            "to": sid1.to_string(),
            "from_session_id": sid0,
            "from_label": "alpha",
            "message": "queued check message",
        }),
    );
    assert_eq!(send["deliveries"][0]["status"], "queued");

    w.shows("inspector-section-messages-badge");
    w.shows("inspector-queue-count");
    w.shows("session-1-queue");
    let cli_queue = w.msg_queue_cli(sid1, &profile);
    let cli_count = cli_queue["messages"].as_array().unwrap().len();
    assert_eq!(cli_count, 1);
    assert!(texts_of(&w.harness, "inspector-section-messages").contains("1 waiting"));
    assert!(texts_of(&w.harness, "inspector-queue-count").contains('1'));
    assert!(texts_of(&w.harness, "session-1-queue").contains('1'));

    // Waiting message must appear above in WAITING and NOT twice in Received.
    let body = texts_of(&w.harness, "inspector-card-messages");
    let occurrences = body.matches("queued check message").count();
    assert_eq!(
        occurrences, 1,
        "waiting message must not be duplicated in Received: {body}"
    );

    // On sender tab (tab 0), Sent shows it as Waiting.
    press(&mut w.harness, "session-0");
    press(&mut w.harness, "inspector-messages-dir-sent");
    w.wait_for("sender shows Waiting", |h| {
        let txt = texts_of(h, "inspector-card-messages");
        txt.contains("queued check message") && txt.contains("Waiting")
    });

    // Check msg.history JSON includes sent_at_ms > 0.
    let hist = w.rpc("msg.history", json!({ "session_id": sid1, "limit": 5 }));
    let sent_at_ms = hist["messages"][0]["sent_at_ms"]
        .as_u64()
        .expect("sent_at_ms field in msg.history");
    assert!(sent_at_ms > 0, "sent_at_ms must be non-zero");

    // Flip tab 1 to done (via its flag file) so the queued message is delivered.
    std::fs::write(w._scratch.path().join("ready"), b"ok").unwrap();
    let deadline = Instant::now() + LIMIT;
    while !(texts_of(&w.harness, "inspector-card-messages").contains("Delivered")
        && !has(&w.harness, "inspector-section-messages-badge"))
    {
        if Instant::now() >= deadline {
            let hist = w.rpc("msg.history", json!({ "limit": 10 }));
            let queue = w.msg_queue_cli(sid1, &profile);
            let card0 = texts_of(&w.harness, "inspector-card-messages");
            press(&mut w.harness, "session-1");
            let card1 = texts_of(&w.harness, "inspector-card-messages");
            let tabs = w.rpc("tab.list", json!({}));
            panic!("timed out waiting for queued delivered\ncard0={card0}\ncard1={card1}\nqueue={queue}\nhist={hist}\ntabs={tabs}");
        }
        w.harness.take_wake(Duration::from_millis(50));
        w.harness.draw();
    }
    assert!(!has(&w.harness, "inspector-queue-count"));
    assert!(!has(&w.harness, "session-1-queue"));
    assert_eq!(
        w.msg_queue_cli(sid1, &profile)["messages"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // On receiver tab 1, Received now shows it as Delivered (not Waiting).
    press(&mut w.harness, "session-1");
    press(&mut w.harness, "inspector-messages-dir-received");
    w.wait_for("receiver shows Delivered", |h| {
        let txt = texts_of(h, "inspector-card-messages");
        txt.contains("queued check message") && txt.contains("Delivered")
    });
    assert!(texts_of(&w.harness, "inspector-section-messages").contains("None waiting"));
}

#[test]
fn messages_section_shows_failed_reason_and_updates_without_polling() {
    let dir = Scratch::new("fail");
    let root = dir.path();
    let mut w = MsgWindow::open(
        WIDE,
        vec![json!({ "folder": root }), json!({ "folder": root })],
        IDLE_SCRIPT,
    );
    w.shows("inspector-section-messages");
    press(&mut w.harness, "inspector-section-messages");
    w.shows("inspector-messages");

    let tabs = w.tab_list();
    let sid0 = tabs[0]["session_id"].as_u64().unwrap();
    let sid1 = tabs[1]["session_id"].as_u64().unwrap();

    // Send a message exceeding 64 KiB -> immediate failed record with reason.
    let big = "x".repeat(65 * 1024);
    let rx = w.rpc_no_wait(
        "msg.send",
        json!({
            "to": sid1.to_string(),
            "from_session_id": sid0,
            "from_label": "alpha",
            "message": big,
        }),
    );
    let resp = w.wait_rpc(&rx, "oversize msg.send");
    assert_eq!(resp["deliveries"][0]["status"], "failed");

    // Receiver tab 1 shows Not delivered with reason right after switching/live wake.
    press(&mut w.harness, "session-1");
    w.wait_for("failed message shown", |h| {
        let txt = texts_of(h, "inspector-card-messages");
        txt.contains("Not delivered:") && txt.contains("64 KiB")
    });

    // While tab 1's Messages section stays open, a direct delivery sent from another
    // thread updates the open list automatically without any polling timer.
    let rx2 = w.rpc_no_wait(
        "msg.send",
        json!({
            "to": sid1.to_string(),
            "from_session_id": sid0,
            "from_label": "alpha",
            "message": "live update hello",
        }),
    );
    let resp2 = w.wait_rpc(&rx2, "live delivery msg.send");
    let _ = resp2;
    w.wait_for("live message recorded in open list", |h| {
        texts_of(h, "inspector-card-messages").contains("live update hello")
    });
}

#[test]
fn messages_section_show_all_direction_keys_and_keeps_focus_and_size() {
    let dir = Scratch::new("keys");
    let root = dir.path();
    let mut w = MsgWindow::open_with_agent(
        WIDE,
        vec![json!({ "folder": root }), json!({ "folder": root })],
    );
    w.shows("inspector-section-messages");

    let term = term_input_id(&w.harness);
    focus_id(&mut w.harness, &term);
    let size_before = w.term_size();

    let tabs = w.tab_list();
    let sid0 = tabs[0]["session_id"].as_u64().unwrap();
    let sid1 = tabs[1]["session_id"].as_u64().unwrap();

    // Queue 7 messages from tab 0 to tab 1 while tab 1 is busy.
    for i in 1..=7 {
        let res = w.rpc(
            "msg.send",
            json!({
                "to": sid1.to_string(),
                "from_session_id": sid0,
                "from_label": "alpha",
                "message": format!("entry-{i}"),
            }),
        );
        assert_eq!(res["deliveries"][0]["status"], "queued");
    }

    // Focus stays on terminal and size unchanged after incoming messages.
    assert_eq!(w.harness.runtime().focused(), Some(term.as_str()));
    assert_eq!(w.term_size(), size_before);

    // Unfold Messages on tab 0 (Sent has 7 entries -> shows 5 + Show all (7)).
    press(&mut w.harness, "inspector-section-messages");
    assert_eq!(w.term_size(), size_before);

    // Keyboard: focus Received radio, ArrowRight focuses Sent, Space selects Sent.
    focus_id(&mut w.harness, "inspector-messages-dir-received");
    assert_eq!(
        checked_of(&w.harness, "inspector-messages-dir-received"),
        Some(true)
    );
    key(&mut w.harness, Key::ArrowRight, Modifiers::default());
    assert_eq!(
        w.harness.runtime().focused(),
        Some("inspector-messages-dir-sent")
    );
    key(&mut w.harness, Key::Space, Modifiers::default());
    assert_eq!(
        checked_of(&w.harness, "inspector-messages-dir-sent"),
        Some(true)
    );

    w.shows("inspector-messages-show-all");
    let show_all_label = texts_of(&w.harness, "inspector-messages-show-all");
    assert!(
        show_all_label.contains("Show all (7)"),
        "got: {show_all_label}"
    );
    let shown_before = texts_of(&w.harness, "inspector-card-messages");
    assert!(shown_before.contains("entry-7"));
    assert!(shown_before.contains("entry-3"));
    assert!(!shown_before.contains("entry-2"));

    // Press Show all via keyboard: all 7 shown, button gone, focus is not None.
    focus_id(&mut w.harness, "inspector-messages-show-all");
    key(&mut w.harness, Key::Enter, Modifiers::default());
    w.wait_for("all 7 entries shown", |h| {
        texts_of(h, "inspector-card-messages").contains("entry-1")
    });
    assert!(!has(&w.harness, "inspector-messages-show-all"));
    assert!(
        w.harness.runtime().focused().is_some(),
        "focus must move after Show all disappears, never to None"
    );

    // Switching direction resets Show all.
    press(&mut w.harness, "inspector-messages-dir-received");
    press(&mut w.harness, "inspector-messages-dir-sent");
    w.shows("inspector-messages-show-all");

    // Switching tabs also resets Show all.
    press(&mut w.harness, "inspector-messages-show-all");
    assert!(!has(&w.harness, "inspector-messages-show-all"));
    press(&mut w.harness, "session-1");
    press(&mut w.harness, "session-0");
    w.shows("inspector-messages-show-all");
    assert_eq!(w.term_size(), size_before);

    let _ = w
        .harness
        .runtime_mut()
        .dispatch(Event::FocusNext { reverse: false });
    // Suppress unused import warning on role_of if empty branch no longer calls it.
    let _ = role_of(&w.harness, "inspector-messages-direction");
}

#[test]
fn messages_section_in_shell_tab_and_default_folded() {
    let dir = Scratch::new("shell");
    let root = dir.path();
    let mut w = MsgWindow::open(WIDE, vec![json!({ "folder": root })], "stty -echo; read a");
    w.shows("inspector-section-overview");
    w.shows("inspector-section-messages");
    assert!(!has(&w.harness, "inspector-section-processes"));
    assert!(!has(&w.harness, "inspector-section-questions"));
    assert_eq!(
        expanded_of(&w.harness, "inspector-section-messages"),
        Some(false)
    );
    let oy = bounds_of(&w.harness, "inspector-section-overview").y;
    let my = bounds_of(&w.harness, "inspector-section-messages").y;
    assert!(oy < my, "Messages must sit below Overview on shell tab");
    let _ = Write::flush(&mut std::io::sink());
}

#[test]
fn messages_section_refreshes_on_reopen_and_resets_show_all_when_tab_changes_while_hidden() {
    let dir = Scratch::new("reopen");
    let root = dir.path();
    let mut w = MsgWindow::open(
        WIDE,
        vec![json!({ "folder": root }), json!({ "folder": root })],
        IDLE_SCRIPT,
    );
    w.shows("inspector-section-messages");
    let tabs = w.tab_list();
    let sid0 = tabs[0]["session_id"].as_u64().unwrap();
    let sid1 = tabs[1]["session_id"].as_u64().unwrap();

    // Send 7 messages from tab 0 to tab 1 (fail oversize so no delivery wait needed).
    let big = "x".repeat(65 * 1024);
    for i in 1..=7 {
        let res = w.rpc(
            "msg.send",
            json!({
                "to": sid1.to_string(),
                "from_session_id": sid0,
                "from_label": "alpha",
                "message": format!("reopen-{i}-{big}"),
            }),
        );
        assert_eq!(res["deliveries"][0]["status"], "failed");
    }

    // Open Messages on tab 0, switch to Sent, expand Show all (7).
    press(&mut w.harness, "inspector-section-messages");
    press(&mut w.harness, "inspector-messages-dir-sent");
    w.shows("inspector-messages-show-all");
    press(&mut w.harness, "inspector-messages-show-all");
    assert!(!has(&w.harness, "inspector-messages-show-all"));

    // Fold Messages, record an 8th message while folded, then unfold on the same tab.
    press(&mut w.harness, "inspector-section-messages");
    assert_eq!(
        expanded_of(&w.harness, "inspector-section-messages"),
        Some(false)
    );
    let res8 = w.rpc(
        "msg.send",
        json!({
            "to": sid1.to_string(),
            "from_session_id": sid0,
            "from_label": "alpha",
            "message": format!("reopen-8-{big}"),
        }),
    );
    assert_eq!(res8["deliveries"][0]["status"], "failed");

    press(&mut w.harness, "inspector-section-messages");
    w.wait_for("8th message appears immediately on reopen", |h| {
        texts_of(h, "inspector-card-messages").contains("reopen-8-")
    });

    // While Messages is folded, switch away to tab 1 and back to tab 0:
    // Show all must be reset when unfolded again on tab 0.
    press(&mut w.harness, "inspector-section-messages");
    press(&mut w.harness, "session-1");
    press(&mut w.harness, "session-0");
    press(&mut w.harness, "inspector-section-messages");
    w.shows("inspector-messages-show-all");
    assert!(
        texts_of(&w.harness, "inspector-messages-show-all").contains("Show all (8)"),
        "expected Show all (8) after hidden tab switch, got: {}",
        texts_of(&w.harness, "inspector-messages-show-all")
    );
}
