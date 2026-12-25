//! The first picture does not wait until `rustermd` has the layout of the
//! window (#352). The stand-in holds that request; nothing here makes load.

mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusterm::daemon::{DaemonLayout, SpawnSessionRequest};
use rusterm::daemon_client::{requests_of_this_thread, DaemonClient};
use rusterm::terminal::SpawnOptions;
use rusterm::Launch;
use support::slow_app::{empty_home, grid, wait, ECHO};
use support::slow_daemon::{Cut, SlowDaemon};
use support::{sh, PATIENCE};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

/// Longer than any request of the window waited for its answer.
const HELD: Duration = Duration::from_secs(45);
/// What the issue allows for the first picture.
const AT_ONCE: Duration = Duration::from_secs(1);

/// The shell of each tab here, with nothing of the user's home.
fn shell() -> SpawnOptions {
    sh(ECHO)
        .env("HOME", env!("CARGO_TARGET_TMPDIR"))
        .env("HISTFILE", "/dev/null")
}

/// The window up to its first picture, and how long that took.
fn open(socket: &Path) -> (Harness, Duration) {
    let (path, control) = (socket.to_owned(), socket.with_extension("ctl"));
    let start = Instant::now();
    let mut harness = Harness::open(1000., 600., move |wake| {
        rusterm::live_app_with_daemon_and_control(
            move || wake.wake(),
            || {
                Ok(Launch {
                    options: shell(),
                    fallback: false,
                })
            },
            Clipboard::memory(),
            None,
            Arc::new(rusterm::notify::NoopNotifier),
            path,
            Some(control),
        )
    });
    harness.draw();
    (harness, start.elapsed())
}

/// The fastest of three windows has its picture at once. A wait for `rustermd`
/// is in every one of them, a busy test machine is not.
#[track_caller]
fn opens_at_once(socket: &Path) -> Harness {
    let mut times = Vec::new();
    for _ in 0..3 {
        let (harness, time) = open(socket);
        if time < AT_ONCE {
            return harness;
        }
        times.push(time);
    }
    panic!("the first picture came after {times:?}");
}

/// A `rustermd` with one tab that has printed "ready", and without a layout.
fn with_a_tab(tag: &str) -> (SlowDaemon, DaemonClient) {
    empty_home();
    let daemon = SlowDaemon::start(tag);
    let direct = DaemonClient::connect(&daemon.direct).unwrap();
    let tab = SpawnSessionRequest::from_options("w".into(), shell(), false);
    direct.spawn_session(tab).unwrap();
    let end = Instant::now() + PATIENCE;
    while !direct.tail_lines(0, 20).unwrap().concat().contains("ready") {
        assert!(Instant::now() < end, "the tab does not get ready");
        std::thread::sleep(Duration::from_millis(10));
    }
    (daemon, direct)
}

fn layout(direct: &DaemonClient) -> Option<DaemonLayout> {
    direct.status().expect("status").layout
}

/// Serves the window until `rustermd` has a layout.
fn wait_for_layout(harness: &mut Harness, direct: &DaemonClient) -> DaemonLayout {
    wait(harness, "a layout", |_| layout(direct).is_some());
    layout(direct).unwrap()
}

#[test]
fn a_layout_that_is_held_does_not_hold_the_first_picture() {
    let (daemon, direct) = with_a_tab("held");
    daemon.hold(&["save_layout"], HELD);
    let mut harness = opens_at_once(&daemon.socket);
    wait(&mut harness, "the text of the tab", |h| {
        grid(h, 0).contains("ready")
    });
    assert_eq!(layout(&direct), None, "the request was not held");
    // It arrives without anything that the user does.
    daemon.release();
    let layout = wait_for_layout(&mut harness, &direct);
    assert_eq!(layout.workspaces.len(), 1);
    assert_eq!(layout.workspaces[0].tabs.len(), 1);
    assert_eq!(layout.workspaces[0].tabs[0].live, Some(0));
}

/// What the thread of the window asks: the greeting and the status before the
/// window is built, and nothing later.
#[test]
fn the_thread_of_the_window_asks_nothing_after_the_status() {
    let (daemon, _direct) = with_a_tab("count");
    let before = requests_of_this_thread().len();
    let (mut harness, _) = open(&daemon.socket);
    wait(&mut harness, "the text of the tab", |h| {
        grid(h, 0).contains("ready")
    });
    // Not asked for here: the test runs on the thread of the window.
    wait(&mut harness, "the layout", |_| {
        daemon.last("save_layout").is_some()
    });
    harness.settle(Duration::from_millis(300), PATIENCE);
    let made = requests_of_this_thread().split_off(before);
    assert_eq!(made.last().map(String::as_str), Some("status"), "{made:?}");
    let questions = made.iter().filter(|op| *op != "hello");
    assert_eq!(questions.count(), 1, "{made:?}");
}

/// A `rustermd` that has just started, with no tab and no layout.
#[test]
fn a_new_tab_starts_while_the_first_layout_is_held() {
    empty_home();
    let daemon = SlowDaemon::start("new");
    let direct = DaemonClient::connect(&daemon.direct).unwrap();
    daemon.hold(&["save_layout"], HELD);
    let mut harness = opens_at_once(&daemon.socket);
    wait(&mut harness, "the first tab", |h| {
        grid(h, 0).contains("ready")
    });
    assert_eq!(layout(&direct), None, "the request was not held");
    daemon.release();
    wait_for_layout(&mut harness, &direct);
    wait(&mut harness, "the tab in the layout", |_| {
        layout(&direct).is_some_and(|l| l.workspaces[0].tabs[0].live == Some(0))
    });
}

#[test]
fn a_first_layout_whose_connection_ends_is_sent_again() {
    let (daemon, direct) = with_a_tab("again");
    daemon.cut("save_layout", Cut::Before);
    let (mut harness, _) = open(&daemon.socket);
    wait_for_layout(&mut harness, &direct);
    assert!(daemon.asked("save_layout", None) > 1, "nothing was cut");
}

/// Closed before anything else, with the layout still on its way.
#[test]
fn a_window_that_closes_right_after_its_first_picture_leaves_its_layout() {
    let (daemon, direct) = with_a_tab("close");
    daemon.hold(&["save_layout"], Duration::from_millis(300));
    let (mut harness, _) = open(&daemon.socket);
    let runtime = harness.runtime_mut();
    assert!(!runtime.request_close().expect("a question"));
    harness.draw();
    let runtime = harness.runtime_mut();
    runtime.activate("quit-detach").expect("a press");
    let layout = layout(&direct).expect("a layout");
    assert_eq!(layout.workspaces[0].tabs.len(), 1);
}
