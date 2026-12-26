//! The window goes on while `rustermd` is late (#174). The stand-in holds the
//! requests; nothing here makes load.

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use rusterm::daemon::{DaemonServer, SpawnSessionRequest};
use rusterm::daemon_client::{requests_of_this_thread, DaemonClient};
use support::slow_app::{command, grid, prompt, wait, App, ECHO};
use support::slow_daemon::{Cut, SlowDaemon};
use support::{sh, PATIENCE};
use surface::Rect;
use surface_app::{Modifiers, PointerButton, PointerInput, PointerPhase};
use weave_desktop::testing::Harness;

const LATE: Duration = Duration::from_secs(2);
/// Every request that reads a tab.
const READS: [&str; 5] = [
    "snapshot",
    "program_status",
    "text_between",
    "tail_lines",
    "status",
];

/// What the window tells `rustermd` about its tabs.
const TOLD: [&str; 2] = ["save_layout", "set_auto_nudge"];

/// The requests of `body` that read a tab and were made on this thread.
fn reads_here(body: impl FnOnce()) -> Vec<String> {
    made_here(&READS, body)
}

fn made_here(ops: &[&str], body: impl FnOnce()) -> Vec<String> {
    let before = requests_of_this_thread().len();
    body();
    let mut made = requests_of_this_thread().split_off(before);
    made.retain(|op| ops.contains(&op.as_str()));
    made
}

#[test]
fn a_late_rustermd_stops_neither_a_control_question_nor_a_change_of_tab() {
    let mut app = App::open("late");
    app.second_tab();
    app.settle();
    app.daemon.hold(&READS, LATE);
    app.print(1, "one");
    let reads = reads_here(|| {
        prompt("wake", || {
            app.harness.take_wake(Duration::from_millis(1));
        });
        prompt("tab list", || {
            let tabs = app.ask("tab.list");
            assert_eq!(tabs["tabs"].as_array().unwrap().len(), 2);
        });
        // The other tab, back, and again.
        let mut other = true;
        prompt("change of tab", || {
            command(&mut app.harness, if other { "[" } else { "]" }, true);
            let id = u64::from(!other);
            assert!(grid(&app.harness, id).contains("ready"), "tab {id}");
            other = !other;
        });
    });
    assert_eq!(reads, [""; 0], "asked on the thread of the window");
    app.daemon.release();
}

#[test]
fn the_last_screen_is_shown_and_the_ones_between_are_skipped() {
    let mut app = App::open("last");
    app.settle();
    let before = app.daemon.asked("snapshot", Some(0));
    // Held until all lines are there, however long that takes.
    app.daemon.hold(&["snapshot"], Duration::from_secs(60));
    for n in 0..8 {
        app.print(0, &format!("line-{n}"));
        app.harness.take_wake(Duration::from_millis(20));
    }
    app.daemon.release();
    wait(&mut app.harness, "the last line", |h| {
        grid(h, 0).contains("got-line-7")
    });
    let asked = app.daemon.asked("snapshot", Some(0)) - before;
    assert!(asked <= 4, "{asked} screens for eight changes");
}

#[test]
fn a_hidden_tab_is_asked_for_its_state_and_not_for_its_screen() {
    let mut app = App::open("hidden");
    app.second_tab();
    app.settle();
    let screens = app.daemon.asked("snapshot", Some(0));
    let states = app.daemon.asked("program_status", Some(0));
    app.print(0, "unseen");
    wait(&mut app.harness, "a question for the state", |_| {
        app.daemon.asked("program_status", Some(0)) > states
    });
    assert_eq!(app.daemon.asked("snapshot", Some(0)), screens);
    command(&mut app.harness, "[", true);
    wait(&mut app.harness, "the current screen", |h| {
        grid(h, 0).contains("got-unseen")
    });
}

