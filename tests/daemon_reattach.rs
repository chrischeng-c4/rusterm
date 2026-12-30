//! Phase 2 & 3 integration tests for `rustermd` background PTY daemon,
//! seamless GUI re-attach, resize deduplication, frame coalescing, orphan-free
//! shutdown, and the `⌘Q` Quit Choice Dialog (Stitch screen
//! `2fd783aba7f2439891285dff2286e494`).
//!
//! Every test uses an isolated temporary socket path and NEVER touches the
//! user's live `/tmp/rusterm-pty-<uid>.sock`.

mod support;

#[path = "support/rusterm_bin.rs"]
mod rusterm_bin;

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusterm::daemon::{
    resolve_pty_socket_path, DaemonEvent, DaemonLayout, DaemonServer, DaemonState, DaemonTabLayout,
    DaemonWorkspaceLayout, SpawnSessionRequest, DAEMON_PROTOCOL_VERSION,
};
use rusterm::daemon_client::{DaemonClient, DaemonSessionTransport};
use rusterm::terminal::{ExitStatus, SpawnOptions, State};
use rusterm::transport::SessionTransport;
use rusterm::Launch;
use support::home::Alone;
use support::{alive, pid_on, sh as support_sh, wait_until_gone, PATIENCE};
use surface_app::Event;
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

static SOCKET_SEQ: AtomicU64 = AtomicU64::new(0);

fn isolated_socket(name: &str) -> PathBuf {
    let n = SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
    PathBuf::from(format!(
        "/tmp/hg-pty-{}-{}-{n}.sock",
        std::process::id(),
        name
    ))
}

fn sh_spawn_req(workspace: &str, script: &str) -> SpawnSessionRequest {
    let mut options = SpawnOptions::new("/bin/sh", "/")
        .args(["-c", script])
        .env("PATH", "/usr/bin:/bin")
        .env("PS1", "$ ");
    options.alone();
    SpawnSessionRequest::from_options(workspace.to_owned(), options, false)
}

fn wait_for_tail(transport: &dyn SessionTransport, needle: &str) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let lines = transport.tail_lines(200);
        if lines.iter().any(|line| line.contains(needle)) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timeout waiting for {needle:?}; tail:\n{}",
            lines.join("\n")
        );
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn dom_texts(harness: &Harness) -> String {
    let dom = harness.runtime().dom();
    let mut stack = vec![dom.by_id("window").expect("window node")];
    let mut out = String::new();
    while let Some(node) = stack.pop() {
        out.push_str(dom.get(node).unwrap().name());
        out.push('\n');
        stack.extend(dom.children(node));
    }
    out
}

/// "Stop all" closes the window after it looked for the Claude sessions.
fn wait_for_close(harness: &mut Harness) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        harness.draw();
        if harness.runtime_mut().take_close() {
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "no close: {}", dom_texts(harness));
        let _ = harness.take_wake(left.min(Duration::from_millis(50)));
    }
}

fn harness_grid_text(harness: &Harness, session_id: u64) -> Option<String> {
    let dom = harness.runtime().dom();
    let id = dom.by_id(&format!("terminal-grid-{session_id}"))?;
    Some(dom.get(id).ok()?.cell_grid_value()?.text())
}

fn wait_harness_sees(harness: &mut Harness, session_id: u64, needle: &str) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        harness.draw();
        if harness_grid_text(harness, session_id).is_some_and(|t| t.contains(needle)) {
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero(),
            "timeout waiting for GUI grid {session_id} to contain {needle:?}; text={:?}",
            harness_grid_text(harness, session_id)
        );
        let _ = harness.take_wake(left.min(Duration::from_millis(50)));
    }
}

#[test]
fn resolve_pty_socket_path_honors_env_override_and_defaults_to_uid_path() {
    let custom = resolve_pty_socket_path(Some(OsStr::new("/tmp/custom-rusterm-pty.sock")));
    assert_eq!(custom, PathBuf::from("/tmp/custom-rusterm-pty.sock"));

    let empty = resolve_pty_socket_path(Some(OsStr::new("")));
    let default = resolve_pty_socket_path(None);
    assert_eq!(empty, default);

    // SAFETY: plain POSIX syscall.
    let uid = unsafe { libc::geteuid() };
    assert_eq!(
        default,
        PathBuf::from(format!("/tmp/rusterm-pty-{uid}.sock"))
    );
}

