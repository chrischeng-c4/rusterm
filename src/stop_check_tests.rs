use std::cell::RefCell;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use weave_desktop::testing::Harness;
use weave_desktop::{Setup, WeaveApp};
use weave_reactive::signal;

use super::*;
use crate::claude_scan::Pass;
use crate::daemon_client::DaemonClient;
use crate::Clipboard;
use crate::{view_of, ProfileState, Program, QuitDialog, Session, Status, Workspace};

fn info(id: &str) -> ClaudeSessionInfo {
    ClaudeSessionInfo {
        id: id.to_owned(),
        name: Some(format!("name-{id}")),
        resumed: None,
        derived: false,
        auto: false,
        inner: false,
    }
}

/// A tab with the live session `live` that holds the conversation `claude`.
fn tab(live: SessionId, claude: Option<&str>) -> Session {
    let program = if claude.is_some() {
        Program::Claude
    } else {
        Program::Shell
    };
    let mut session = Session::new("~", None, program, Status::Idle);
    session.live = Some(live);
    session.claude_session_id = claude.map(str::to_owned);
    session.session_name = claude.map(|id| format!("name-{id}"));
    session
}

fn rusterm(tabs: Vec<Session>) -> Rusterm {
    Rusterm::new(vec![Workspace::new("home", tabs)])
}

fn held(rusterm: &Rusterm, live: SessionId) -> Option<String> {
    rusterm
        .profiles
        .iter()
        .flat_map(|p| &p.workspaces)
        .flat_map(|w| &w.sessions)
        .find(|s| s.live == Some(live))
        .and_then(|s| s.claude_session_id.clone())
}

#[test]
fn a_tab_without_claude_and_without_output_loses_the_id_that_moved() {
    let mut rusterm = rusterm(vec![tab(1, Some("x")), tab(2, Some("x"))]);
    assert!(rusterm.holds_elsewhere(1, "x"));
    rusterm.claim_claude(1, "x", &|_| Seen::Runs(None));
    assert_eq!(held(&rusterm, 1).as_deref(), Some("x"));
    assert_eq!(held(&rusterm, 2), None);
    assert!(!rusterm.holds_elsewhere(1, "x"));
}

#[test]
fn a_tab_that_runs_another_conversation_takes_its_own() {
    let mut rusterm = rusterm(vec![tab(1, Some("x")), tab(2, Some("x"))]);
    rusterm.claim_claude(1, "x", &|_| Seen::Runs(Some(info("y"))));
    assert_eq!(held(&rusterm, 2).as_deref(), Some("y"));
}

#[test]
fn a_tab_the_window_cannot_tell_about_keeps_its_id() {
    let mut rusterm_ = rusterm(vec![tab(1, Some("x")), tab(2, Some("x"))]);
    rusterm_.claim_claude(1, "x", &|_| Seen::Unknown);
    assert_eq!(held(&rusterm_, 2).as_deref(), Some("x"));
    // The same conversation in both is not certain either.
    rusterm_.claim_claude(1, "x", &|_| Seen::Runs(Some(info("x"))));
    assert_eq!(held(&rusterm_, 2).as_deref(), Some("x"));
    // Nor is a tab that is still resuming.
    let mut resuming = tab(2, Some("x"));
    resuming.resume_pending = true;
    let mut rusterm_ = rusterm(vec![tab(1, Some("x")), resuming]);
    rusterm_.claim_claude(1, "x", &|_| Seen::Runs(None));
    assert_eq!(held(&rusterm_, 2).as_deref(), Some("x"));
}

#[test]
fn a_tab_of_another_profile_without_a_shell_loses_the_id_too() {
    let mut shown = rusterm(vec![tab(1, Some("x"))]);
    let mut other = ProfileState::default();
    let mut stored = tab(9, Some("x"));
    stored.live = None;
    other.workspaces = vec![Workspace::new("home", vec![stored])];
    shown.profiles.push(other);
    shown.claim_claude(1, "x", &|_| Seen::Runs(None));
    assert_eq!(
        shown.profiles[1].workspaces[0].sessions[0].claude_session_id,
        None
    );
}