#[test]
fn a_new_size_and_output_at_the_same_time_end_with_both() {
    let mut app = App::open("size");
    app.settle();
    let columns = |app: &App| app.direct.snapshot(0).expect("snapshot").size.columns;
    let before = columns(&app);
    app.daemon.hold(&["snapshot"], Duration::from_millis(300));
    app.print(0, "before");
    app.harness.resize(760., 500.);
    app.harness.draw();
    app.print(0, "after");
    wait(&mut app.harness, "both", |h| {
        let text = grid(h, 0);
        let dom = h.runtime().dom();
        let shown = dom.by_id("terminal-grid-0").and_then(|id| {
            let grid = dom.get(id).ok()?.cell_grid_value()?;
            Some(grid.columns())
        });
        let now = app.direct.snapshot(0).expect("snapshot").size.columns;
        text.contains("got-after") && now < before && shown == Some(u32::from(now))
    });
}

/// `click` does nothing while the shown screen of the tab is an old one.
fn an_old_screen_ignores(tag: &str, click: impl FnOnce(&mut Harness)) {
    let mut app = App::open(tag);
    app.direct.write_user(0, b"! echo ran-it\r").expect("write");
    let run = "bang-run-0-0";
    wait(&mut app.harness, "the button", |h| {
        h.runtime().dom().by_id(run).is_some()
    });
    app.second_tab();
    // The command leaves the screen while the tab is hidden.
    for n in 0..60 {
        app.print(0, &format!("line-{n}"));
    }
    app.daemon.hold(&["snapshot"], LATE);
    command(&mut app.harness, "[", true);
    assert!(app.harness.runtime().dom().by_id(run).is_some(), "old");
    click(&mut app.harness);
    app.harness.draw();
    app.daemon.release();
    wait(&mut app.harness, "the current screen", |h| {
        grid(h, 0).contains("got-line-59")
    });
    app.print(0, "end");
    let lines = app.direct.tail_lines(0, 200).expect("tail");
    let ran = lines.iter().any(|line| line.contains("got-echo ran-it"));
    assert!(!ran, "{lines:?}");
}

#[test]
fn a_click_does_not_run_what_a_tab_showed_before_it_was_hidden() {
    an_old_screen_ignores("old-click", |harness| {
        harness
            .runtime_mut()
            .activate("bang-run-0-0")
            .expect("a press");
    });
}

#[test]
fn a_command_click_does_not_run_what_a_tab_showed_before_it_was_hidden() {
    an_old_screen_ignores("old-link", |harness| {
        let at = second_row(harness);
        command_click(harness, PointerPhase::Down, at);
        command_click(harness, PointerPhase::Up, at);
    });
}

/// A place in the second row. The cells of the harness are 8 by 16 pixels.
fn second_row(harness: &Harness) -> (f32, f32) {
    let dom = harness.runtime().dom();
    let grid = dom.by_id("terminal-grid-0").expect("a grid");
    let bounds = harness.runtime().computed().expect("a layout").nodes[grid.index()].bounds;
    (bounds.x + 4. * 8. + 1., bounds.y + 17.)
}

fn command_click(harness: &mut Harness, phase: PointerPhase, position: (f32, f32)) {
    harness
        .runtime_mut()
        .dispatch_pointer_input(PointerInput {
            phase,
            button: Some(PointerButton::Primary),
            position,
            bounds: Rect::default(),
            modifiers: Modifiers {
                meta: true,
                ..Modifiers::default()
            },
            click_count: u32::from(phase == PointerPhase::Down) as _,
        })
        .expect("the pointer is taken");
    harness.draw();
}

#[test]
fn a_rustermd_that_is_gone_leaves_the_last_screen() {
    let mut app = App::open("gone");
    app.print(0, "kept");
    wait(&mut app.harness, "the line", |h| {
        grid(h, 0).contains("got-kept")
    });
    app.daemon.server.shutdown();
    let reads = reads_here(|| {
        let end = Instant::now() + Duration::from_millis(500);
        while Instant::now() < end {
            app.harness.take_wake(Duration::from_millis(20));
        }
        app.ask("tab.list");
    });
    assert_eq!(reads, [""; 0]);
    app.harness.draw();
    assert!(grid(&app.harness, 0).contains("got-kept"));
}