#[test]
fn daemon_socket_is_0600_and_protocol_handshake_works() {
    let sock = isolated_socket("perm");
    let server = DaemonServer::start(&sock).expect("start daemon server");

    let mode = std::fs::metadata(&sock)
        .expect("socket metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "PTY daemon socket must be owner-only 0600");

    let client = DaemonClient::connect(&sock).expect("connect daemon");
    let hello = client
        .hello(DAEMON_PROTOCOL_VERSION)
        .expect("protocol handshake");
    assert_eq!(hello.protocol_version, DAEMON_PROTOCOL_VERSION);
    assert_eq!(hello.daemon_pid, std::process::id());
    assert_eq!(hello.session_count, 0);

    let mismatch = client.hello(DAEMON_PROTOCOL_VERSION + 99);
    assert!(
        mismatch.is_err(),
        "mismatched protocol version must be rejected"
    );

    client.shutdown().expect("shutdown daemon");
    server.join();
    assert!(!sock.exists(), "socket must be unlinked after shutdown");
}

#[test]
fn detach_does_not_sighup_and_reattach_restores_scrollback_status_and_seq() {
    let sock = isolated_socket("reattach");
    let server = DaemonServer::start(&sock).expect("start daemon");

    let script = concat!(
        "trap 'echo GOT_SIGHUP; exit 99' HUP; ",
        "i=1; while [ $i -le 35 ]; do echo line-$i; i=$((i+1)); done; ",
        "printf '\\033]7501;state=working:app=claude-code\\007'; ",
        "echo ready; ",
        "read first; echo \"first:$first\"; ",
        "read second; echo \"second:$second\"; ",
        "read hold"
    );

    // Client A spawns session, writes user input, then drops (detaches).
    let (session_id, pid_str) = {
        let client_a = Arc::new(DaemonClient::connect(&sock).expect("connect A"));
        let info = client_a
            .spawn_session(sh_spawn_req("alpha", script))
            .expect("spawn session");
        let transport_a = DaemonSessionTransport::new(Arc::clone(&client_a), info.id);
        wait_for_tail(&transport_a, "ready");

        // Wait until OSC 7501 status is visible.
        let deadline = Instant::now() + PATIENCE;
        while transport_a.program_status().1.map(|s| s.state) != Some(State::Working) {
            assert!(Instant::now() < deadline, "OSC 7501 Working never arrived");
            std::thread::sleep(Duration::from_millis(15));
        }

        transport_a.write_user(b"from-a\r").expect("write_user");
        wait_for_tail(&transport_a, "first:from-a");
        assert_eq!(transport_a.user_input_seq(), 1);

        let pid: String = transport_a.pid().expect("pid").to_string();
        (info.id, pid)
        // Drop transport_a and client_a here — MUST NOT send SIGHUP!
    };

    std::thread::sleep(Duration::from_millis(120));
    assert!(
        alive(&pid_str),
        "detaching GUI client must NOT terminate or SIGHUP session PID {pid_str}"
    );

    // Client B re-attaches fresh to the same daemon socket.
    let client_b = Arc::new(DaemonClient::connect(&sock).expect("connect B"));
    let status = client_b.status().expect("daemon status");
    assert_eq!(status.sessions.len(), 1);
    assert_eq!(status.sessions[0].id, session_id);
    assert_eq!(status.sessions[0].workspace, "alpha");

    let transport_b = DaemonSessionTransport::new(Arc::clone(&client_b), session_id);
    let tail = transport_b.tail_lines(100);
    assert!(
        tail.iter().any(|l| l == "line-1") && tail.iter().any(|l| l == "first:from-a"),
        "full scrollback must survive re-attach:\n{}",
        tail.join("\n")
    );
    assert!(
        !tail.iter().any(|l| l.contains("GOT_SIGHUP")),
        "session must never receive SIGHUP on detach"
    );
    assert_eq!(
        transport_b.program_status().1.map(|s| (s.state, s.app)),
        Some((State::Working, Some("claude-code".to_owned())))
    );
    assert_eq!(transport_b.user_input_seq(), 1);

    // Send control input through Client B and verify seq stays 1.
    transport_b
        .send_control_input("from-b-ctl", true)
        .expect("send_control_input");
    wait_for_tail(&transport_b, "second:from-b-ctl");
    assert_eq!(transport_b.user_input_seq(), 1);

    // Explicit shutdown terminates child cleanly and removes socket.
    client_b.shutdown().expect("shutdown");
    server.join();
    wait_until_gone(&pid_str);
    assert!(!sock.exists());
}

#[test]
fn resize_deduplication_avoids_spurious_sigwinch_storms() {
    let sock = isolated_socket("resize");
    let server = DaemonServer::start(&sock).expect("start daemon");
    let client = Arc::new(DaemonClient::connect(&sock).expect("connect"));

    let script = concat!(
        "n=0; trap 'n=$((n+1)); echo \"WINCH=$n\"' WINCH; ",
        "echo ready; while :; do sleep 0.05; done"
    );
    let info = client
        .spawn_session(sh_spawn_req("ws", script))
        .expect("spawn");
    let transport = DaemonSessionTransport::new(Arc::clone(&client), info.id);
    wait_for_tail(&transport, "ready");

    // First resize to new dimensions triggers SIGWINCH.
    assert!(client.resize(info.id, 96, 26, 8, 16).expect("resize 1"));
    wait_for_tail(&transport, "WINCH=1");

    // Repeated identical (cols, rows, cell_w, cell_h) resizes are deduplicated.
    for _ in 0..5 {
        assert!(
            !client
                .resize(info.id, 96, 26, 8, 16)
                .expect("duplicate resize"),
            "identical resize must be deduplicated"
        );
    }
    std::thread::sleep(Duration::from_millis(150));
    let tail = transport.tail_lines(50);
    assert!(
        !tail.iter().any(|l| l.contains("WINCH=2")),
        "duplicate resizes must not send extra SIGWINCH:\n{}",
        tail.join("\n")
    );

    // Changing dimensions triggers the second SIGWINCH.
    assert!(client.resize(info.id, 102, 28, 8, 16).expect("resize 2"));
    wait_for_tail(&transport, "WINCH=2");

    client.shutdown().expect("shutdown");
    server.join();
}

#[test]
fn daemon_state_extension_hook_and_condvar_notify_on_status_and_exit() {
    let state = Arc::new(DaemonState::new());
    let events: Arc<(Mutex<Vec<DaemonEvent>>, std::sync::Condvar)> =
        Arc::new((Mutex::new(Vec::new()), std::sync::Condvar::new()));
    let captured = Arc::clone(&events);
    state.add_event_listener(Arc::new(move |ev| {
        captured.0.lock().unwrap().push(ev);
        captured.1.notify_all();
    }));

    let notifier = state.status_notifier();
    let initial_ver = *notifier.0.lock().unwrap();

    let info = state
        .spawn_session(sh_spawn_req(
            "ext-ws",
            "printf '\\033]7501;state=working:app=claude-code\\007'; echo hi; exit 0",
        ))
        .expect("spawn in state");
    let transport = state
        .get_transport(info.id)
        .expect("get_transport returns Arc<dyn SessionTransport>");

    // Wait via Condvar for natural exit without polling.
    let deadline = Instant::now() + PATIENCE;
    loop {
        if transport.program_status().0 == Some(ExitStatus::Code(0)) {
            break;
        }
        let guard = notifier.0.lock().unwrap();
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "timed out waiting on status Condvar");
        let _ = notifier.1.wait_timeout(guard, left).unwrap();
    }

    let final_ver = *notifier.0.lock().unwrap();
    assert!(final_ver > initial_ver, "Condvar version must advance");

    // `bump_status_notifier` runs before `emit_event(StatusChanged)`, so wait
    // within the same deadline for the event listener to receive it.
    let seen = {
        let mut guard = events.0.lock().unwrap();
        loop {
            if guard
                .iter()
                .any(|e| matches!(e, DaemonEvent::StatusChanged { id, .. } if *id == info.id))
            {
                break guard.clone();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "expected StatusChanged in {:?}",
                guard.clone()
            );
            guard = events.1.wait_timeout(guard, left).unwrap().0;
        }
    };
    assert!(
        seen.iter()
            .any(|e| matches!(e, DaemonEvent::SessionOpened { id, .. } if *id == info.id)),
        "expected SessionOpened in {seen:?}"
    );
    assert!(
        seen.iter()
            .any(|e| matches!(e, DaemonEvent::StatusChanged { id, .. } if *id == info.id)),
        "expected StatusChanged in {seen:?}"
    );

    state.shutdown();
}

