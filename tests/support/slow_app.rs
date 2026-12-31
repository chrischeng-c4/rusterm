//! The window on a [`SlowDaemon`].

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use rusterm::daemon_client::DaemonClient;
use rusterm::Launch;
use surface_app::{Key, KeyPress, Modifiers};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

use super::slow_daemon::SlowDaemon;
use super::{sh, PATIENCE};

/// What the issue allows for an answer of the window.
pub const PROMPT: Duration = Duration::from_millis(100);

/// Prints a line for each line it gets, and a command as it is.
pub const ECHO: &str = "stty -echo; echo ready; while read x; do \
    case $x in !*) echo \"$x\";; *) echo \"got-$x\";; esac; done";

pub type Answer = mpsc::Receiver<Result<serde_json::Value, String>>;

pub struct App {
    pub harness: Harness,
    pub daemon: SlowDaemon,
    pub direct: DaemonClient,
    pub control: PathBuf,
}

impl App {
    pub fn open(tag: &str) -> Self {
        Self::with(tag, Clipboard::memory(), |_| {})
    }

    /// `before` finds the `rustermd` that the window is going to attach to.
    pub fn with(tag: &str, clipboard: Clipboard, before: impl FnOnce(&DaemonClient)) -> Self {
        let daemon = SlowDaemon::start(tag);
        before(&DaemonClient::connect(&daemon.direct).expect("connect"));
        let control = daemon.socket.with_extension("ctl");
        let (path, ctl) = (daemon.socket.clone(), control.clone());
        let mut harness = Harness::open(1000., 600., move |wake| {
            rusterm::live_app_with_daemon_and_control(
                move || wake.wake(),
                || {
                    Ok(Launch {
                        options: sh(ECHO),
                        fallback: false,
                    })
                },
                clipboard,
                None,
                Arc::new(rusterm::notify::NoopNotifier),
                path,
                Some(ctl),
            )
        });
        let direct = DaemonClient::connect(&daemon.direct).expect("connect");
        wait(&mut harness, "the first tab", |h| {
            grid(h, 0).contains("ready")
        });
        Self {
            harness,
            daemon,
            direct,
            control,
        }
    }

    /// Opens a second tab and shows it.
    pub fn second_tab(&mut self) {
        command(&mut self.harness, "t", false);
        wait(&mut self.harness, "the second tab", |h| {
            grid(h, 1).contains("ready")
        });
    }

    /// Lets the wakes of the start pass.
    pub fn settle(&mut self) {
        self.harness.settle(Duration::from_millis(300), PATIENCE);
    }

    /// Types into a tab past the window, and waits until the tab has printed.
    pub fn print(&self, id: u64, text: &str) {
        let (sent, client) = (format!("{text}\r"), &self.direct);
        client.write_user(id, sent.as_bytes()).expect("write");
        let deadline = Instant::now() + PATIENCE;
        let want = format!("got-{text}");
        while !client.tail_lines(id, 5).expect("tail").contains(&want) {
            assert!(Instant::now() < deadline, "no {want}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Asks over the control socket and serves the window until the answer.
    pub fn ask(&mut self, method: &'static str) -> serde_json::Value {
        self.call(method, serde_json::json!({}))
    }

    pub fn call(&mut self, method: &'static str, params: serde_json::Value) -> serde_json::Value {
        let answer = self.start(method, params);
        self.answer(&answer).expect("an answer")
    }

    /// Asks and goes on. The answer comes only while the window is served.
    pub fn start(&self, method: &'static str, params: serde_json::Value) -> Answer {
        let (send, answer) = mpsc::channel();
        let control = self.control.clone();
        std::thread::spawn(move || {
            let _ = send.send(rusterm::control::send_request(&control, method, params));
        });
        answer
    }

    pub fn answer(&mut self, answer: &Answer) -> Result<serde_json::Value, String> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            self.harness.take_wake(Duration::from_millis(5));
            if let Ok(answer) = answer.try_recv() {
                return answer.map_err(|error| error.to_string());
            }
            assert!(Instant::now() < deadline, "no answer");
        }
    }

    /// Serves the window until `rustermd` was asked for `op`.
    pub fn until_asked(&mut self, op: &str) {
        let deadline = Instant::now() + PATIENCE;
        while self.daemon.asked(op, None) == 0 {
            assert!(Instant::now() < deadline, "{op} was not asked");
            self.harness.take_wake(Duration::from_millis(5));
        }
    }
}

pub fn grid(harness: &Harness, id: u64) -> String {
    let dom = harness.runtime().dom();
    dom.by_id(&format!("terminal-grid-{id}"))
        .and_then(|id| dom.get(id).ok()?.cell_grid_value())
        .map(|grid| grid.text())
        .unwrap_or_default()
}

pub fn wait(harness: &mut Harness, what: &str, done: impl Fn(&Harness) -> bool) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        harness.draw();
        if done(harness) {
            return;
        }
        assert!(Instant::now() < deadline, "timeout: {what}");
        harness.take_wake(Duration::from_millis(20));
    }
}

pub fn command(harness: &mut Harness, letter: &str, shift: bool) {
    let modifiers = Modifiers {
        meta: true,
        shift,
        ..Modifiers::default()
    };
    let press = KeyPress::new(Key::Character(letter.into()), modifiers);
    // The terminal has the first look at a key, as in the app.
    if !harness.runtime_mut().key(&press).expect("key") {
        assert!(harness.runtime_mut().shortcut(&press).expect("shortcut"));
    }
    harness.draw();
}

/// The fastest of three tries takes less than [`PROMPT`]. A wait for rustermd
/// is in every one of them, a busy test machine is not.
pub fn prompt(what: &str, mut act: impl FnMut()) {
    let times: Vec<Duration> = (0..3)
        .map(|_| {
            let start = Instant::now();
            act();
            start.elapsed()
        })
        .collect();
    assert!(times.iter().min() < Some(&PROMPT), "{what}: {times:?}");
}
