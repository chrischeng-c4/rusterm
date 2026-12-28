//! Phase 1 tests for `SessionTransport`, `InProcessTransport`, `Snapshot` /
//! `ProgramStatus` serialization, `Terminal::tail_lines`,
//! `Terminal::bracketed_paste_enabled`, `send_control_input`, and `RUSTERM_*`
//! environment injection.

mod support;

use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusterm::terminal::{
    BlockKind, Cell as TermCell, CellFlags, Color, Cursor, CursorShape, ExitStatus, KeyboardFlags,
    Position, ProgramStatus, Size, Snapshot, SpawnOptions, State, Terminal,
};
use rusterm::transport::{
    default_control_socket_path, resolve_control_socket_path, InProcessTransport, SessionTransport,
};
use rusterm::Launch;
use support::home::Alone;
use support::{sh as support_sh, Window};

const PATIENCE: Duration = Duration::from_secs(20);

struct Run {
    transport: Arc<InProcessTransport>,
    wakes: Receiver<()>,
}

fn sh_options(script: &str) -> SpawnOptions {
    let mut options = SpawnOptions::new("/bin/sh", "/")
        .args(["-c", script])
        .env("PATH", "/usr/bin:/bin");
    options.alone();
    options
}

fn start_transport(options: SpawnOptions) -> Run {
    let (tx, wakes) = mpsc::channel();
    let terminal = Terminal::spawn(options, move || {
        let _ = tx.send(());
    })
    .expect("spawn terminal");
    Run {
        transport: Arc::new(InProcessTransport::new(terminal)),
        wakes,
    }
}

impl Run {
    fn as_dyn(&self) -> Arc<dyn SessionTransport> {
        self.transport.clone()
    }

    fn wait(&self, what: &str, done: impl Fn(&Snapshot) -> bool) -> Arc<Snapshot> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let snapshot = self.transport.snapshot();
            if done(&snapshot) {
                return snapshot;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                self.wakes.recv_timeout(left).is_ok(),
                "timeout waiting for {what}; exit={:?}, screen:\n{}",
                snapshot.exit,
                snapshot.text()
            );
        }
    }

    fn see(&self, text: &str) -> Arc<Snapshot> {
        self.wait(text, |s| s.text().contains(text))
    }

    fn end(&self) -> Arc<Snapshot> {
        self.wait("exit", |s| s.exit.is_some())
    }
}

#[test]
fn snapshot_and_program_status_roundtrip_json() {
    let cells: Arc<[TermCell]> = vec![
        TermCell {
            character: 'A',
            extra: None,
            foreground: Color::Indexed(1),
            background: Color::Rgb(10, 20, 30),
            flags: CellFlags::BOLD | CellFlags::UNDERLINE,
        },
        TermCell {
            character: '中',
            extra: None,
            foreground: Color::Default,
            background: Color::Indexed(236),
            flags: CellFlags::WIDE | CellFlags::ITALIC,
        },
        TermCell {
            character: '\0',
            extra: None,
            foreground: Color::Default,
            background: Color::Default,
            flags: CellFlags::NONE,
        },
        TermCell {
            character: ' ',
            extra: None,
            foreground: Color::Rgb(255, 128, 0),
            background: Color::Default,
            flags: CellFlags::DIM | CellFlags::INVERSE | CellFlags::STRIKETHROUGH,
        },
    ]
    .into();

    let snapshot = Snapshot {
        size: Size {
            columns: 2,
            rows: 2,
        },
        cells,
        cursor: Some(Cursor {
            column: 1,
            row: 0,
            shape: CursorShape::Bar,
            blinking: true,
        }),
        cursor_cell: Some((1, 0)),
        title: Some(Arc::from("rusterm-test")),
        bells: 3,
        alternate_screen: true,
        alternate_scroll: false,
        bracketed_paste: true,
        application_cursor: true,
        mouse_mode: rusterm::terminal::MouseMode::None,
        sgr_mouse: false,
        links: Vec::new(),
        above: Default::default(),
        above_cut: false,
        below: Default::default(),
        keyboard_flags: KeyboardFlags::DISAMBIGUATE | KeyboardFlags::REPORT_EVENTS,
        history: 42,
        scroll_offset: 5,
        exit: Some(ExitStatus::Signal(15)),
    };

    let json = serde_json::to_string(&snapshot).expect("serialize snapshot");
    let decoded: Snapshot = serde_json::from_str(&json).expect("deserialize snapshot");
    assert_eq!(decoded, snapshot);

    for (state, kind) in [
        (State::Idle, None),
        (State::Working, None),
        (State::Done, Some(BlockKind::Permission)),
        (State::Error, Some(BlockKind::Auth)),
        (State::Blocked, Some(BlockKind::Question)),
    ] {
        let status = ProgramStatus {
            state,
            app: Some("claude-code".to_owned()),
            kind,
            title: Some("Need confirmation".to_owned()),
            message: Some("Proceed with migration?".to_owned()),
            progress: Some(75),
            subtasks: 2,
            job: None,
        };
        let encoded = serde_json::to_string(&status).expect("serialize status");
        let parsed: ProgramStatus = serde_json::from_str(&encoded).expect("deserialize status");
        assert_eq!(parsed, status);
    }
}