/// The other tab can end first: then this one still resumes it.
#[test]
fn a_tab_that_has_not_started_waits_for_the_conversation_that_moved() {
    let mut cold = tab(9, Some("x"));
    cold.live = None;
    let mut two = cold.clone();
    two.waiting_claude_session_id = Some("w".to_owned());
    let mut rusterm = rusterm(vec![tab(1, Some("x")), cold, two]);
    assert!(rusterm.holds_elsewhere(1, "x"));
    // Each look of the running tab comes here.
    for _ in 0..2 {
        rusterm.claim_claude(1, "x", &|_| Seen::Runs(None));
        assert!(!rusterm.holds_elsewhere(1, "x"));
        let tabs = &rusterm.workspaces[0].sessions;
        assert_eq!(tabs[1].claude_session_id, None);
        assert_eq!(tabs[1].waiting_claude_session_id.as_deref(), Some("x"));
        assert_eq!(tabs[1].session_name.as_deref(), Some("name-x"));
        assert!(tabs[1].not_started());
        assert_eq!(tabs[2].claude_session_id.as_deref(), Some("w"));
        assert_eq!(tabs[2].waiting_claude_session_id.as_deref(), Some("x"));
    }
}

#[test]
fn a_profile_with_a_tab_that_has_not_started_is_in_use() {
    let mut cold = tab(1, Some("x"));
    cold.live = None;
    let mut ended = tab(2, None);
    ended.exit = Some(crate::terminal::ExitStatus::Code(0));
    assert!(rusterm(vec![ended.clone(), cold]).has_tabs_in_use());
    assert!(!rusterm(vec![ended]).has_tabs_in_use());
    assert!(rusterm(vec![tab(3, None)]).has_tabs_in_use());
}

#[test]
fn only_claude_tabs_without_a_certain_id_are_named() {
    let mut claude_without = tab(2, None);
    claude_without.program = Program::Claude;
    let shown = rusterm(vec![
        tab(1, Some("a")),
        claude_without,
        tab(3, None),
        tab(4, Some("d")),
        tab(5, None),
    ]);
    let named = |names: &[&str], doubt| Missing {
        names: names.iter().map(|n| (*n).to_owned()).collect(),
        doubt,
    };
    assert_eq!(shown.not_resumable(&[]), named(&["home"], false));
    // Unsure without a saved id: it still has none.
    assert_eq!(shown.not_resumable(&[5]), named(&["home", "home"], false));
    // Unsure with a saved id: "no saved id" would not be true of it.
    assert_eq!(shown.not_resumable(&[4]), named(&["home", "name-d"], true));
}

#[test]
fn the_chinese_line_names_three_and_counts_the_rest() {
    let five = ["A", "B", "C", "D", "E"];
    assert_eq!(missing_line_zh(&missing(&[], false)), None);
    assert_eq!(
        missing_line_zh(&missing(&five[..2], false)).as_deref(),
        Some("2 個 Claude 對話沒有存到 id，無法自動接回：A、B。")
    );
    assert_eq!(
        missing_line_zh(&missing(&five, false)).as_deref(),
        Some("5 個 Claude 對話沒有存到 id，無法自動接回：A、B、C，另外還有 2 個。")
    );
    assert_eq!(
        missing_line_zh(&missing(&five[..2], true)).as_deref(),
        Some("2 個 Claude 對話可能無法自動接回：A、B。")
    );
}

fn missing(names: &[&str], doubt: bool) -> Missing {
    Missing {
        names: names.iter().map(|n| (*n).to_owned()).collect(),
        doubt,
    }
}

type Kept = Rc<RefCell<Option<(Shared, Rc<Sessions>)>>>;