#[test]
fn daemon_shutdown_kills_stubborn_process_groups_and_leaves_no_orphans() {
    let sock = isolated_socket("shutdown");
    let server = DaemonServer::start(&sock).expect("start daemon");
    let client = Arc::new(DaemonClient::connect(&sock).expect("connect"));

    let stubborn = client
        .spawn_session(sh_spawn_req(
            "ws",
            "trap '' HUP TERM; sleep 100 & echo \"child=$!;\"; wait; sleep 100",
        ))
        .expect("spawn stubborn");
    let normal = client
        .spawn_session(sh_spawn_req("ws", "echo normal-ready; exec sleep 100"))
        .expect("spawn normal");

    let t_stubborn = DaemonSessionTransport::new(Arc::clone(&client), stubborn.id);
    let t_normal = DaemonSessionTransport::new(Arc::clone(&client), normal.id);
    wait_for_tail(&t_stubborn, "child=");
    wait_for_tail(&t_normal, "normal-ready");

    let child_pid: String = t_stubborn
        .tail_lines(20)
        .join("\n")
        .split("child=")
        .nth(1)
        .expect("child pid")
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let root_a = stubborn.pid.expect("root a").to_string();
    let root_b = normal.pid.expect("root b").to_string();
    assert!(alive(&root_a) && alive(&root_b) && alive(&child_pid));

    client.shutdown().expect("shutdown daemon");
    server.join();

    wait_until_gone(&root_a);
    wait_until_gone(&root_b);
    wait_until_gone(&child_pid);
    assert!(!sock.exists());
}

#[test]
fn frame_coalescing_handles_high_throughput_flood_without_blocking() {
    let sock = isolated_socket("flood");
    let server = DaemonServer::start(&sock).expect("start daemon");
    let client = Arc::new(DaemonClient::connect(&sock).expect("connect"));

    let wakes = Arc::new(AtomicU64::new(0));
    let wake_count = Arc::clone(&wakes);
    let _sub = client
        .subscribe(move |_| {
            wake_count.fetch_add(1, Ordering::Relaxed);
        })
        .expect("subscribe");

    let info = client
        .spawn_session(sh_spawn_req(
            "flood",
            "yes 'abcdefghij klmnopqrst' | head -n 50000; echo flood-done",
        ))
        .expect("spawn flood");
    let transport = DaemonSessionTransport::new(Arc::clone(&client), info.id);
    wait_for_tail(&transport, "flood-done");

    let snap = transport.snapshot();
    assert!(snap.text().contains("flood-done"));
    assert!(
        wakes.load(Ordering::Relaxed) < 500,
        "16.67ms frame coalescing must prevent wake storms (got {})",
        wakes.load(Ordering::Relaxed)
    );

    client.shutdown().expect("shutdown");
    server.join();
}