#[test]
fn terminal_tail_lines_reads_scrollback_and_visible_rows_trimmed() {
    let mut options = sh_options(concat!(
        "i=1; while [ $i -le 30 ]; do printf 'line-%d   \\n' $i; i=$((i+1)); done; ",
        "printf '\\n中文尾行   \\n'"
    ));
    options.rows = 8;
    options.scrollback = 50;
    let run = start_transport(options);
    let end = run.end();
    assert!(end.history > 0, "expected scrollback lines");

    // Scrolling up must not affect tail_lines (which reads logical bottom).
    run.transport.scroll(100);
    assert!(run.transport.snapshot().scroll_offset > 0);

    let transport = run.as_dyn();
    assert!(transport.tail_lines(0).is_empty());

    let last_four = transport.tail_lines(4);
    assert_eq!(last_four, vec!["line-29", "line-30", "", "中文尾行"]);

    let last_fifteen = transport.tail_lines(15);
    assert_eq!(last_fifteen.len(), 15);
    assert_eq!(last_fifteen[0], "line-18");
    assert_eq!(last_fifteen[12], "line-30");
    assert_eq!(last_fifteen[13], "");
    assert_eq!(last_fifteen[14], "中文尾行");

    let all = transport.tail_lines(500);
    assert_eq!(all.first().map(String::as_str), Some("line-1"));
    assert_eq!(all.last().map(String::as_str), Some("中文尾行"));
}

#[test]
fn terminal_bracketed_paste_enabled_reflects_live_mode() {
    let (tx, wakes) = mpsc::channel();
    let terminal = Terminal::spawn(
        sh_options(concat!(
            "printf '\\033[?2004h'; echo paste-on; read x; ",
            "printf '\\033[?2004l'; echo paste-off; read y"
        )),
        move || {
            let _ = tx.send(());
        },
    )
    .expect("spawn");

    let deadline = Instant::now() + PATIENCE;
    while !terminal.bracketed_paste_enabled() {
        assert!(Instant::now() < deadline, "bracketed paste never turned on");
        let _ = wakes.recv_timeout(Duration::from_millis(50));
    }
    assert!(terminal.bracketed_paste_enabled());

    terminal.write(b"\r").expect("write");
    let deadline = Instant::now() + PATIENCE;
    while terminal.bracketed_paste_enabled() {
        assert!(
            Instant::now() < deadline,
            "bracketed paste never turned off"
        );
        let _ = wakes.recv_timeout(Duration::from_millis(50));
    }
    assert!(!terminal.bracketed_paste_enabled());
}