/// A window connected to a daemon that counts the requests to stop. It
/// refuses them, or takes them and ends a second later.
fn open_connected(tag: &str, refuses: bool) -> (Harness, Shared, Rc<Sessions>, Arc<AtomicUsize>) {
    let socket = std::path::PathBuf::from(format!("/tmp/hg-q-{}-{tag}.sock", std::process::id()));
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).unwrap();
    let stops = Arc::new(AtomicUsize::new(0));
    let (count, path) = (Arc::clone(&stops), socket.clone());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let (count, path) = (Arc::clone(&count), path.clone());
            std::thread::spawn(move || {
                let reader = BufReader::new(stream.try_clone().unwrap());
                for line in reader.lines().map_while(Result::ok) {
                    let answer = if line.contains("\"hello\"") {
                        serde_json::json!({"kind":"hello",
                            "protocol_version":crate::daemon::DAEMON_PROTOCOL_VERSION,
                            "daemon_pid":1,"uptime_secs":1,"session_count":0})
                    } else if line.contains("\"subscribe\"") {
                        // Without it the window asks again each second.
                        serde_json::json!({"kind":"ok"})
                    } else if line.contains("\"shutdown\"") {
                        count.fetch_add(1, Ordering::SeqCst);
                        if refuses {
                            serde_json::json!({"kind":"error","message":"no"})
                        } else {
                            let _ = writeln!(stream, r#"{{"kind":"shutdown_ack"}}"#);
                            std::thread::sleep(std::time::Duration::from_secs(1));
                            std::fs::remove_file(&path).unwrap();
                            continue;
                        }
                    } else {
                        serde_json::json!({"kind":"error","message":"unknown"})
                    };
                    let _ = writeln!(stream, "{answer}");
                }
            });
        }
    });
    let client = Arc::new(DaemonClient::connect(&socket).unwrap());
    let kept: Kept = Rc::default();
    let out = Rc::clone(&kept);
    let mut harness = Harness::open(1280., 800., move |wake| {
        WeaveApp::new(
            move || wake.wake(),
            move |cx: &mut Setup| {
                let (woken, _) = cx.channel();
                let (answered, _) = cx.channel();
                let (telemetry, _) = cx.channel();
                let (sys, _) = cx.channel();
                let sessions = Rc::new(Sessions::new_with_daemon(
                    || Err("no shell".to_owned()),
                    Clipboard::memory(),
                    woken,
                    answered,
                    telemetry,
                    sys,
                    Arc::new(|_, _| {}),
                    Some((client, 1)),
                ));
                let state = signal(asked(Stop::Quit, Check::Clean, None));
                let (answer, answers) = cx.channel();
                hear_stops(answer);
                let ended = Rc::clone(&sessions);
                cx.receive(answers, move |result| stopped(state, &ended, result));
                *out.borrow_mut() = Some((state, Rc::clone(&sessions)));
                view_of(cx, state, Some(sessions), None)
            },
        )
    });
    harness.draw();
    let (state, sessions) = kept.borrow().clone().unwrap();
    (harness, state, sessions, stops)
}

fn pump(harness: &mut Harness, mut done: impl FnMut(&mut Harness) -> bool) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !done(harness) {
        assert!(std::time::Instant::now() < until, "{}", text_of(harness));
        let _ = harness.take_wake(std::time::Duration::from_millis(20));
        harness.draw();
    }
}

#[test]
fn stop_all_and_quit_sends_one_stop_and_closes_after_it() {
    let (mut harness, state, sessions, stops) = open_connected("once", false);
    proceed(state, &sessions, Stop::Quit);
    proceed(state, &sessions, Stop::Quit);
    confirm(state, &sessions);
    cancel(state, &sessions);
    assert!(ask_of(state).is_some_and(|ask| ask.stopping));
    assert!(!harness.runtime_mut().take_close());
    pump(&mut harness, |h| h.runtime_mut().take_close());
    assert_eq!(stops.load(Ordering::SeqCst), 1);
    assert!(ask_of(state).is_none());
}

#[test]
fn a_refused_stop_keeps_the_window() {
    let (mut harness, state, sessions, _) = open_connected("refused", true);
    proceed(state, &sessions, Stop::Quit);
    pump(&mut harness, |_| {
        ask_of(state).is_some_and(|ask| ask.failed.is_some())
    });
    harness.draw();
    assert!(!harness.runtime_mut().take_close(), "closed without a stop");
    assert!(text_of(&harness).contains("Could not stop rustermd: no"));
    assert!(state.0.with(|h| !h.quit_confirmed));
    cancel(state, &sessions);
    assert!(ask_of(state).is_none());
}

pub(super) fn open(rusterm: Rusterm) -> (Harness, Shared, Rc<Sessions>) {
    let kept: Kept = Rc::default();
    let out = Rc::clone(&kept);
    let mut harness = Harness::open(1280., 800., move |wake| {
        WeaveApp::new(
            move || wake.wake(),
            move |cx: &mut Setup| {
                let (woken, _) = cx.channel();
                let (answered, _) = cx.channel();
                let (telemetry, _) = cx.channel();
                let (sys, _) = cx.channel();
                let sessions = Rc::new(Sessions::new(
                    || Err("no shell".to_owned()),
                    Clipboard::memory(),
                    woken,
                    answered,
                    telemetry,
                    sys,
                    Arc::new(|_, _| {}),
                ));
                let state = signal(rusterm);
                *out.borrow_mut() = Some((state, Rc::clone(&sessions)));
                view_of(cx, state, Some(sessions), None)
            },
        )
    });
    harness.draw();
    let (state, sessions) = kept.borrow().clone().unwrap();
    (harness, state, sessions)
}

