//! A window that cannot start a thread for the tabs of `rustermd` (#355).

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use weave_desktop::testing::Harness;

use super::*;
use crate::daemon::{DaemonServer, SpawnSessionRequest};
use crate::daemon_client::DaemonClient;
use crate::home::Alone;
use crate::terminal::SpawnOptions;
use crate::threads::refusal;

fn shell() -> SpawnOptions {
    let mut options = SpawnOptions::new("/bin/sh", "/tmp")
        .args(["-c", "echo marker; read line"])
        .env("PATH", "/usr/bin:/bin");
    options.alone();
    options
}

fn until(harness: &mut Harness, what: &str, done: impl Fn(&Harness) -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        harness.draw();
        if done(harness) {
            return;
        }
        assert!(Instant::now() < end, "never: {what}");
        harness.take_wake(Duration::from_millis(20));
    }
}

fn texts(harness: &Harness) -> String {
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

/// Opens the window of `socket`, and counts the shells that it starts itself.
fn open(socket: &std::path::Path, file: &std::path::Path, launched: &Arc<AtomicUsize>) -> Harness {
    let (socket, file, count) = (socket.to_owned(), file.to_owned(), Arc::clone(launched));
    let mut harness = Harness::open(1000., 600., move |wake| {
        live_app_auto_daemon(
            move || wake.wake(),
            move || {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(Launch {
                    options: shell(),
                    fallback: false,
                })
            },
            Clipboard::memory(),
            Some(file),
            Arc::new(notify::NoopNotifier),
            socket,
        )
    });
    harness.draw();
    harness
}

fn without(thread: &'static str) {
    let base = PathBuf::from(format!("/tmp/rt-nothread-{}-{thread}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let (socket, file) = (base.join("d.sock"), base.join("workspaces.json"));
    let server = DaemonServer::start(&socket).expect("daemon");
    let direct = DaemonClient::connect(&socket).expect("connect");
    let request = SpawnSessionRequest::from_options("ws".into(), shell(), false);
    direct.spawn_session(request).expect("a tab");
    let saved = r#"{"selected":0,"workspaces":[{"name":"saved","folder":"/tmp","selected":0,"tabs":[{}]}]}"#;
    std::fs::write(&file, saved).unwrap();
    let launched = Arc::new(AtomicUsize::new(0));

    let refused = refusal::of(thread);
    let mut harness = open(&socket, &file, &launched);
    let shown = texts(&harness);
    assert!(shown.contains("cannot reach rustermd"), "{shown}");
    until(&mut harness, "the started threads end", |_| {
        refused.running() == 0
    });
    drop(harness);
    drop(refused);
    assert_eq!(launched.load(Ordering::SeqCst), 0, "a shell of the window");
    let status = direct.status().expect("status");
    assert_eq!(status.sessions.len(), 1);
    assert_eq!(status.layout, None);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), saved);

    // The next start, with its threads.
    let mut harness = open(&socket, &file, &launched);
    until(&mut harness, "the tab of rustermd", |harness| {
        let dom = harness.runtime().dom();
        let grid = dom.by_id("terminal-grid-0");
        grid.and_then(|id| dom.get(id).ok()?.cell_grid_value())
            .is_some_and(|grid| grid.text().contains("marker"))
    });
    assert_eq!(launched.load(Ordering::SeqCst), 0);
    drop(harness);
    drop(server);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_window_without_a_reader_thread_starts_no_tab() {
    without("tab-screens");
}

#[test]
fn a_window_without_the_subscription_thread_starts_no_tab() {
    without("rustermd-sub");
}