#[test]
fn user_input_seq_increments_only_on_write_user_never_on_send_control_input() {
    let run = start_transport(sh_options("stty -echo; echo ready; exec cat >/dev/null"));
    run.see("ready");

    let transport = run.as_dyn();
    assert_eq!(transport.user_input_seq(), 0);

    transport
        .send_control_input("automated-no-submit", false)
        .expect("control input");
    assert_eq!(transport.user_input_seq(), 0);

    transport
        .send_control_input("automated-with-submit", true)
        .expect("control input submit");
    assert_eq!(transport.user_input_seq(), 0);

    transport.write_user(b"h").expect("user write 1");
    assert_eq!(transport.user_input_seq(), 1);

    transport.write_user(b"i\r").expect("user write 2");
    assert_eq!(transport.user_input_seq(), 2);

    // Wait past the 35ms delayed submit from earlier and ensure seq stayed 2.
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(transport.user_input_seq(), 2);
}

#[test]
fn send_control_input_uses_live_bracketed_paste_keeps_status_unacked_and_submits_after_delay() {
    // Program emits OSC 7501 Done status, enables bracketed paste (DECSET 2004),
    // enters raw mode, and logs every byte received via `cat -v` so we can observe
    // bracketed paste markers AND the trailing CR (`^M`) outside them.
    let run = start_transport(sh_options(concat!(
        "printf '\\033]7501;state=done:app=claude-code\\007'; ",
        "printf '\\033[?2004h'; ",
        "stty raw -echo; echo ready; exec cat -v"
    )));
    run.see("ready");

    let transport = run.as_dyn();
    let deadline = Instant::now() + PATIENCE;
    while transport.program_status().1.map(|s| s.state) != Some(State::Done) {
        assert!(Instant::now() < deadline, "Done status never arrived");
        std::thread::sleep(Duration::from_millis(10));
    }

    let sent_at = Instant::now();
    transport
        .send_control_input("alpha\nbeta", true)
        .expect("send_control_input");

    // Must NOT acknowledge OSC 7501 status or bump user_input_seq.
    assert_eq!(
        transport.program_status().1.map(|s| s.state),
        Some(State::Done),
        "send_control_input must not acknowledge OSC 7501 status"
    );
    assert_eq!(transport.user_input_seq(), 0);

    // Wait for both the bracketed paste payload AND the delayed CR (`^M`) after ^[[201~.
    let snap = run.see("^[[201~^M");
    let elapsed = sent_at.elapsed();
    let text = snap.text();
    assert!(
        text.contains("^[[200~alpha^Mbeta^[[201~^M"),
        "expected bracketed paste followed by CR, got:\n{text}"
    );
    assert!(
        elapsed >= Duration::from_millis(25),
        "expected delayed submit (~35ms), elapsed was {elapsed:?}"
    );

    // Status is still Done until explicitly acknowledged.
    assert_eq!(
        transport.program_status().1.map(|s| s.state),
        Some(State::Done)
    );
    transport.acknowledge_status();
    assert_eq!(
        transport.program_status().1.map(|s| s.state),
        Some(State::Idle)
    );
}

#[test]
fn send_control_input_plain_mode_submits_only_when_requested() {
    let run = start_transport(sh_options(
        "echo ready; read line; echo \"got:$line\"; read x",
    ));
    run.see("ready");

    let transport = run.as_dyn();
    transport
        .send_control_input("hello", false)
        .expect("send without submit");
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        !transport.snapshot().text().contains("got:hello"),
        "submit=false must not send CR"
    );

    transport
        .send_control_input(" world", true)
        .expect("send with submit");
    run.see("got:hello world");
}

