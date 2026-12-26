//! A window whose `rustermd` was replaced, before it has noticed it: the
//! numbers of its tabs name other tabs there (#378). Here the window believes
//! that its `rustermd` is another process than the one that answers.

use std::path::Path;
use std::time::{Duration, Instant};

use super::*;
use crate::daemon::{DaemonServer, DaemonState};
use crate::home::Alone;
use crate::tab_input::{Change, Heard, Queue};
use crate::terminal::{Position, SearchMatch, SpawnOptions};

/// What the test shares with the window.
struct Other {
    sessions: Sessions,
    /// The connection of the window.
    window: Arc<DaemonClient>,
    /// The `rustermd` that answers now.
    direct: DaemonClient,
    /// A tab of it, with a number that the window has too.
    tab: SessionInfo,
}

fn shell() -> SpawnOptions {
    let mut options = SpawnOptions::new("/bin/sh", "/tmp")
        .args(["-c", "echo marker; read line; read line"])
        .env("PATH", "/usr/bin:/bin");
    options.alone();
    options
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < end, "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Runs `test` with a window of a `rustermd` that has been replaced.
fn replaced(name: &str, test: impl FnOnce(Other) + 'static) {
    let base = PathBuf::from(format!("/tmp/rt-other-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("sessions")).unwrap();
    let socket = base.join("d.sock");
    let server =
        DaemonServer::start_with_state(&socket, Arc::new(DaemonState::new())).expect("daemon");
    let direct = DaemonClient::connect(&socket).expect("connect");
    let request = SpawnSessionRequest::from_options("ws".into(), shell(), false);
    let tab = direct.spawn_session(request).expect("a tab");
    until("the tab prints", || {
        let lines = direct.tail_lines(tab.id, 5).expect("lines");
        lines.iter().any(|line| line.contains("marker"))
    });
    let window = Arc::new(DaemonClient::connect(&socket).expect("the window"));
    crate::restart_window::set_test_dir(Some(base.clone()));

    let claude = base.join("sessions");
    let _app = weave_desktop::WeaveApp::new(
        || {},
        move |cx| {
            let (woken, _) = cx.channel::<SessionId>();
            let (answered, _) = cx.channel::<Answer>();
            let (telemetry, _) = cx.channel::<TelemetrySnapshot>();
            let (metrics, _) = cx.channel::<SystemMetrics>();
            let sessions = Sessions::new_with_daemon(
                || {
                    Ok(Launch {
                        options: shell(),
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                woken,
                answered,
                telemetry,
                metrics,
                Arc::new(|_, _| {}),
                Some((Arc::clone(&window), std::process::id() + 1)),
            );
            sessions.set_claude_sessions_dir(claude);
            test(Other {
                sessions,
                window,
                direct,
                tab,
            });
            move || surface_app::View::new(surface::Node::new(surface::Role::Group, "test"))
        },
    );
    crate::restart_window::set_test_dir(None);
    drop(server);
    let _ = std::fs::remove_dir_all(&base);
}

fn tabs(of: &DaemonClient) -> Vec<SessionId> {
    let status = of.status().expect("status");
    status.sessions.iter().map(|tab| tab.id).collect()
}

/// Waits until all that the window has for the tab is sent or given up.
fn sent(live: &Live) {
    let end = Instant::now() + Duration::from_secs(20);
    assert!(live.transport().flush(end), "the queue of the tab");
}

fn found() -> SearchMatch {
    let start = Position { line: 0, column: 0 };
    let end = Position { line: 0, column: 5 };
    SearchMatch { start, end }
}

/// A request that the window did not send, as if its `rustermd` were gone.
fn kept<T: std::fmt::Debug>(what: &str, answer: std::io::Result<T>) {
    match answer {
        Err(error) if error.kind() == std::io::ErrorKind::NotConnected => {}
        answer => panic!("{what}: {answer:?}"),
    }
}

#[test]
fn a_tab_that_ends_after_its_time_is_not_ended_there() {
    replaced("parked", |other| {
        other.sessions.attach_existing(&other.tab);
        let live = other.sessions.live(other.tab.id).expect("attached");
        assert!(other.sessions.park(other.tab.id));
        let later = Instant::now() + DEFAULT_UNDO_GRACE + Duration::from_secs(1);
        assert_eq!(other.sessions.reap_expired_parked(later), [other.tab.id]);
        sent(&live);
        assert_eq!(tabs(&other.direct), [other.tab.id]);
    });
}

/// What a queue says of itself goes nowhere.
struct Quiet;

impl Heard for Quiet {
    fn starts(&self, _: u64) {}
    fn ends(&self, _: bool, _: bool) {}
    fn lost(&self, _: usize, _: &str) {}
}

/// The queue of a tab, without the check of the window that comes before it:
/// that one refuses keys only once the window has noticed the change.
#[test]
fn nothing_is_typed_or_changed_there() {
    replaced("input", |other| {
        let id = other.tab.id;
        let size = other.direct.snapshot(id).expect("screen").size;
        let queue = Queue::new(&other.window, id, Arc::new(Quiet));
        let changes = [
            Change::Write(b"typed\r".to_vec()),
            Change::Control {
                text: "control".to_owned(),
                submit: true,
            },
            Change::Size(41, 11, 8, 16),
            Change::ToBottom,
            Change::Acknowledge,
        ];
        for change in changes {
            queue.put(change).expect("taken");
            assert!(queue.flush(Instant::now() + Duration::from_secs(20)));
        }
        assert!(queue.type_at_prompt("line").is_err(), "typed at a prompt");
        let status = other.direct.program_status(id).expect("status");
        assert_eq!(status.user_input_seq, 0);
        assert_eq!(other.direct.snapshot(id).expect("screen").size, size);
        let lines = other.direct.tail_lines(id, 10).expect("lines").join("\n");
        assert!(!lines.contains("typed"), "{lines}");
        assert!(!lines.contains("control"), "{lines}");

        // Each request of its own, so that none can lose its check unseen.
        let window = &other.window;
        kept("write", window.write_user(id, b"typed\r"));
        kept("control", window.send_control_input(id, "control", true));
        kept("resize", window.resize(id, 41, 11, 8, 16));
        kept("scroll", window.scroll(id, 1));
        kept("to the bottom", window.scroll_to_bottom(id));
        kept("to a match", window.scroll_to_match(id, "marker", found()));
        kept("clear", window.clear_scrollback(id));
        kept("acknowledge", window.acknowledge_status(id));
        kept("type at a prompt", window.type_at_prompt(id, "line"));
        kept("close", window.close_session(id));
        let request = SpawnSessionRequest::from_options("ws".into(), shell(), false);
        kept("spawn", window.spawn_session(request));
        assert_eq!(tabs(&other.direct), [id]);
    });
}

#[test]
fn nothing_is_read_there() {
    replaced("read", |other| {
        other.sessions.attach_existing(&other.tab);
        let live = other.sessions.live(other.tab.id).expect("attached");
        let lines = live.transport().tail_lines(5);
        assert_eq!(lines, Vec::<String>::new());

        let (window, id) = (&other.window, other.tab.id);
        kept("lines", window.tail_lines(id, 5));
        let SearchMatch { start, end } = found();
        kept("copy", window.text_between(id, start, end));
        kept("search", window.search(id, "marker"));
        kept("prompt", window.prompt(id));
    });
}

#[test]
fn a_shell_that_came_for_no_tab_is_not_closed_there() {
    replaced("unused", |other| {
        let close = other.sessions.close_unused(other.tab.id).expect("a thread");
        close.join().expect("done");
        assert_eq!(tabs(&other.direct), [other.tab.id]);
    });
}

#[test]
fn no_shell_is_started_there() {
    replaced("spawn", |other| {
        let binding = crate::profiles::Binding::default();
        let tab = crate::tab_id::new();
        let asker = other
            .sessions
            .asker(&tab, "ws", &binding)
            .expect("a rustermd");
        let asked = asker
            .ready()
            .expect("ready")
            .ask(Some(Path::new("/tmp")), None);
        assert!(asked.is_err(), "{asked:?}");
        assert_eq!(tabs(&other.direct), [other.tab.id]);
    });
}

#[test]
fn its_shells_do_not_name_the_conversations() {
    replaced("scan", |other| {
        // A scan asks nothing while the window has no tab.
        other.sessions.attach_existing(&other.tab);
        let (tell, told) = std::sync::mpsc::channel();
        let limit = Duration::from_secs(20);
        other.sessions.begin_claude_scan(limit, move |outcome| {
            let _ = tell.send(outcome);
        });
        let outcome = told.recv_timeout(limit * 2).expect("an outcome");
        assert!(matches!(outcome, ScanOutcome::Unavailable), "{outcome:?}");
    });
}

#[test]
fn a_start_of_a_window_ends_no_closed_tab_there() {
    replaced("closed", |other| {
        let id = other.tab.id;
        let tab_id = other.tab.tab_id.clone().expect("a tab id");
        let layout = DaemonLayout {
            snapshot: Some(serde_json::json!({
                "closed_tabs": [{ "tab_id": tab_id, "live": id }]
            })),
            selected: 0,
            workspaces: Vec::new(),
        };
        other.direct.save_layout(layout).expect("saved");
        let mut status = other.direct.status().expect("status");
        // The one that said it, which is not the one that answers now.
        status.daemon_pid = std::process::id() + 1;
        let window = Arc::new(DaemonClient::connect(other.direct.socket_path()).expect("connect"));
        crate::closed_tabs::end(&window, &mut status, None);
        assert_eq!(tabs(&other.direct), [id]);
    });
}