#[test]
fn gui_reattaches_to_live_daemon_and_quit_dialog_detach_vs_stop_all() {
    let sock = isolated_socket("gui");
    let server = DaemonServer::start(&sock).expect("start daemon");

    let script = concat!(
        "echo persisted-scrollback; ",
        "echo \"pid:$$.\"; ",
        "read line; echo \"round2:$line\"; ",
        "read hold"
    );

    // GUI 1 connects to the isolated daemon, starts a session, and detaches via Quit Choice Dialog.
    let pid_str = {
        let sock1 = sock.clone();
        let script1 = script.to_owned();
        let mut h1 = Harness::open(1100., 680., move |wake| {
            rusterm::live_app_with_daemon(
                move || wake.wake(),
                move || {
                    Ok(Launch {
                        options: support_sh(&script1),
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                None,
                Arc::new(rusterm::notify::NoopNotifier),
                sock1.clone(),
            )
        });

        wait_harness_sees(&mut h1, 0, "persisted-scrollback");
        wait_harness_sees(&mut h1, 0, "pid:");

        // Header shows subtle `rustermd • live` indicator.
        assert!(
            h1.runtime().dom().by_id("rustermd-badge").is_some(),
            "daemon-backed GUI must display rustermd • live badge"
        );
        assert!(
            dom_texts(&h1).contains("rustermd"),
            "rustermd badge text missing"
        );

        let grid0 = h1
            .runtime()
            .dom()
            .by_id("terminal-grid-0")
            .and_then(|id| h1.runtime().dom().get(id).ok()?.cell_grid_value())
            .expect("grid 0")
            .clone();
        let pid = pid_on(&grid0);
        assert!(alive(&pid));

        // ⌘Q / close_requested opens Material 3 Quit Choice Dialog instead of exiting immediately.
        assert!(
            !h1.runtime_mut().request_close().expect("request_close 1"),
            "close_requested must veto when live sessions exist"
        );
        h1.draw();
        let dialog_text = dom_texts(&h1);
        assert!(h1.runtime().dom().by_id("quit-dialog").is_some());
        assert!(dialog_text.contains("離開 Rusterm？"), "{dialog_text}");
        assert!(dialog_text.contains("取消"), "{dialog_text}");
        assert!(dialog_text.contains("全部停止並離開"), "{dialog_text}");
        assert!(
            dialog_text.contains("僅關閉視窗（保留 Sessions）"),
            "{dialog_text}"
        );

        // Clicking `取消` dismisses dialog without closing window.
        h1.runtime_mut().activate("quit-cancel").expect("cancel");
        h1.draw();
        assert!(h1.runtime().dom().by_id("quit-dialog").is_none());
        assert!(!h1.runtime_mut().take_close());

        // Trigger close again and choose `僅關閉視窗（保留 Sessions）` (detach).
        assert!(!h1.runtime_mut().request_close().expect("request_close 2"));
        h1.draw();
        h1.runtime_mut()
            .activate("quit-detach")
            .expect("detach button");
        h1.draw();
        assert!(
            h1.runtime_mut().take_close(),
            "detach choice must request window close"
        );

        pid
        // Drop GUI 1 here!
    };

    std::thread::sleep(Duration::from_millis(120));
    assert!(
        alive(&pid_str),
        "GUI detach must keep session PID {pid_str} running in rustermd"
    );

    // GUI 2 starts fresh against the same daemon socket and seamlessly re-attaches!
    let sock2 = sock.clone();
    let mut h2 = Harness::open(1100., 680., move |wake| {
        rusterm::live_app_with_daemon(
            move || wake.wake(),
            move || {
                Ok(Launch {
                    options: support_sh("echo unexpected-new-tab; read x"),
                    fallback: false,
                })
            },
            Clipboard::memory(),
            None,
            Arc::new(rusterm::notify::NoopNotifier),
            sock2.clone(),
        )
    });

    wait_harness_sees(&mut h2, 0, "persisted-scrollback");
    // Send input from GUI 2 into the re-attached session.
    h2.runtime_mut()
        .dispatch(Event::Text("hello-gui2".into()))
        .expect("type text");
    h2.runtime_mut()
        .key(&surface_app::KeyPress::new(
            surface_app::Key::Enter,
            surface_app::Modifiers::default(),
        ))
        .expect("enter");
    wait_harness_sees(&mut h2, 0, "round2:hello-gui2");

    // Now choose `全部停止並離開` in GUI 2 -> cleanly stops rustermd and kills all sessions!
    assert!(!h2.runtime_mut().request_close().expect("request_close 3"));
    h2.draw();
    h2.runtime_mut()
        .activate("quit-stop-all")
        .expect("stop-all button");
    h2.draw();
    wait_for_close(&mut h2);
    drop(h2);

    server.join();
    wait_until_gone(&pid_str);
    assert!(
        !Path::new(&sock).exists(),
        "stop-all must remove daemon socket"
    );
}

#[test]
fn daemon_cli_serve_status_stop_lifecycle() {
    let sock = isolated_socket("cli");
    let bin = env!("CARGO_BIN_EXE_rusterm");

    // Start `rusterm daemon serve --socket <sock>` in a child process.
    let mut child = rusterm_bin::command(bin)
        .args(["daemon", "serve", "--socket"])
        .arg(&sock)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn rusterm daemon serve");

    let deadline = Instant::now() + PATIENCE;
    let status_out = loop {
        let out = rusterm_bin::command(bin)
            .args(["daemon", "status", "--socket"])
            .arg(&sock)
            .output()
            .expect("run rusterm daemon status");
        if out.status.success() {
            break out;
        }
        assert!(
            Instant::now() < deadline,
            "rusterm daemon status never succeeded; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    let stdout = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        stdout.contains("rustermd running")
            && stdout.contains(&format!("protocol={DAEMON_PROTOCOL_VERSION}")),
        "unexpected daemon status output: {stdout}"
    );

    // Stop via `rusterm daemon stop --socket <sock>`.
    let stop_out = rusterm_bin::command(bin)
        .args(["daemon", "stop", "--socket"])
        .arg(&sock)
        .output()
        .expect("run rusterm daemon stop");
    assert!(
        stop_out.status.success(),
        "rusterm daemon stop failed: {}",
        String::from_utf8_lossy(&stop_out.stderr)
    );

    let exit = child.wait().expect("wait for rustermd child");
    assert!(exit.success(), "rustermd child exited abnormally: {exit}");
    assert!(!sock.exists(), "socket must be unlinked after stop");

    // Status now reports not running (non-zero).
    let after = rusterm_bin::command(bin)
        .args(["daemon", "status", "--socket"])
        .arg(&sock)
        .output()
        .expect("status after stop");
    assert!(!after.status.success());
}

#[test]
fn old_daemon_remains_untouched_and_gui_explains_the_upgrade() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    let socket = isolated_socket("old");
    let listener = UnixListener::bind(&socket).unwrap();
    let old = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["op"], "hello");
        assert_eq!(request["client_protocol"], 2);
        writeln!(stream,"{}",serde_json::json!({"kind":"hello","protocol_version":1,"daemon_pid":10,"uptime_secs":12,"session_count":1})).unwrap();
        line.clear();
        assert_eq!(BufReader::new(&stream).read_line(&mut line).unwrap(), 0);
    });
    let sock = socket.clone();
    let mut h = Harness::open(900., 620., move |wake| {
        rusterm::live_app_auto_daemon(
            move || wake.wake(),
            || panic!("should not spawn another shell"),
            Clipboard::memory(),
            None,
            Arc::new(rusterm::notify::NoopNotifier),
            sock,
        )
    });
    h.draw();
    assert!(h.runtime().dom().by_id("window").is_some());
    assert!(dom_texts(&h).contains("still running"));
    old.join().unwrap();
    assert!(socket.exists());
    std::fs::remove_file(socket).unwrap();
}