fn asked(stop: Stop, check: Check, then: Option<Check>) -> Rusterm {
    let mut shown = rusterm(vec![tab(1, Some("a"))]);
    shown.restart_ask = Some(Ask {
        stop,
        check,
        then,
        seq: 7,
        unsaved: None,
        stopping: false,
        failed: None,
    });
    shown
}

fn done(unsure: &[SessionId]) -> ScanOutcome {
    ScanOutcome::Done(Pass {
        changed: Vec::new(),
        unsure: unsure.to_vec(),
    })
}

fn ask_of(state: Shared) -> Option<Ask> {
    state.0.with(|h| h.restart_ask.clone())
}

pub(super) fn text_of(harness: &Harness) -> String {
    let dom = harness.runtime().dom();
    let mut stack = vec![dom.by_id("window").expect("window node")];
    let mut all = String::new();
    while let Some(node) = stack.pop() {
        all.push_str(dom.get(node).unwrap().name());
        all.push('\n');
        stack.extend(dom.children(node));
    }
    all
}

fn can_press(harness: &mut Harness, id: &str) -> bool {
    let found = harness.runtime_mut().activate(id).is_ok();
    harness.draw();
    found
}

#[test]
fn a_clean_answer_lets_a_pressed_stop_go_on() {
    let (_harness, state, sessions) = open(asked(Stop::Quit, Check::Checking, Some(Check::Clean)));
    checked(state, &sessions, 7, done(&[]));
    assert_eq!(ask_of(state), None);
    assert!(state.0.with(|h| h.quit_confirmed));
}

#[test]
fn a_bad_answer_is_shown_and_nothing_stops() {
    for (outcome, check) in [
        (done(&[1]), Check::Missing(missing(&["name-a"], true))),
        (ScanOutcome::TimedOut, Check::Failed),
        (ScanOutcome::Unavailable, Check::Failed),
    ] {
        let (_harness, state, sessions) =
            open(asked(Stop::Quit, Check::Checking, Some(Check::Clean)));
        checked(state, &sessions, 7, outcome);
        let ask = ask_of(state).expect("still asking");
        assert_eq!((ask.check, ask.then), (check, None));
        assert!(!state.0.with(|h| h.quit_confirmed));
    }
}

#[test]
fn the_answer_already_shown_lets_the_second_press_go_on() {
    let (_harness, state, sessions) = open(asked(Stop::Quit, Check::Checking, Some(Check::Failed)));
    checked(state, &sessions, 7, ScanOutcome::TimedOut);
    assert!(state.0.with(|h| h.quit_confirmed));
}

#[test]
fn the_answer_of_an_old_or_cancelled_look_changes_nothing() {
    let (_harness, state, sessions) = open(asked(Stop::Quit, Check::Checking, Some(Check::Clean)));
    checked(state, &sessions, 6, done(&[]));
    assert_eq!(ask_of(state).unwrap().check, Check::Checking);
    cancel(state, &sessions);
    checked(state, &sessions, 7, done(&[]));
    assert_eq!(ask_of(state), None);
    assert!(!state.0.with(|h| h.quit_confirmed));
}

#[test]
fn a_window_without_rustermd_has_nothing_to_look_for() {
    let mut shown = rusterm(vec![tab(1, Some("a"))]);
    shown.quit_dialog = Some(QuitDialog {
        live_sessions: 1,
        daemon_connected: false,
        daemon_pid: None,
    });
    let (_harness, state, sessions) = open(shown);
    open_quit(state, &sessions);
    assert_eq!(ask_of(state), None);
    assert!(state
        .0
        .with(|h| h.quit_confirmed && h.quit_dialog.is_none()));
}

#[test]
fn a_second_press_while_checking_starts_nothing() {
    let (_harness, state, sessions) = open(asked(Stop::Quit, Check::Checking, Some(Check::Clean)));
    open_quit(state, &sessions);
    confirm(state, &sessions);
    ask_update(state, &sessions);
    let ask = ask_of(state).unwrap();
    assert_eq!((ask.stop, ask.seq), (Stop::Quit, 7));
}

#[test]
fn while_checking_the_stop_button_cannot_be_pressed_and_cancel_can() {
    let (mut harness, state, _) = open(asked(Stop::Quit, Check::Checking, Some(Check::Clean)));
    assert!(text_of(&harness).contains("正在確認 Claude 對話…"));
    can_press(&mut harness, "stop-confirm");
    assert_eq!(ask_of(state).map(|ask| ask.seq), Some(7), "it was pressed");
    assert!(can_press(&mut harness, "stop-cancel"));
    assert_eq!(ask_of(state), None);
}

