//! The window's restart entries, rendered headless: the quit dialog, App
//! settings, the update notice and the control method.

use super::*;
use std::cell::RefCell;
use weave_desktop::testing::Harness;

fn sessions_for(cx: &mut Setup) -> Rc<Sessions> {
    let (woken, _) = cx.channel();
    let (answered, _) = cx.channel();
    let (telemetry_tx, _) = cx.channel();
    let (sys_tx, _) = cx.channel();
    Rc::new(Sessions::new(
        || Err("no shell".to_owned()),
        Clipboard::memory(),
        woken,
        answered,
        telemetry_tx,
        sys_tx,
        Arc::new(|_, _| {}),
    ))
}

pub(super) fn rusterm() -> Rusterm {
    let tab = Session::new("~", None, Program::Shell, Status::Idle);
    Rusterm::new(vec![Workspace::new("home", vec![tab])])
}

pub(super) type Kept = Rc<RefCell<Option<(Shared, Rc<Sessions>)>>>;

/// A window with `rusterm`, and the state and sessions it holds.
pub(super) fn open(rusterm: Rusterm) -> (Harness, Kept) {
    let kept: Kept = Rc::default();
    let out = Rc::clone(&kept);
    let mut harness = Harness::open(1280., 800., move |wake| {
        WeaveApp::new(
            move || wake.wake(),
            move |cx| {
                let sessions = sessions_for(cx);
                let state = signal(rusterm);
                *out.borrow_mut() = Some((state, Rc::clone(&sessions)));
                view_of(cx, state, Some(sessions), None)
            },
        )
    });
    harness.draw();
    (harness, kept)
}

pub(super) fn state_of(kept: &Kept) -> Shared {
    kept.borrow().as_ref().unwrap().0
}

pub(super) fn sessions_of(kept: &Kept) -> Rc<Sessions> {
    Rc::clone(&kept.borrow().as_ref().unwrap().1)
}

pub(super) fn press(harness: &mut Harness, id: &str) -> bool {
    let found = harness.runtime_mut().activate(id).is_ok();
    harness.draw();
    harness.draw();
    found
}

#[test]
fn the_quit_dialog_has_a_restart_row_that_closes_the_dialog() {
    let mut shown = rusterm();
    shown.quit_dialog = Some(QuitDialog {
        live_sessions: 1,
        daemon_connected: true,
        daemon_pid: Some(1),
    });
    let (mut harness, kept) = open(shown);
    assert!(press(&mut harness, "quit-restart"), "no restart row");
    let state = state_of(&kept).0;
    assert!(state.with(|h| h.quit_dialog.is_none()));
}

#[test]
fn app_settings_has_a_restart_button() {
    let mut shown = rusterm();
    shown.app_settings_open = true;
    let (mut harness, _) = open(shown);
    assert!(press(&mut harness, "app-restart"), "no restart button");
}

#[test]
fn later_hides_the_update_notice_and_remembers_the_build() {
    let dir = std::env::temp_dir().join(format!("hg-ui-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    restart_window::set_test_dir(Some(dir.clone()));
    let mut shown = rusterm();
    shown.update_build = Some("9.9.9+abc1234".to_owned());
    let (mut harness, kept) = open(shown);
    assert!(press(&mut harness, "update-later"), "no Later button");
    restart_window::set_test_dir(None);
    assert!(state_of(&kept).0.with(|h| h.update_build.is_none()));
    let text = std::fs::read_to_string(dir.join(restart::DISMISSED_FILE)).unwrap();
    assert!(text.contains("9.9.9+abc1234"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_update_notice_offers_a_restart() {
    let mut shown = rusterm();
    shown.update_build = Some("9.9.9+abc1234".to_owned());
    let (mut harness, _) = open(shown);
    assert!(press(&mut harness, "update-restart"), "no Restart button");
}

#[test]
fn a_finished_restart_closes_the_window_and_keeps_the_sessions() {
    let dir = std::env::temp_dir().join(format!("hg-ui-fin-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_harness, kept) = open(rusterm());
    let writer = dir.clone();
    let done = restart_window::run_restart(
        &dir,
        "tok",
        std::time::Duration::from_secs(2),
        |token| restart::new_window_starts(&writer, token).map(drop),
        None,
    );
    let state = state_of(&kept);
    restart_window::finish(done, state, &sessions_of(&kept));
    assert!(state.0.with(|h| h.quit_confirmed));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_control_method_app_restart_answers_the_caller() {
    let (_harness, kept) = open(rusterm());
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let envelope = control::ControlEnvelope {
        request: control::ControlRequest {
            id: serde_json::json!(5),
            method: "app.restart".to_owned(),
            params: serde_json::json!({}),
        },
        reply: tx,
        tty_client: None,
        peer_cred: None,
        call: control::Call::default(),
    };
    handle_control_request(state_of(&kept), &sessions_of(&kept), envelope);
    let response = rx.try_recv().expect("no answer");
    assert!(response
        .error
        .unwrap_or_default()
        .contains("installed Rusterm app"));
}

#[test]
fn a_build_that_needs_a_newer_rustermd_is_offered_with_a_stop_button() {
    let mut shown = rusterm();
    shown.update_build = Some("9.9.9+abc1234".to_owned());
    shown.update_needs_stop = true;
    let (mut harness, _) = open(shown);
    assert!(press(&mut harness, "update-restart"), "no stop button");
}

#[test]
fn a_failed_restart_shows_its_reason_until_dismissed() {
    let mut shown = rusterm();
    shown.restart_error = Some("the tabs differ".to_owned());
    let (mut harness, kept) = open(shown);
    assert!(press(&mut harness, "restart-error-dismiss"), "no notice");
    assert!(state_of(&kept).0.with(|h| h.restart_error.is_none()));
}

#[test]
fn a_window_whose_restart_failed_offers_only_to_close() {
    let mut harness = Harness::open(900., 600., |wake| {
        restart_failed_app(
            move || wake.wake(),
            "the previous window did not close".to_owned(),
        )
    });
    harness.draw();
    assert!(harness.runtime_mut().activate("unreachable-again").is_err());
    assert!(harness.runtime_mut().activate("unreachable-close").is_ok());
}