#[test]
fn upgraded_cli_can_inspect_and_stop_the_previous_daemon() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    let socket = isolated_socket("v1");
    let listener = UnixListener::bind(&socket).unwrap();
    let path = socket.clone();
    let old = std::thread::spawn(move || {
        // Protocol 1 sessions have no profile binding.
        for (op, reply) in [
            (
                "status",
                serde_json::json!({"kind":"status","protocol_version":1,"daemon_pid":10,"uptime_secs":12,"layout":null,
                    "sessions":[{"id":0,"workspace":"home","folder":"/","branch":null,"fallback":null,"pid":11,"exit":null,"status":null,"user_input_seq":0}]}),
            ),
            ("shutdown", serde_json::json!({"kind":"ok"})),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["op"], op);
            if op == "shutdown" {
                std::fs::remove_file(&path).unwrap();
            }
            writeln!(stream, "{reply}").unwrap();
        }
    });
    let run = |op: &str| {
        let out = rusterm_bin::command(env!("CARGO_BIN_EXE_rusterm"))
            .args(["daemon", op, "--socket"])
            .arg(&socket)
            .output()
            .unwrap();
        let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        assert!(out.status.success(), "{text}");
        text
    };
    let status = run("status");
    assert!(
        status.contains("pid=10") && status.contains("protocol=1") && status.contains("sessions=1"),
        "{status}"
    );
    run("stop");
    old.join().unwrap();
}

/// A saved file with a value at every level that the file keeps: the app,
/// two workspaces and their tabs. `alpha-proj` is first and selected, and its
/// second tab is pinned, so that the shown tab is a live pinned one.
/// `ops` is pinned, so the window starts with it at the left.
fn every_setting_file(root: &Path) -> serde_json::Value {
    let alpha = root.join("alpha");
    let beta = root.join("beta");
    let ops = root.join("ops");
    for dir in [&alpha, &beta, &ops] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let text = |path: &Path| path.to_str().unwrap().to_owned();
    serde_json::json!({
        "version": 1,
        "selected": 0,
        "font_size": 15.0,
        "workspace_sort": "name",
        "inspector_open": true,
        "features": { "auto_nudge": true },
        "workspaces": [
            {
                "name": "alpha-proj",
                "folder": text(&alpha),
                "selected": 1,
                "tab_sort": "name",
                "features": { "auto_nudge": "off" },
                "tabs": [
                    { "tab_id": "00000000-0000-4000-8000-00000000000a", "folder": text(&beta) },
                    {
                        "tab_id": "00000000-0000-4000-8000-00000000000b",
                        "folder": text(&alpha),
                        "pinned": true,
                        "session_name": "Build room",
                        "features": { "auto_nudge": "on" }
                    }
                ]
            },
            {
                "name": "ops",
                "folder": text(&ops),
                "selected": 0,
                "pinned": true,
                "tabs": [{ "tab_id": "00000000-0000-4000-8000-00000000000c", "folder": text(&ops) }]
            }
        ]
    })
}