#[test]
fn requests_of_two_threads_do_not_wait_for_each_other() {
    let daemon = SlowDaemon::start("two");
    let client = Arc::new(DaemonClient::connect(&daemon.socket).expect("connect"));
    daemon.hold(&["status"], LATE);
    let slow = Arc::clone(&client);
    let waiting = std::thread::spawn(move || slow.status().is_ok());
    while daemon.asked("status", None) == 0 {
        std::thread::sleep(Duration::from_millis(5));
    }
    // Once only: after a wait for the first one, the next would be quick.
    let start = Instant::now();
    client.telemetry_snapshot().expect("an answer");
    assert!(start.elapsed() < LATE / 2, "{:?}", start.elapsed());
    daemon.release();
    assert!(waiting.join().unwrap());
}

#[test]
fn the_layout_and_the_auto_ask_switch_do_not_wait() {
    let mut app = App::open("layout");
    app.second_tab();
    app.settle();
    let asked = |app: &App| TOLD.map(|op| app.daemon.asked(op, None));
    let before = asked(&app);
    app.daemon.hold(&TOLD, LATE);
    let made = made_here(&TOLD, || {
        let mut other = true;
        prompt("change of tab", || {
            command(&mut app.harness, if other { "[" } else { "]" }, true);
            other = !other;
        });
        let mut on = false;
        prompt("the switch", || {
            app.call("config.auto_nudge", serde_json::json!({ "enabled": on }));
            on = !on;
        });
    });
    assert_eq!(made, [""; 0], "asked on the thread of the window");
    app.daemon.release();
    // The third change ended at the first tab.
    let direct = &app.direct;
    let selected = || {
        let layout = direct.status().expect("status").layout;
        layout.expect("a layout").workspaces[0].selected
    };
    wait(&mut app.harness, "the last layout", |_| selected() == 0);
    app.settle();
    assert_eq!(
        app.direct
            .status()
            .expect("status")
            .layout
            .expect("a layout")
            .workspaces[0]
            .selected,
        0,
        "an older layout came later"
    );
    let after = asked(&app);
    for (op, (after, before)) in TOLD.iter().zip(after.into_iter().zip(before)) {
        assert!(
            (1..=3).contains(&(after - before)),
            "{op}: {before} {after}"
        );
    }
}

/// "Close window" in the question at the end. The process ends right after it.
fn quit(app: &mut App) {
    let runtime = app.harness.runtime_mut();
    assert!(!runtime.request_close().expect("a question"));
    app.harness.draw();
    let runtime = app.harness.runtime_mut();
    runtime.activate("quit-detach").expect("a press");
}

#[test]
fn a_quit_sends_the_last_layout() {
    let mut app = App::open("quit-layout");
    app.second_tab();
    app.settle();
    app.daemon
        .hold(&["save_layout"], Duration::from_millis(300));
    command(&mut app.harness, "[", true);
    quit(&mut app);
    let layout = app.direct.status().expect("status").layout;
    assert_eq!(layout.expect("a layout").workspaces[0].selected, 0);
}

