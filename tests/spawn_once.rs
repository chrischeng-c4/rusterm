//! One request for a shell starts one shell, also when `rustermd` is late or
//! its answer is lost (#217): a second one would run without a tab.

mod support;

use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rusterm::daemon::{DaemonLayout, DaemonTabLayout, DaemonWorkspaceLayout, SpawnSessionRequest};
use rusterm::daemon_client::DaemonClient;
use support::sh;
use support::slow_daemon::{Cut, SlowDaemon};

const TAB: &str = "7f3b8c62-1d1e-4d0e-9c55-0a4b6f0e2d11";

fn request() -> SpawnSessionRequest {
    let options = sh("echo ready; read x").env("RUSTERM_TAB_ID", TAB);
    SpawnSessionRequest::from_options("w".into(), options, false)
}

/// The shell of another tab each time.
fn of_a_new_tab() -> SpawnSessionRequest {
    let mut request = request();
    let env = &mut request.options.env;
    env.retain(|(key, _)| key != "RUSTERM_TAB_ID");
    request
}

fn clients(daemon: &SlowDaemon) -> (DaemonClient, DaemonClient) {
    let connect = |path| DaemonClient::connect(path).expect("connect");
    (connect(&daemon.socket), connect(&daemon.direct))
}

#[test]
fn a_lost_answer_finds_the_shell_that_was_started() {
    let daemon = SlowDaemon::start("spawn-lost");
    let (window, direct) = clients(&daemon);
    daemon.cut("spawn_session", Cut::After);
    let info = window.spawn_session(request()).expect("the shell");
    let all = direct.status().unwrap().sessions;
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!((all[0].id, info.tab_id.as_deref()), (info.id, Some(TAB)));
    assert_eq!(daemon.asked("spawn_session", None), 1);
}

#[test]
fn a_request_that_never_arrived_is_sent_again() {
    let daemon = SlowDaemon::start("spawn-again");
    let (window, direct) = clients(&daemon);
    daemon.cut("spawn_session", Cut::Before);
    window.spawn_session(request()).expect("the shell");
    assert_eq!(direct.status().unwrap().sessions.len(), 1);
}

#[test]
fn a_late_answer_is_waited_for_and_not_asked_for_again() {
    let daemon = SlowDaemon::start("spawn-late");
    let (window, direct) = clients(&daemon);
    daemon.hold(&["spawn_session"], Duration::from_millis(700));
    let info = window.spawn_until(request(), &mut || false).expect("shell");
    assert_eq!(direct.status().unwrap().sessions[0].id, info.id);
    assert_eq!(daemon.asked("spawn_session", None), 1);
}

#[test]
fn who_gives_up_does_not_ask_again() {
    let daemon = SlowDaemon::start("spawn-end");
    let (window, _) = clients(&daemon);
    daemon.hold(&["spawn_session"], Duration::from_secs(60));
    let stop = &mut || daemon.asked("spawn_session", None) == 1;
    let error = window.spawn_until(request(), stop).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(daemon.asked("spawn_session", None), 1);
}

#[test]
fn an_error_of_rustermd_is_not_asked_for_again() {
    let daemon = SlowDaemon::start("spawn-no");
    let (window, _) = clients(&daemon);
    let mut request = request();
    request.binding.profile_id = "../x".into();
    assert!(window.spawn_session(request).is_err());
    assert_eq!(daemon.asked("spawn_session", None), 1);
}

/// A program that needs a while to start. Until then it has a copy of each
/// connection that is open now, as when another test starts a shell just then.
/// For macOS a connection has ended only when no copy is left.
fn a_slow_start() -> JoinHandle<()> {
    let (mut here, there) = UnixStream::pair().expect("a pair");
    let start = thread::spawn(move || {
        let mut slow = Command::new("/usr/bin/true");
        let started = there.as_raw_fd();
        // SAFETY: `write` and `usleep` may be called between fork and exec.
        // The descriptor is open there, because `there` is open here.
        unsafe {
            slow.pre_exec(move || {
                libc::write(started, [0u8].as_ptr().cast(), 1);
                libc::usleep(300_000);
                Ok(())
            });
        }
        assert!(slow.status().expect("a program").success());
    });
    here.read_exact(&mut [0]).expect("a start");
    start
}

#[test]
fn a_connection_that_ended_meanwhile_is_replaced() {
    let daemon = SlowDaemon::start("spawn-idle");
    let (window, direct) = clients(&daemon);
    // Also when the tab has a shell already: nothing was sent, so nothing has
    // to be looked up.
    for n in 1..=2 {
        let slow = a_slow_start();
        daemon.end_connections();
        window.spawn_session(request()).expect("the shell");
        assert_eq!(direct.status().unwrap().sessions.len(), n);
        slow.join().expect("the program");
    }
}

#[test]
fn an_answer_counts_also_when_its_connection_ends() {
    let daemon = SlowDaemon::start("spawn-behind");
    let (window, direct) = clients(&daemon);
    for n in 1..=20 {
        daemon.cut("spawn_session", Cut::Behind);
        let shell = window.spawn_session(of_a_new_tab());
        assert!(shell.is_ok(), "{n}: {shell:?}");
        assert_eq!(direct.status().unwrap().sessions.len(), n);
    }
}

