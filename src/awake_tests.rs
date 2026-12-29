//! When the activity begins and ends, with a stand-in for macOS.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use super::awake::{self, Activity, Awake, Commands, MacOs, AFTER, LOOK};
use super::control::{Call, ControlEnvelope, ControlRequest};
use super::{ProfileState, Program, Rusterm, Session, Status, Workspace};
use crate::terminal::ExitStatus;

const PATIENCE: Duration = Duration::from_secs(20);
/// How long the activity is held after the last work, in these tests.
const SHORT: Duration = Duration::from_millis(300);
const NEVER: Duration = Duration::from_secs(600);
const FAST: Duration = Duration::from_millis(20);

#[derive(Clone, Default)]
struct Told(Arc<Mutex<Vec<(&'static str, Instant)>>>);

impl Told {
    fn all(&self) -> Vec<&'static str> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(what, _)| *what)
            .collect()
    }

    fn at(&self, n: usize) -> Instant {
        self.0.lock().unwrap()[n].1
    }

    fn wait(&self, want: &[&str]) {
        let deadline = Instant::now() + PATIENCE;
        while self.all() != want {
            assert!(Instant::now() < deadline, "{:?}, not {want:?}", self.all());
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn stays(&self, want: &[&str]) {
        std::thread::sleep(SHORT * 2);
        assert_eq!(self.all(), want);
    }
}

/// macOS answers a begin only after this time.
struct StandIn(Told, Duration);

impl Activity for StandIn {
    fn begin(&mut self) {
        std::thread::sleep(self.1);
        self.0 .0.lock().unwrap().push(("begin", Instant::now()));
    }

    fn end(&mut self) {
        self.0 .0.lock().unwrap().push(("end", Instant::now()));
    }
}

fn start(after: Duration) -> (Awake, Told) {
    let told = Told::default();
    let awake = Awake::start(Box::new(StandIn(told.clone(), Duration::ZERO)), after, FAST);
    (awake, told)
}

#[test]
fn without_work_nothing_begins() {
    let (awake, told) = start(SHORT);
    awake.programs(false);
    told.stays(&[]);
    drop(awake);
    told.stays(&[]);
}

#[test]
fn a_program_at_work_begins_it_once_and_its_end_ends_it_once() {
    let (awake, told) = start(SHORT);
    awake.programs(true);
    told.wait(&["begin"]);
    awake.programs(true);
    told.stays(&["begin"]);
    let stopped = Instant::now();
    awake.programs(false);
    awake.programs(false);
    told.wait(&["begin", "end"]);
    assert!(told.at(1) >= stopped + SHORT, "it ended too early");
    told.stays(&["begin", "end"]);
}

#[test]
fn work_that_goes_on_soon_does_not_begin_it_again() {
    let (awake, told) = start(NEVER);
    for _ in 0..5 {
        awake.programs(true);
        told.wait(&["begin"]);
        awake.programs(false);
        std::thread::sleep(FAST);
    }
    assert_eq!(told.all(), ["begin"]);
}

#[test]
fn work_after_the_end_begins_it_again() {
    let (awake, told) = start(SHORT);
    for want in [&["begin", "end"][..], &["begin", "end", "begin", "end"][..]] {
        awake.programs(true);
        told.wait(&want[..want.len() - 1]);
        awake.programs(false);
        told.wait(want);
    }
}

#[test]
fn a_command_holds_it_also_when_it_is_over_before_anybody_looked() {
    let (awake, told) = start(SHORT);
    drop(awake.commands().begin());
    told.wait(&["begin", "end"]);
    told.stays(&["begin", "end"]);
}

#[test]
fn the_last_of_several_commands_ends_it() {
    let (awake, told) = start(SHORT);
    let commands = awake.commands();
    let (first, second) = (commands.begin(), commands.clone().begin());
    told.wait(&["begin"]);
    drop(first);
    told.stays(&["begin"]);
    let last = Instant::now();
    drop(second);
    told.wait(&["begin", "end"]);
    assert!(told.at(1) >= last + SHORT, "it ended too early");
}

#[test]
fn a_command_and_a_program_hold_it_together() {
    let (awake, told) = start(SHORT);
    let command = awake.commands().begin();
    awake.programs(true);
    told.wait(&["begin"]);
    awake.programs(false);
    told.stays(&["begin"]);
    awake.programs(true);
    drop(command);
    told.stays(&["begin"]);
    awake.programs(false);
    told.wait(&["begin", "end"]);
}

/// Nobody wakes the window for it, and the tabs keep their last status.
#[test]
fn it_ends_when_rustermd_goes_away_and_begins_when_it_is_back() {
    let (awake, told) = start(SHORT);
    let gone = Arc::new(AtomicBool::new(false));
    let look = Arc::clone(&gone);
    awake.watch(move || look.load(Ordering::SeqCst));
    awake.programs(true);
    told.wait(&["begin"]);
    gone.store(true, Ordering::SeqCst);
    told.wait(&["begin", "end"]);
    told.stays(&["begin", "end"]);
    gone.store(false, Ordering::SeqCst);
    told.wait(&["begin", "end", "begin"]);
}

#[test]
fn a_command_holds_it_also_without_rustermd() {
    let (awake, told) = start(SHORT);
    awake.watch(|| true);
    awake.programs(true);
    told.stays(&[]);
    let _command = awake.commands().begin();
    told.wait(&["begin"]);
}

#[test]
fn a_closed_window_ends_it_at_once_and_only_once() {
    let (awake, told) = start(NEVER);
    let commands = awake.commands();
    let command = commands.begin();
    awake.programs(true);
    told.wait(&["begin"]);
    drop(awake);
    told.wait(&["begin", "end"]);
    drop(command);
    drop(commands.begin());
    told.stays(&["begin", "end"]);
}

/// 1.3 s were measured in an app that macOS held back.
#[test]
fn nobody_waits_for_macos() {
    let told = Told::default();
    let late = Duration::from_secs(2);
    let awake = Awake::start(Box::new(StandIn(told.clone(), late)), SHORT, FAST);
    let start = Instant::now();
    awake.programs(true);
    std::thread::sleep(Duration::from_millis(100));
    for work in [false, true, false, true, false] {
        awake.programs(work);
        drop(awake.commands().begin());
    }
    let took = start.elapsed();
    assert!(told.all().is_empty(), "macOS was not late");
    assert!(took < Duration::from_secs(1), "somebody waited: {took:?}");
    // What was said meanwhile is one state, not a queue.
    told.wait(&["begin", "end"]);
    told.stays(&["begin", "end"]);
}

/// macOS answers an end only when the test says so.
struct Gated(Told, mpsc::Sender<()>, mpsc::Receiver<()>);

impl Activity for Gated {
    fn begin(&mut self) {
        self.0 .0.lock().unwrap().push(("begin", Instant::now()));
    }

    fn end(&mut self) {
        self.0 .0.lock().unwrap().push(("end", Instant::now()));
        let _ = self.1.send(());
        let _ = self.2.recv_timeout(PATIENCE);
    }
}

#[test]
fn short_work_while_macos_is_late_is_not_lost() {
    let told = Told::default();
    let (ends, ending) = mpsc::channel();
    let (go, gate) = mpsc::channel();
    let awake = Awake::start(Box::new(Gated(told.clone(), ends, gate)), SHORT, FAST);
    awake.programs(true);
    told.wait(&["begin"]);
    awake.programs(false);
    ending.recv_timeout(PATIENCE).expect("an end");
    awake.programs(true);
    awake.programs(false);
    go.send(()).unwrap();
    told.wait(&["begin", "end", "begin", "end"]);
    drop(go);
}

fn envelope(method: &str, tty: bool) -> ControlEnvelope {
    ControlEnvelope {
        request: ControlRequest {
            id: serde_json::Value::Null,
            method: method.into(),
            params: serde_json::Value::Null,
        },
        reply: mpsc::sync_channel(1).0,
        tty_client: tty.then(|| Arc::new(AtomicBool::new(false))),
        peer_cred: None,
        call: Call::default(),
    }
}

fn keep(commands: &Commands, envelope: &ControlEnvelope) -> Call {
    let call = envelope.call.clone();
    commands.keep(envelope);
    call
}

#[test]
fn a_command_is_in_work_until_the_caller_and_the_window_are_done_with_it() {
    let (awake, told) = start(SHORT);
    let envelope = envelope("tab.list", false);
    let caller = keep(&awake.commands(), &envelope);
    told.wait(&["begin"]);
    drop(envelope);
    told.stays(&["begin"]);
    drop(caller);
    told.wait(&["begin", "end"]);
}

/// Its program can wait for the user for hours.
#[test]
fn an_interactive_command_holds_it_only_while_it_starts() {
    let (awake, told) = start(SHORT);
    let envelope = envelope("tty.run", true);
    let _caller = keep(&awake.commands(), &envelope);
    told.wait(&["begin", "end"]);
}

#[test]
fn a_window_without_an_activity_holds_nothing() {
    let awake = Awake::of_this_window();
    awake.programs(true);
    drop(awake.commands().begin());
    let envelope = envelope("tab.list", false);
    awake.commands().keep(&envelope);
}

#[test]
fn an_activity_is_for_one_window() {
    let told = Told::default();
    awake::hold_with(StandIn(told.clone(), Duration::ZERO), SHORT);
    let (first, second) = (Awake::of_this_window(), Awake::of_this_window());
    second.programs(true);
    told.stays(&[]);
    first.programs(true);
    told.wait(&["begin"]);
}

/// Nothing but the idle look at `rustermd` depends on these.
#[test]
fn a_minute_after_the_last_work() {
    assert_eq!(AFTER, Duration::from_secs(60));
    assert_eq!(LOOK, Duration::from_secs(5));
}

/// The bits are those of `NSProcessInfo.h`.
#[test]
fn the_mac_and_the_display_may_still_go_to_sleep() {
    const NO_SYSTEM_SLEEP: u64 = 1 << 20;
    const NO_DISPLAY_SLEEP: u64 = 1 << 40;
    const USER_INITIATED: u64 = 0x00FF_FFFF | NO_SYSTEM_SLEEP;
    const LATENCY_CRITICAL: u64 = 0xFF_0000_0000;
    let options = awake::options().0;
    assert_eq!(options & NO_SYSTEM_SLEEP, 0);
    assert_eq!(options & NO_DISPLAY_SLEEP, 0);
    // Either one alone leaves the app held back.
    assert_eq!(
        options,
        USER_INITIATED & !NO_SYSTEM_SLEEP | LATENCY_CRITICAL
    );
}

#[test]
fn macos_takes_the_real_activity() {
    let mut activity = MacOs::default();
    assert!(!activity.is_held());
    for _ in 0..2 {
        activity.begin();
        assert!(activity.is_held());
        activity.end();
        assert!(!activity.is_held());
    }
}

#[test]
fn only_a_program_that_runs_and_says_so_is_at_work() {
    let tab = |status| {
        let mut tab = Session::new("~/a", None, Program::Claude, status);
        tab.live = Some(1);
        tab
    };
    let at_work = |tab: Session| {
        let other = Session::new("~/b", None, Program::Shell, Status::Idle);
        let first = Workspace::new("first", vec![other]);
        Rusterm::new(vec![first, Workspace::new("second", vec![tab])]).is_at_work()
    };
    assert!(at_work(tab(Status::Running)));
    for status in [Status::Waiting, Status::Idle, Status::Done, Status::Failed] {
        assert!(!at_work(tab(status)), "{status:?}");
    }
    let mut ended = tab(Status::Running);
    ended.exit = Some(ExitStatus::Code(0));
    assert!(!at_work(ended));
    let mut not_started = tab(Status::Running);
    not_started.live = None;
    assert!(!at_work(not_started));
    // The status of the last run, until the program has said something.
    let mut restored = tab(Status::Running);
    restored.restored_status_pending = true;
    assert!(!at_work(restored));
    // It has this status until it ends, also while it waits for a password or
    // for the browser of a sign-in.
    let mut interactive = tab(Status::Running);
    interactive.tty_parent = Some(7);
    assert!(!at_work(interactive));
}

#[test]
fn a_program_of_another_profile_is_at_work_too() {
    let mut rusterm = Rusterm::new(vec![Workspace::new("first", Vec::new())]);
    let mut other = ProfileState::default();
    let mut tab = Session::new("~/a", None, Program::Claude, Status::Running);
    tab.live = Some(1);
    other.workspaces = vec![Workspace::new("other", vec![tab])];
    assert!(!rusterm.is_at_work());
    rusterm.profiles.push(other);
    assert!(rusterm.is_at_work());
}

/// The command that brought it has its answer already.
#[test]
fn a_text_that_waits_for_claude_is_work() {
    let mut tab = Session::new("~/a", None, Program::Claude, Status::Idle);
    tab.live = Some(1);
    let mut rusterm = Rusterm::new(vec![Workspace::new("first", vec![tab])]);
    assert!(!rusterm.is_at_work());
    super::held_text::tests::hold_three(&mut rusterm);
    assert!(rusterm.is_at_work());
}