/// A restart of the window ends it in the middle of a wake. What else came with
/// this wake is applied after the end has waited, and is sent too. That the
/// window waits for it is in `src/layouts_tests.rs`, with a clock of the test.
#[test]
fn what_changes_after_the_wait_of_a_quit_is_sent_too() {
    let mut app = App::open("quit-after");
    app.second_tab();
    app.settle();
    quit(&mut app);
    let before = app.daemon.asked("save_layout", None);
    command(&mut app.harness, "[", true);
    // The window goes, and `rustermd` stays.
    drop(app.harness);
    let selected = || {
        let layout = app.direct.status().expect("status").layout;
        layout.expect("a layout").workspaces[0].selected
    };
    let end = Instant::now() + PATIENCE;
    while selected() != 0 {
        assert!(Instant::now() < end, "the last layout was not sent");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(app.daemon.asked("save_layout", None), before + 1);
}

/// Both waits of a window that ends, the one of the quit and the one when the
/// window goes, share one second.
#[test]
fn a_quit_waits_one_second_in_all_for_a_late_rustermd() {
    let took = [0, 1, 2].map(|round| {
        let mut app = App::open(&format!("quit-late-{round}"));
        app.second_tab();
        app.settle();
        app.daemon.hold(&["save_layout"], Duration::from_secs(60));
        command(&mut app.harness, "[", true);
        let start = Instant::now();
        quit(&mut app);
        command(&mut app.harness, "]", true);
        drop(app.harness);
        start.elapsed()
    });
    // A busy machine is not late three times. Two waits would take 2 s.
    assert!(
        took.iter().min() < Some(&Duration::from_millis(1800)),
        "{took:?}"
    );
}

#[test]
fn a_quit_that_was_called_off_takes_nothing_from_the_next_one() {
    let mut app = App::open("quit-cancel");
    app.second_tab();
    app.settle();
    let runtime = app.harness.runtime_mut();
    assert!(!runtime.request_close().expect("a question"));
    app.harness.draw();
    let runtime = app.harness.runtime_mut();
    runtime.activate("quit-cancel").expect("a press");
    // Longer than a quit waits.
    app.serve(Duration::from_millis(1200));
    app.daemon
        .hold(&["save_layout"], Duration::from_millis(300));
    command(&mut app.harness, "[", true);
    quit(&mut app);
    let layout = app.direct.status().expect("status").layout;
    assert_eq!(layout.expect("a layout").workspaces[0].selected, 0);
}

/// Changes the shown tab while the layout cannot arrive.
fn lose_a_layout(app: &mut App) {
    // The window tries twice.
    app.daemon.cut("save_layout", Cut::Before);
    app.daemon.cut("save_layout", Cut::Before);
    let before = app.daemon.asked("save_layout", None);
    command(&mut app.harness, "[", true);
    let end = Instant::now() + PATIENCE;
    while app.daemon.asked("save_layout", None) < before + 2 {
        assert!(Instant::now() < end, "the layout was not sent twice");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_layout_that_did_not_arrive_is_sent_again_at_the_quit() {
    let mut app = App::open("quit-again");
    app.second_tab();
    app.settle();
    lose_a_layout(&mut app);
    quit(&mut app);
    drop(app.harness);
    let layout = app.direct.status().expect("status").layout;
    assert_eq!(layout.expect("a layout").workspaces[0].selected, 0);
}

fn wait_for_the_subscription(app: &mut App) {
    let end = Instant::now() + PATIENCE;
    while app.daemon.last("subscribe").is_none() {
        assert!(Instant::now() < end, "no subscription");
        app.serve(Duration::from_millis(5));
    }
    app.settle();
}

/// Stops `rustermd`, which the window hears of, and starts another one.
fn start_another(app: &mut App) -> DaemonServer {
    app.daemon.server.shutdown();
    let end = Instant::now() + PATIENCE;
    while app.daemon.direct.exists() || !app.daemon.said_end() {
        assert!(Instant::now() < end, "the old rustermd is still there");
        std::thread::sleep(Duration::from_millis(5));
    }
    app.settle();
    let another = DaemonServer::start(&app.daemon.direct).expect("another");
    // The threads of the old one are in this process and would still answer.
    app.daemon.end_connections();
    another
}

/// Another window has stopped `rustermd`, and a new one has started another. The
/// tabs of this window are not there, and their numbers are used again.
#[test]
fn another_rustermd_keeps_its_own_layout() {
    let mut app = App::open("quit-another");
    app.second_tab();
    wait_for_the_subscription(&mut app);
    let layout = app.direct.status().expect("status").layout;
    let another = start_another(&mut app);
    let client = DaemonClient::connect(&app.daemon.direct).expect("connect");
    let mut newer = layout.expect("a layout");
    newer.workspaces[0].name = "of the new window".to_owned();
    client.save_layout(newer.clone()).expect("saved");
    let stored = || client.status().expect("status").layout;
    // A click in the old window.
    command(&mut app.harness, "[", true);
    app.settle();
    assert_eq!(stored().as_ref(), Some(&newer), "after a change");
    // And its quit, with a change right before it.
    command(&mut app.harness, "]", true);
    quit(&mut app);
    drop(app.harness);
    assert_eq!(stored().as_ref(), Some(&newer), "after the quit");
    another.shutdown();
}

/// The time before the window hears of it: its next connection is one to the
/// new `rustermd`.
#[test]
fn another_rustermd_gets_no_layout_before_the_window_has_noticed_it() {
    let mut app = App::open("quit-unnoticed");
    app.second_tab();
    wait_for_the_subscription(&mut app);
    let before = app.direct.status().expect("status").layout;
    app.daemon.replace();
    let asked = app.daemon.asked("save_layout", None);
    command(&mut app.harness, "[", true);
    quit(&mut app);
    drop(app.harness);
    assert_eq!(app.direct.status().expect("status").layout, before);
    assert_eq!(app.daemon.asked("save_layout", None), asked);
}

/// Turns Auto-Ask on in the window and ends the window. Returns how often a
/// `rustermd` was told of the switches.
fn turn_auto_ask_on(mut app: App) -> usize {
    let before = app.daemon.asked("set_auto_nudge", None);
    app.call("config.auto_nudge", serde_json::json!({"enabled": true}));
    app.settle();
    quit(&mut app);
    drop(app.harness);
    app.daemon.asked("set_auto_nudge", None) - before
}

/// Its tabs have the same numbers, and Auto-Ask types into them.
#[test]
fn another_rustermd_keeps_its_own_auto_ask_switches() {
    // This is how it is with the right one.
    let mut app = App::open("ask-same");
    wait_for_the_subscription(&mut app);
    assert_eq!(turn_auto_ask_on(app), 1);

    let mut app = App::open("ask-another");
    wait_for_the_subscription(&mut app);
    let another = start_another(&mut app);
    assert_eq!(turn_auto_ask_on(app), 0);
    another.shutdown();
}

#[test]
fn another_rustermd_gets_no_auto_ask_switch_before_the_window_has_noticed_it() {
    let mut app = App::open("ask-unnoticed");
    wait_for_the_subscription(&mut app);
    app.daemon.replace();
    assert_eq!(turn_auto_ask_on(app), 0);
}

/// The time before the window hears of it, for the end of a tab: by
/// `tab close --force`, and by the quit after `tab close` (#378).
#[test]
fn another_rustermd_gets_no_close_before_the_window_has_noticed_it() {
    for force in [true, false] {
        let mut app = App::open(if force { "close-force" } else { "close-quit" });
        app.second_tab();
        wait_for_the_subscription(&mut app);
        app.daemon.replace();
        app.call(
            "tab.close",
            serde_json::json!({"session_id": 1, "force": force}),
        );
        quit(&mut app);
        drop(app.harness);
        assert_eq!(app.daemon.asked("close_session", None), 0, "force: {force}");
        let status = app.direct.status().expect("status");
        let ids: Vec<u64> = status.sessions.iter().map(|tab| tab.id).collect();
        assert_eq!(ids, [0, 1], "force: {force}");
    }
}

#[test]
fn a_quit_sends_the_end_of_a_closed_tab() {
    let mut app = App::open("quit-closed");
    app.second_tab();
    app.settle();
    app.daemon
        .hold(&["close_session"], Duration::from_millis(500));
    app.call(
        "tab.close",
        serde_json::json!({"session_id": 1, "force": true}),
    );
    quit(&mut app);
    let status = app.direct.status().expect("status");
    let ids: Vec<u64> = status.sessions.iter().map(|tab| tab.id).collect();
    assert_eq!(ids, [0]);
}

/// It has other tabs with the same numbers. The closed one ended with the
/// `rustermd` that had it.
#[test]
fn another_rustermd_keeps_the_tab_with_the_number_of_a_closed_one() {
    let mut app = App::open("closed-another");
    app.second_tab();
    wait_for_the_subscription(&mut app);
    let closed = app.call("tab.close", serde_json::json!({"session_id": 1}));
    assert_eq!(closed["parked"], true);
    let another = start_another(&mut app);
    let client = DaemonClient::connect(&app.daemon.direct).expect("connect");
    let ids = [0, 1].map(|_| {
        let tab = SpawnSessionRequest::from_options("w".into(), sh(ECHO), false);
        client.spawn_session(tab).expect("a tab").id
    });
    assert_eq!(ids, [0, 1]);
    quit(&mut app);
    drop(app.harness);
    let status = client.status().expect("status");
    let left: Vec<u64> = status.sessions.iter().map(|tab| tab.id).collect();
    assert_eq!(left, ids, "after the quit");
    another.shutdown();
}