#[test]
fn in_process_transport_trait_methods_work_through_dyn_trait() {
    let run = start_transport(sh_options("echo line-0; echo line-1; stty size; read x"));
    run.see("line-1");

    let transport = run.as_dyn();
    let pid = transport.pid().expect("pid");
    transport.resize(92, 22, 8, 16).expect("resize");
    assert_eq!(
        transport.snapshot().size,
        Size {
            columns: 92,
            rows: 22
        }
    );
    let copied = transport.text_between(
        Position { line: 0, column: 0 },
        Position { line: 1, column: 5 },
    );
    assert_eq!(copied, "line-0\nline-1");

    // Natural exit populates `program_status().0`.
    transport.write_user(b"\r").expect("exit shell");
    let ended = run.end();
    assert_eq!(ended.exit, Some(ExitStatus::Code(0)));
    assert_eq!(transport.program_status().0, Some(ExitStatus::Code(0)));
    assert_eq!(pid, run.transport.terminal().pid());

    // `terminate` + `wait` kills and reaps a running session.
    let sleeper = start_transport(sh_options("echo sleeping; exec sleep 100"));
    sleeper.see("sleeping");
    let sleeper_dyn = sleeper.as_dyn();
    let sleeper_pid = sleeper_dyn.pid().expect("sleeper pid") as libc::pid_t;
    // SAFETY: signal 0 only checks process existence.
    assert_eq!(unsafe { libc::kill(sleeper_pid, 0) }, 0);
    sleeper_dyn.terminate();
    sleeper_dyn.wait();
    // SAFETY: signal 0 only checks process existence.
    assert_ne!(unsafe { libc::kill(sleeper_pid, 0) }, 0);
}

#[test]
fn control_socket_path_respects_env_override_and_defaults_to_uid_path() {
    let custom = resolve_control_socket_path(Some(OsStr::new("/tmp/custom-rusterm-ctl.sock")));
    assert_eq!(custom, PathBuf::from("/tmp/custom-rusterm-ctl.sock"));

    let empty = resolve_control_socket_path(Some(OsStr::new("")));
    let default = resolve_control_socket_path(None);
    assert_eq!(empty, default);

    // SAFETY: plain POSIX syscall.
    let uid = unsafe { libc::geteuid() };
    assert_eq!(
        default,
        PathBuf::from(format!("/tmp/rusterm-ctl-{uid}.sock"))
    );
}

#[test]
fn sessions_unconditionally_injects_rusterm_env_vars_even_on_fallback() {
    let expected_sock = default_control_socket_path();
    let script = concat!(
        "printf 'ENV|SOCK=%s|WS=%s|ID=%s|END\\n' ",
        "\"$RUSTERM_SOCKET\" \"$RUSTERM_WORKSPACE\" \"$RUSTERM_SESSION_ID\"; read x"
    );
    let mut window = Window::launching(move || {
        Ok(Launch {
            options: support_sh(script),
            // Explicitly test `$SHELL` fallback path too!
            fallback: true,
        })
    });

    let expected_first = format!(
        "ENV|SOCK={}|WS=home|ID=0|END",
        expected_sock.to_string_lossy()
    );
    window.see(&expected_first);

    // Second tab in same workspace gets ID=1 and same RUSTERM_WORKSPACE & RUSTERM_SOCKET.
    window.chord("t");
    let expected_second = format!(
        "ENV|SOCK={}|WS=home|ID=1|END",
        expected_sock.to_string_lossy()
    );
    window.wait("second tab env", |w| {
        w.grid_of(1).text().contains(&expected_second)
    });
}

#[test]
fn empty_control_input() {
    use rusterm::transport::{InProcessTransport, SessionTransport};

    let mut opts = SpawnOptions::new("/bin/sh", "/tmp").args(["-c", "cat"]);
    opts.alone();
    let term = Terminal::spawn(opts, || {}).unwrap();
    let tr = InProcessTransport::new(term);
    assert!(tr.terminal().pid() > 0);
    tr.send_control_input("", false).unwrap();
    tr.send_control_input("", true).unwrap();
    tr.terminate();
    tr.wait();
}
