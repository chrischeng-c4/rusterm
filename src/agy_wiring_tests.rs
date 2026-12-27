//! From a stand-in for `agy` in a tab of `rustermd` to the id in the state
//! (#412).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use weave_reactive::signal;

use super::*;
use crate::agy_scan::Look;
use crate::home::Alone;
use crate::{Program, Rusterm, Session, Shared, Status, Workspace};

const A: &str = "11111111-2222-3333-4444-555555555555";

/// Runs the stand-in in a new tab and applies what the window hears of it until
/// `done`. Returns the id that the tab has then.
fn run(
    label: &str,
    quitting: bool,
    done: fn(&Sessions, SessionId, Option<&str>) -> bool,
) -> Option<String> {
    let base = PathBuf::from(format!("/tmp/hg-agy-wire-{}-{label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("presence")).unwrap();
    let base = std::fs::canonicalize(base).unwrap();
    let agy = base.join("agy");
    std::fs::copy(std::env::current_exe().unwrap(), &agy).unwrap();
    let sock = base.join("rustermd.sock");
    let daemon = Arc::new(crate::daemon::DaemonState::new());
    let server = crate::daemon::DaemonServer::start_with_state(&sock, daemon).expect("daemon");
    let client = DaemonClient::connect(&sock).expect("connect");
    let kept = std::rc::Rc::new(std::cell::RefCell::new(None));
    let out = std::rc::Rc::clone(&kept);
    let _app = weave_desktop::WeaveApp::new(
        || {},
        move |cx| {
            let (woken, _) = cx.channel::<SessionId>();
            let (answered, _) = cx.channel::<Answer>();
            let (telemetry, _) = cx.channel::<TelemetrySnapshot>();
            let (sys, _) = cx.channel::<SystemMetrics>();
            let sessions = Sessions::new_with_daemon(
                || {
                    let mut options = crate::terminal::SpawnOptions::new("/bin/sh", "/tmp")
                        .args(["-i"])
                        .env("PATH", "/usr/bin:/bin")
                        .env("HISTFILE", "/dev/null");
                    options.alone();
                    Ok(Launch {
                        options,
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                woken,
                answered,
                telemetry,
                sys,
                Arc::new(|_, _| {}),
                Some((Arc::new(client), std::process::id())),
            );
            sessions.set_agy_dir(base.clone());
            let id = sessions
                .open(Some(Path::new("/tmp")), Some("ws"))
                .live
                .expect("a shell");
            let mut tab = Session::new("/tmp", None, Program::Shell, Status::Idle);
            tab.live = Some(id);
            let mut shown = Rusterm::new(vec![Workspace::new("ws", vec![tab])]);
            shown.quit_confirmed = quitting;
            let state: Shared = signal(shown);
            *out.borrow_mut() = Some((std::rc::Rc::new(sessions), state, id, base.clone()));
            move || surface_app::View::new(surface::Node::new(surface::Role::Group, "test"))
        },
    );
    let (sessions, state, id, base) = kept.borrow().clone().expect("set up");
    let line = format!(
        "STAND_IN_LOCK='{}' '{}' --exact agy_scan::tests::stand_in --include-ignored\n",
        base.join(format!("presence/{A}.lock")).display(),
        base.join("agy").display(),
    );
    let live = sessions.live(id).expect("live");
    live.transport().write_user(line.as_bytes()).unwrap();
    let held = || {
        state.0.with(|h| {
            let agent = h.workspaces[0].sessions[0].other_agent.as_ref();
            agent.map(|agent| agent.session_id.clone())
        })
    };
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        sessions.sync_claude(id);
        crate::apply_claude(state, &sessions, id);
        if done(&sessions, id, held().as_deref()) {
            break;
        }
        assert!(Instant::now() < end, "not seen");
        std::thread::sleep(Duration::from_millis(50));
    }
    let found = held();
    sessions.close(id);
    drop(server);
    let _ = std::fs::remove_dir_all(&base);
    found
}

#[test]
fn the_id_of_a_stand_in_reaches_the_state() {
    let found = run("saved", false, |_, _, held| held.is_some());
    assert_eq!(found.as_deref(), Some(A));
}

#[test]
fn a_window_that_quits_takes_nothing_over() {
    let found = run("quit", true, |sessions, id, _| {
        let live = sessions.live(id).expect("live");
        let reports = live.program_status().1.is_some();
        reports && live.agy_look() == Look::Conversation(A.to_owned())
    });
    assert_eq!(found, None);
}