#[test]
fn a_failed_look_says_so_in_the_quit_dialog() {
    let (mut harness, _, _) = open(asked(Stop::Quit, Check::Failed, None));
    let text = text_of(&harness);
    assert!(
        text.contains("無法確認 Claude 對話，有些可能無法自動接回。"),
        "{text}"
    );
    assert!(text.contains("仍要全部停止"), "{text}");
    assert!(can_press(&mut harness, "stop-confirm"));
}

#[test]
fn the_update_question_shows_each_answer_in_english() {
    for (check, words) in [
        (Check::Checking, "Checking Claude conversations…"),
        (
            Check::Failed,
            "Rusterm could not check the Claude conversations. Some may not be resumed automatically.",
        ),
        (
            Check::Missing(missing(&["a"], false)),
            "1 Claude conversation has no saved id and cannot be resumed automatically: a.",
        ),
        (
            Check::Missing(missing(&["a"], true)),
            "1 Claude conversation may not be resumed automatically: a.",
        ),
    ] {
        let (harness, _, _) = open(asked(Stop::Update { tabs: 9 }, check, None));
        let text = text_of(&harness);
        assert!(text.contains(words), "{text}");
    }
}

#[test]
fn the_would_end_question_uses_the_chinese_lines() {
    let ending = WouldEnd {
        private: 1,
        in_window: 0,
    };
    let (mut harness, state, _) = open(asked(
        Stop::WouldEnd(ending),
        Check::Checking,
        Some(Check::Clean),
    ));
    assert!(text_of(&harness).contains("正在確認 Claude 對話…"));
    can_press(&mut harness, "would-end-confirm");
    assert_eq!(ask_of(state).map(|ask| ask.seq), Some(7), "it was pressed");
}

/// Each way the window ends says in the log which held texts went with it.
mod ended {
    use super::*;
    use crate::held_text::tests::hold_three;
    use std::process::Command;

    const PATH: &str = "RUSTERM_TEST_END";

    /// Ends a window by the way that [`PATH`] names. It runs as a program of
    /// its own, so that the test below can read its log.
    #[test]
    #[ignore = "run by the test of the log"]
    fn a_window_ends() {
        let Ok(path) = std::env::var(PATH) else {
            return;
        };
        let (mut harness, state, sessions) =
            open(asked(Stop::Quit, Check::Checking, Some(Check::Clean)));
        state.1.update(|h| {
            // The question of a stop would hold the close request.
            if path.ends_with("close") {
                h.restart_ask = None;
            }
            hold_three(h);
        });
        match path.as_str() {
            "close" => assert!(harness.runtime_mut().request_close().unwrap()),
            "keep-running" => crate::quit_detach(state, &sessions),
            "stop-own-shells" => checked(state, &sessions, 7, done(&[])),
            "rustermd-stopped" => stopped(state, &sessions, Ok(())),
            "restart" => crate::restart_window::finish(
                crate::restart_window::Done::went_well(),
                state,
                &sessions,
            ),
            "keep-running-and-close" => {
                crate::quit_detach(state, &sessions);
                assert!(harness.runtime_mut().request_close().unwrap());
            }
            other => panic!("{other}"),
        }
        // A close request that is allowed takes the queued one with it.
        if !path.ends_with("close") {
            assert!(harness.runtime_mut().take_close(), "the window stays");
        }
    }

    #[test]
    fn each_way_the_window_ends_logs_each_lost_text_once() {
        let mut wrong = Vec::new();
        for path in [
            "close",
            "keep-running",
            "stop-own-shells",
            "rustermd-stopped",
            "restart",
            "keep-running-and-close",
        ] {
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "stop_check::tests::ended::a_window_ends"])
                .args(["--ignored", "--nocapture"])
                .env(PATH, path)
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(out.status.success(), "{path}: {log}");
            assert!(!log.contains("secret"), "{path}: {log}");
            let lines = log
                .lines()
                .filter(|line| line.contains("a text for the tab"));
            let count = |words: &str| lines.clone().filter(|l| l.contains(words)).count();
            let found = (lines.clone().count(), count("may not have been sent"));
            if found != (3, 1) {
                wrong.push((path, found));
            }
        }
        assert!(wrong.is_empty(), "lines, and of them typed: {wrong:?}");
    }
}