fn dom_has(harness: &Harness, id: &str) -> bool {
    harness.runtime().dom().by_id(id).is_some()
}

fn dom_name(harness: &Harness, id: &str) -> String {
    let dom = harness.runtime().dom();
    let node = dom.by_id(id).unwrap_or_else(|| panic!("no node {id}"));
    dom.get(node).unwrap().name().to_owned()
}

fn pid_of(harness: &Harness, session_id: u64) -> String {
    let dom = harness.runtime().dom();
    let grid = dom
        .by_id(&format!("terminal-grid-{session_id}"))
        .and_then(|id| dom.get(id).ok()?.cell_grid_value())
        .expect("grid of the session")
        .clone();
    pid_on(&grid)
}

fn read_json(file: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(file).expect("the saved file")).expect("valid json")
}

#[test]
fn gui_reattach_keeps_pins_names_sort_orders_and_auto_ask_and_the_file_keeps_them() {
    let scratch = support::Scratch::new("reattach-settings");
    let root = std::fs::canonicalize(&scratch.0).unwrap();
    let file = root.join("workspaces.json");
    let saved = every_setting_file(&root);
    std::fs::write(&file, serde_json::to_vec(&saved).unwrap()).unwrap();
    let sock = isolated_socket("settings");
    let control = root.join("control.sock");
    let server = DaemonServer::start(&sock).expect("start daemon");
    let script = "echo settings-scrollback; echo \"pid:$$.\"; read hold";

    // GUI 1 restores the file, shows the pinned live tab, and detaches.
    let pid = {
        let (sock1, file1, control1, script1) = (
            sock.clone(),
            file.clone(),
            control.clone(),
            script.to_owned(),
        );
        let mut h1 = Harness::open(1100., 680., move |wake| {
            rusterm::live_app_with_daemon_and_control(
                move || wake.wake(),
                move || {
                    Ok(Launch {
                        options: support_sh(&script1),
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                Some(file1.clone()),
                Arc::new(rusterm::notify::NoopNotifier),
                sock1.clone(),
                Some(control1.clone()),
            )
        });
        wait_harness_sees(&mut h1, 0, "settings-scrollback");
        let pid = pid_of(&h1, 0);
        assert!(!h1.runtime_mut().request_close().expect("close 1"));
        h1.draw();
        h1.runtime_mut()
            .activate("quit-detach")
            .expect("detach button");
        h1.draw();
        assert!(h1.runtime_mut().take_close());
        pid
    };
    std::thread::sleep(Duration::from_millis(120));
    assert!(alive(&pid), "detach must keep the session {pid} running");

    // GUI 2 re-attaches to the same daemon and the same file.
    let (sock2, file2, control2) = (sock.clone(), file.clone(), control.clone());
    let mut h2 = Harness::open(1100., 680., move |wake| {
        rusterm::live_app_with_daemon_and_control(
            move || wake.wake(),
            move || {
                Ok(Launch {
                    options: support_sh("echo unexpected-new-tab; read x"),
                    fallback: false,
                })
            },
            Clipboard::memory(),
            Some(file2.clone()),
            Arc::new(rusterm::notify::NoopNotifier),
            sock2.clone(),
            Some(control2.clone()),
        )
    });
    wait_harness_sees(&mut h2, 0, "settings-scrollback");
    assert_eq!(
        pid_of(&h2, 0),
        pid,
        "the re-attached session is the same process"
    );

    // The window: the pinned tab is at the left and pinned, the other is not.
    assert_eq!(dom_name(&h2, "workspace-0"), "ops");
    assert!(dom_has(&h2, "workspace-0-pin"));
    assert_eq!(dom_name(&h2, "workspace-1"), "alpha-proj");
    assert!(dom_has(&h2, "session-0-pin"), "the pinned tab stays pinned");
    assert!(!dom_has(&h2, "session-1-pin"));
    assert!(dom_has(&h2, "pinned-tabs"));
    assert!(dom_has(&h2, "tab-count-sort"), "the tab sort is kept");
    h2.resize(1600., 800.);
    assert!(dom_has(&h2, "inspector-pane"), "the Inspector stays open");

    // Stop everything through the dialog; the file is written on the way out.
    assert!(!h2.runtime_mut().request_close().expect("close 2"));
    h2.draw();
    h2.runtime_mut()
        .activate("quit-stop-all")
        .expect("stop-all button");
    h2.draw();
    wait_for_close(&mut h2);
    drop(h2);
    server.join();

    // The file still holds every value it had before the re-attach.
    let after = read_json(&file);
    assert_eq!(after["font_size"], 15.0);
    assert_eq!(after["workspace_sort"], "name");
    assert_eq!(after["inspector_open"], true);
    assert_eq!(after["features"]["auto_nudge"], true);
    let ws = &after["workspaces"];
    assert_eq!(ws[0]["name"], "ops");
    assert_eq!(ws[0]["pinned"], true);
    assert_eq!(ws[1]["name"], "alpha-proj");
    assert_eq!(ws[1]["tab_sort"], "name");
    assert_eq!(ws[1]["features"]["auto_nudge"], "off");
    let tabs = ws[1]["tabs"].as_array().unwrap();
    let build = tabs
        .iter()
        .find(|t| t["tab_id"] == "00000000-0000-4000-8000-00000000000b")
        .unwrap();
    assert_eq!(build["pinned"], true);
    assert_eq!(build["session_name"], "Build room");
    assert_eq!(build["features"]["auto_nudge"], "on");
    let zeta = tabs
        .iter()
        .find(|t| t["tab_id"] == "00000000-0000-4000-8000-00000000000a")
        .unwrap();
    assert!(zeta.get("pinned").is_none());
    assert!(zeta.get("session_name").is_none());
    assert_eq!(
        ws[0]["tabs"][0]["tab_id"],
        "00000000-0000-4000-8000-00000000000c"
    );
    wait_until_gone(&pid);
}

#[test]
fn reattach_to_a_daemon_without_tab_ids_matches_by_position_and_keeps_a_new_session_plain() {
    let scratch = support::Scratch::new("reattach-noids");
    let root = std::fs::canonicalize(&scratch.0).unwrap();
    let file = root.join("workspaces.json");
    let alpha = root.join("alpha");
    let beta = root.join("beta");
    std::fs::create_dir_all(&alpha).unwrap();
    std::fs::create_dir_all(&beta).unwrap();
    let text = |path: &Path| path.to_str().unwrap().to_owned();
    // The second tab is saved with a pin, and the file names it "00000000-0000-4000-8000-0000000000aa".
    let saved = serde_json::json!({
        "version": 1,
        "selected": 0,
        "workspaces": [{
            "name": "alpha-proj",
            "folder": text(&alpha),
            "selected": 0,
            "tabs": [
                { "tab_id": "00000000-0000-4000-8000-0000000000aa", "folder": text(&alpha), "pinned": true, "session_name": "Kept name" },
                { "tab_id": "00000000-0000-4000-8000-0000000000bb", "folder": text(&beta) }
            ]
        }]
    });
    std::fs::write(&file, serde_json::to_vec(&saved).unwrap()).unwrap();

    let sock = isolated_socket("noids");
    let control = root.join("control.sock");
    let server = DaemonServer::start(&sock).expect("start daemon");
    let client = DaemonClient::connect(&sock).expect("connect daemon");
    let script = "echo noids-scrollback; read hold";
    // The first is in the layout, as an older daemon keeps it: no tab id.
    let live = client
        .spawn_session(sh_spawn_req("alpha-proj", script))
        .expect("spawn a layout session");
    // The second one is not in the layout, as a session opened by the CLI.
    client
        .spawn_session(sh_spawn_req("alpha-proj", script))
        .expect("spawn a plain session");
    client
        .save_layout(DaemonLayout {
            snapshot: None,
            selected: 0,
            workspaces: vec![DaemonWorkspaceLayout {
                name: "alpha-proj".to_owned(),
                folder: Some(alpha.clone()),
                selected: 0,
                tabs: vec![
                    DaemonTabLayout {
                        tab_id: None,
                        folder: Some(alpha.clone()),
                        live: Some(live.id),
                    },
                    DaemonTabLayout {
                        tab_id: None,
                        folder: Some(beta.clone()),
                        live: None,
                    },
                ],
            }],
        })
        .expect("save the layout");

    let (sock2, file2, control2) = (sock.clone(), file.clone(), control.clone());
    let mut h = Harness::open(1100., 680., move |wake| {
        rusterm::live_app_with_daemon_and_control(
            move || wake.wake(),
            move || {
                Ok(Launch {
                    options: support_sh("echo unexpected-new-tab; read x"),
                    fallback: false,
                })
            },
            Clipboard::memory(),
            Some(file2.clone()),
            Arc::new(rusterm::notify::NoopNotifier),
            sock2.clone(),
            Some(control2.clone()),
        )
    });
    wait_harness_sees(&mut h, live.id, "noids-scrollback");

    // The layout tab with the folder of "00000000-0000-4000-8000-0000000000aa" gets its pin and its name.
    assert!(dom_has(&h, "session-0-pin"), "tab-a keeps its pin");
    assert_eq!(dom_name(&h, "session-0"), "Kept name");
    // The plain session is not pinned and is not given the pin of another tab.
    assert!(!dom_has(&h, "session-1-pin"));
    assert!(!dom_has(&h, "session-2-pin"));
    assert!(dom_has(&h, "session-2"), "the plain session still appears");
    assert!(!dom_has(&h, "session-3"));

    assert!(!h.runtime_mut().request_close().expect("close"));
    h.draw();
    h.runtime_mut()
        .activate("quit-stop-all")
        .expect("stop-all button");
    h.draw();
    wait_for_close(&mut h);
    drop(h);
    server.join();
}

/// The names of the first `count` nodes `prefix0`, `prefix1`, ...
fn names_of(harness: &Harness, prefix: &str, count: usize) -> Vec<String> {
    (0..count)
        .map(|i| dom_name(harness, &format!("{prefix}{i}")))
        .collect()
}

#[test]
fn gui_reattach_keeps_recent_order_as_saved_and_a_later_use_moves_to_the_front() {
    let scratch = support::Scratch::new("reattach-recent");
    let root = std::fs::canonicalize(&scratch.0).unwrap();
    let file = root.join("workspaces.json");
    // Names in the saved order that are not alphabetical.
    let folder = |name: &str| {
        let path = root.join(name);
        std::fs::create_dir_all(&path).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let saved = serde_json::json!({
        "version": 1,
        "selected": 0,
        "workspace_sort": "recent",
        "workspaces": [
            {
                "name": "zulu",
                "folder": folder("zulu"),
                "selected": 0,
                "tab_sort": "recent",
                "tabs": [
                    { "tab_id": "00000000-0000-4000-8000-0000000000e1", "folder": folder("zed") },
                    { "tab_id": "00000000-0000-4000-8000-0000000000e2", "folder": folder("bravo") },
                    { "tab_id": "00000000-0000-4000-8000-0000000000e3", "folder": folder("charlie") }
                ]
            },
            {
                "name": "alpha",
                "folder": folder("alpha"),
                "selected": 0,
                "tabs": [{ "tab_id": "00000000-0000-4000-8000-0000000000e4", "folder": folder("alpha") }]
            },
            {
                "name": "mike",
                "folder": folder("mike"),
                "selected": 0,
                "tabs": [{ "tab_id": "00000000-0000-4000-8000-0000000000e5", "folder": folder("mike") }]
            }
        ]
    });
    std::fs::write(&file, serde_json::to_vec(&saved).unwrap()).unwrap();
    let sock = isolated_socket("recent");
    let control = root.join("control.sock");
    let server = DaemonServer::start(&sock).expect("start daemon");
    let script = "echo recent-scrollback; echo \"pid:$$.\"; read hold";

    let pid = {
        let (sock1, file1, control1, script1) = (
            sock.clone(),
            file.clone(),
            control.clone(),
            script.to_owned(),
        );
        let mut h1 = Harness::open(1100., 680., move |wake| {
            rusterm::live_app_with_daemon_and_control(
                move || wake.wake(),
                move || {
                    Ok(Launch {
                        options: support_sh(&script1),
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                Some(file1.clone()),
                Arc::new(rusterm::notify::NoopNotifier),
                sock1.clone(),
                Some(control1.clone()),
            )
        });
        wait_harness_sees(&mut h1, 0, "recent-scrollback");
        let pid = pid_of(&h1, 0);
        assert!(!h1.runtime_mut().request_close().expect("close 1"));
        h1.draw();
        h1.runtime_mut()
            .activate("quit-detach")
            .expect("detach button");
        h1.draw();
        assert!(h1.runtime_mut().take_close());
        pid
    };
    std::thread::sleep(Duration::from_millis(120));
    assert!(alive(&pid));

    let (sock2, file2, control2) = (sock.clone(), file.clone(), control.clone());
    let mut h2 = Harness::open(1100., 680., move |wake| {
        rusterm::live_app_with_daemon_and_control(
            move || wake.wake(),
            move || {
                Ok(Launch {
                    options: support_sh("echo unexpected-new-tab; read x"),
                    fallback: false,
                })
            },
            Clipboard::memory(),
            Some(file2.clone()),
            Arc::new(rusterm::notify::NoopNotifier),
            sock2.clone(),
            Some(control2.clone()),
        )
    });
    wait_harness_sees(&mut h2, 0, "recent-scrollback");

    // The window keeps the saved order; a sort by name would not.
    assert_eq!(names_of(&h2, "workspace-", 3), ["zulu", "alpha", "mike"]);
    assert_eq!(names_of(&h2, "session-", 3), ["zed", "bravo", "charlie"]);
    // The file is not rewritten in another order.
    std::thread::sleep(Duration::from_millis(1500));
    let after = read_json(&file);
    assert_eq!(after["workspaces"][0]["name"], "zulu");
    assert_eq!(after["workspaces"][1]["name"], "alpha");
    assert_eq!(after["workspaces"][2]["name"], "mike");
    assert_eq!(
        after["workspaces"][0]["tabs"][0]["folder"],
        saved["workspaces"][0]["tabs"][0]["folder"]
    );

    // A use after the re-attach moves the tab to the front of its workspace...
    h2.runtime_mut()
        .activate("session-2")
        .expect("press charlie");
    h2.draw();
    h2.draw();
    assert_eq!(names_of(&h2, "session-", 3), ["charlie", "zed", "bravo"]);
    // ...and a use of a workspace moves that workspace to the front.
    h2.runtime_mut()
        .activate("workspace-2")
        .expect("press mike");
    h2.draw();
    h2.draw();
    assert_eq!(names_of(&h2, "workspace-", 3), ["mike", "zulu", "alpha"]);

    assert!(!h2.runtime_mut().request_close().expect("close 2"));
    h2.draw();
    h2.runtime_mut()
        .activate("quit-stop-all")
        .expect("stop-all button");
    h2.draw();
    wait_for_close(&mut h2);
    drop(h2);
    server.join();
}