#[test]
fn who_gives_up_does_not_wait_long_for_the_list() {
    let daemon = SlowDaemon::start("spawn-hang");
    let (window, _) = clients(&daemon);
    daemon.hold(&["spawn_session", "status"], Duration::from_secs(60));
    let start = Instant::now();
    let error = window.spawn_until(request(), &mut || true).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    let took = start.elapsed();
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_eq!(daemon.asked("status", None), 1);
}

#[test]
fn a_connection_that_is_lost_twice_says_so() {
    let daemon = SlowDaemon::start("spawn-twice");
    let (window, direct) = clients(&daemon);
    daemon.cut("spawn_session", Cut::Before);
    daemon.cut("spawn_session", Cut::After);
    // The second request arrived: its shell is found, too.
    let info = window.spawn_session(request()).expect("the shell");
    assert_eq!(direct.status().unwrap().sessions[0].id, info.id);
    for _ in 0..2 {
        daemon.cut("spawn_session", Cut::Before);
    }
    let error = window
        .spawn_session(of_a_new_tab())
        .unwrap_err()
        .to_string();
    assert!(error.contains("rustermd"), "{error}");
    assert_eq!(direct.status().unwrap().sessions.len(), 1);
}

/// What a `rustermd` from before the mark of a request does not know.
const NEWER: &[&str] = &["asked"];

/// The layout of a window of which one tab shows the terminal `live`.
fn showing(live: u64) -> DaemonLayout {
    let tab = DaemonTabLayout {
        tab_id: Some(TAB.to_owned()),
        folder: None,
        live: Some(live),
    };
    let workspace = DaemonWorkspaceLayout {
        name: "w".to_owned(),
        folder: None,
        selected: 0,
        tabs: vec![tab],
    };
    DaemonLayout {
        snapshot: None,
        selected: 0,
        workspaces: vec![workspace],
    }
}

/// Another terminal that was started with the id of this tab is there (#291).
#[test]
fn a_shell_that_never_arrived_is_not_taken_from_another_terminal() {
    let daemon = SlowDaemon::start("spawn-other");
    let (window, direct) = clients(&daemon);
    let other = direct.spawn_session(request()).expect("the other one");
    daemon.cut("spawn_session", Cut::Before);
    let info = window.spawn_session(request()).expect("the shell");
    assert_ne!(info.id, other.id);
    assert_eq!(direct.status().unwrap().sessions.len(), 2);
}

/// Also when the other one is the newer of the two.
#[test]
fn a_lost_answer_finds_its_own_shell_among_those_of_the_tab_id() {
    let daemon = SlowDaemon::start("spawn-mine");
    let (window, direct) = clients(&daemon);
    daemon.hold(&["status"], Duration::from_secs(60));
    daemon.cut("spawn_session", Cut::After);
    let (info, other) = thread::scope(|scope| {
        let start = scope.spawn(|| window.spawn_session(request()).expect("the shell"));
        // The list is asked for; before it is read, the other one starts.
        while daemon.asked("status", None) == 0 {
            thread::sleep(Duration::from_millis(1));
        }
        let other = direct.spawn_session(request()).expect("the other one");
        daemon.release();
        (start.join().expect("the window"), other)
    });
    assert_ne!(info.id, other.id);
    assert_eq!(direct.status().unwrap().sessions.len(), 2);
}

#[test]
fn an_older_rustermd_gives_no_terminal_that_a_tab_shows() {
    let daemon = SlowDaemon::start("spawn-older");
    daemon.without(NEWER);
    let (window, direct) = clients(&daemon);
    let other = direct.spawn_session(request()).expect("the other one");
    direct.save_layout(showing(other.id)).expect("a layout");
    daemon.cut("spawn_session", Cut::Before);
    let info = window.spawn_session(request()).expect("the shell");
    assert_ne!(info.id, other.id);
    assert_eq!(direct.status().unwrap().sessions.len(), 2);
}

/// Only a `rustermd` from before the mark is asked by the tab id.
#[test]
fn a_question_that_gets_no_answer_takes_no_terminal_by_the_tab_id() {
    let daemon = SlowDaemon::start("spawn-unsure");
    let (window, direct) = clients(&daemon);
    direct.spawn_session(request()).expect("the other one");
    daemon.cut("spawn_session", Cut::Before);
    daemon.cut("started_by", Cut::After);
    let taken = window.spawn_session(request()).map(|info| info.id);
    assert!(taken.is_err(), "{taken:?}");
    assert_eq!(direct.status().unwrap().sessions.len(), 1);
}

#[test]
fn an_older_rustermd_still_has_the_shell_of_a_lost_answer_found() {
    let daemon = SlowDaemon::start("spawn-older-lost");
    daemon.without(NEWER);
    let (window, direct) = clients(&daemon);
    daemon.cut("spawn_session", Cut::After);
    let info = window.spawn_session(request()).expect("the shell");
    let all = direct.status().unwrap().sessions;
    assert_eq!((all.len(), all[0].id), (1, info.id), "{all:?}");
}