mod flush {
    use super::*;
    use crate::restart_window::{keep, Keep};
    use crate::store::Saver;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rusterm-flush-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn wait(harness: &mut Harness, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            harness.draw();
            if done() {
                return;
            }
            assert!(Instant::now() < deadline, "{}", text_of(harness));
            let _ = harness.take_wake(Duration::from_millis(20));
        }
    }

    fn quitting() -> Rusterm {
        asked(Stop::Quit, Check::Checking, Some(Check::Clean))
    }

    #[test]
    fn the_tabs_are_in_the_file_before_anything_stops() {
        let dir = scratch("latest");
        let file = dir.join("workspaces.json");
        let (mut harness, state, sessions) = open(quitting());
        let saver = Rc::new(Saver::new(file.clone(), None).unwrap());
        keep(Keep::Saver(Rc::downgrade(&saver)));
        checked(state, &sessions, 7, done(&[]));
        wait(&mut harness, || state.0.with(|h| h.quit_confirmed));
        let written = std::fs::read_to_string(&file).unwrap();
        assert!(written.contains("\"a\""), "{written}");
        keep(Keep::Nothing);
    }

    #[test]
    fn a_failed_write_stops_nothing_until_the_user_was_told() {
        // By the button, so the window draws what follows.
        let (mut harness, state, _) = open(asked(Stop::Quit, Check::Failed, None));
        keep(Keep::Broken("the disk is full".to_owned()));
        assert!(can_press(&mut harness, "stop-confirm"));
        assert!(!state.0.with(|h| h.quit_confirmed));
        let text = text_of(&harness);
        assert!(
            text.contains("分頁資料沒有存到（the disk is full）"),
            "{text}"
        );
        assert!(text.contains("仍要全部停止"), "{text}");
        // The second press tries to write again, and then does as the user says.
        assert!(can_press(&mut harness, "stop-confirm"));
        assert!(state.0.with(|h| h.quit_confirmed));
        keep(Keep::Nothing);
    }

    #[test]
    fn a_slow_write_keeps_the_tabs_until_it_ends() {
        let (release, held) = mpsc::channel::<()>();
        let (mut harness, state, sessions) = open(quitting());
        let saver = Rc::new(
            Saver::writing(
                Duration::from_millis(1),
                Duration::from_millis(5),
                None,
                move |_| {
                    let _ = held.recv();
                    Ok(())
                },
            )
            .unwrap(),
        );
        keep(Keep::Saver(Rc::downgrade(&saver)));
        checked(state, &sessions, 7, done(&[]));
        for _ in 0..5 {
            harness.draw();
            let _ = harness.take_wake(Duration::from_millis(20));
        }
        assert!(!state.0.with(|h| h.quit_confirmed));
        assert_eq!(ask_of(state).unwrap().check, Check::Checking);
        release.send(()).unwrap();
        drop(release);
        wait(&mut harness, || state.0.with(|h| h.quit_confirmed));
        keep(Keep::Nothing);
    }

    #[test]
    fn a_saver_that_has_ended_is_a_failed_write() {
        let (mut harness, state, sessions) = open(quitting());
        keep(Keep::Saver(std::rc::Weak::new()));
        checked(state, &sessions, 7, done(&[]));
        wait(&mut harness, || {
            ask_of(state).is_some_and(|ask| ask.check != Check::Checking)
        });
        assert!(!state.0.with(|h| h.quit_confirmed));
        keep(Keep::Nothing);
    }

    #[test]
    fn a_window_that_cannot_hear_from_a_look_says_the_look_failed() {
        assert_eq!(
            unheard(false, false),
            Some(ScanOutcome::Done(Pass::default()))
        );
        assert_eq!(unheard(true, false), Some(ScanOutcome::Unavailable));
        assert_eq!(unheard(true, true), None);
    }
}

/// A shell that could not be started at launch has had no resume command: the
/// tab must still hold its conversation when a plain shell starts later.
#[test]
fn a_tab_whose_resume_could_not_start_keeps_its_conversation() {
    let (_harness, _, sessions) = open(rusterm(vec![tab(1, Some("a"))]));
    let mut stored = tab(9, Some("a"));
    stored.live = None;
    let mut shown = rusterm(vec![stored]);
    shown.resume_every_tab(&sessions);
    let tab = &shown.workspaces[0].sessions[0];
    assert!(tab.resume_pending);
    assert_eq!(tab.claude_session_id.as_deref(), Some("a"));
}
