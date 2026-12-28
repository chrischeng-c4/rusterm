//! The window draws only when something visible has changed (#234).
//!
//! The harness draws once for each wake. The real host draws once for all the
//! wakes in one frame time, so its frames are at most these.

mod support;

use std::time::{Duration, Instant};

use base64::Engine;
use rusterm::daemon_client::DaemonClient;
use rusterm::redraws::{counts, Counts};
use support::slow_app::{command, empty_home, grid, wait, App};
use support::{Scratch, PATIENCE};

fn open(tag: &str) -> App {
    empty_home();
    App::open(tag)
}

/// What the window did in some time.
#[derive(Debug, Default)]
struct Seen {
    wakes: usize,
    /// Wakes after which the window looks exactly as before.
    same: usize,
}

/// Serves the window for `span`.
fn watch(app: &mut App, span: Duration) -> Seen {
    let (end, mut seen) = (Instant::now() + span, Seen::default());
    let mut before = app.harness.frame().clone();
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return seen;
        }
        if app.harness.take_wake(left) {
            seen.wakes += 1;
            let after = app.harness.frame();
            if *after == before {
                seen.same += 1;
            } else {
                before = after.clone();
            }
        }
    }
}

fn since(before: &Counts) -> String {
    let now = counts();
    let mut line = format!("frames {}", now.frames - before.frames);
    for (source, count) in &now.values {
        let new = count - before.values.get(source).copied().unwrap_or(0);
        if new > 0 {
            line += &format!(", {source} {new}");
        }
    }
    line
}

/// Types `line` of a running number into each of `tabs` 20 times in a second,
/// for 2 s. A line that starts with `!` is printed as it is.
fn busy(app: &mut App, tabs: &[u64], line: fn(usize) -> String) -> (Seen, String) {
    const SPAN: Duration = Duration::from_secs(2);
    let before = counts();
    let client = DaemonClient::connect(&app.daemon.direct).expect("connect");
    let tabs = tabs.to_vec();
    let writer = std::thread::spawn(move || {
        let end = Instant::now() + SPAN;
        for n in 0.. {
            if Instant::now() >= end {
                return n;
            }
            for &id in &tabs {
                let line = format!("{}\r", line(n));
                client.write_user(id, line.as_bytes()).expect("write");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        0
    });
    let seen = watch(app, SPAN + Duration::from_millis(300));
    let lines = writer.join().expect("writer");
    (
        seen,
        format!("{lines} lines for each tab; {}", since(&before)),
    )
}

fn plain(n: usize) -> String {
    n.to_string()
}

/// The same text each time, so a full screen looks the same after it.
fn same(_: usize) -> String {
    "!same".to_owned()
}

/// A report whose state stays, and whose progress changes.
fn progress(n: usize) -> String {
    format!(
        "!\x1b]7501;state=working:app=claude-code:progress={}\x07",
        n % 100
    )
}

/// The numbers of the issue. Run it by name, with `--ignored --nocapture`.
#[test]
#[ignore = "prints numbers, checks nothing"]
fn numbers() {
    let mut app = open("numbers");
    app.settle();
    let before = counts();
    let seen = watch(&mut app, Duration::from_secs(4));
    println!("quiet, 4 s: {seen:?}; {}", since(&before));
    let show = |app: &mut App, what: &str, tabs: &[u64], line| {
        let (seen, line) = busy(app, tabs, line);
        println!("{what}: {seen:?}; {line}");
        app.settle();
    };
    show(&mut app, "shown, other output", &[0], plain);
    show(&mut app, "shown, same output", &[0], same);
    show(&mut app, "shown, reports", &[0], progress);
    for _ in 0..8 {
        command(&mut app.harness, "t", false);
        app.settle();
    }
    let hidden = [0, 1, 2, 3, 4, 5, 6, 7];
    show(&mut app, "8 hidden, output", &hidden, plain);
    show(&mut app, "8 hidden, reports", &hidden, progress);
    let before = counts();
    app.daemon.cut_subscriptions();
    let seen = watch(&mut app, Duration::from_secs(2));
    println!("subscription again, 9 tabs: {seen:?}; {}", since(&before));
}

/// Lets the start pass, with the first look at the Claude of each tab, which
/// wakes the window once some time after the tab is there.
fn rest(app: &mut App) {
    app.harness.settle(Duration::from_millis(1300), PATIENCE);
}

/// The frames since `before` that nothing but a tab can have asked for.
fn frames_for_tabs(before: &Counts) -> u64 {
    let now = counts();
    let metrics = |counts: &Counts| counts.values.get("system metrics").copied().unwrap_or(0);
    (now.frames - before.frames).saturating_sub(metrics(&now) - metrics(before))
}

/// The values of tabs that reached the window since `before`.
fn tabs_heard(before: &Counts) -> u64 {
    let count = |counts: &Counts, source| counts.values.get(source).copied().unwrap_or(0);
    let now = counts();
    ["shown tab", "hidden tab"]
        .iter()
        .map(|source| count(&now, source) - count(before, source))
        .sum()
}

fn b64(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text)
}

/// Has a tab report, past the window. The state is `working` or `blocked`.
fn report(app: &App, id: u64, state: &str, title: &str, progress: u8) {
    let line = format!(
        "!\x1b]7501;state={state}:app=claude-code:title={}:progress={progress}\x07\r",
        b64(title)
    );
    app.direct.write_user(id, line.as_bytes()).expect("write");
    let end = Instant::now() + PATIENCE;
    let known = || {
        let tabs = app.direct.status().expect("status").sessions;
        let tab = tabs.into_iter().find(|tab| tab.id == id).expect("the tab");
        tab.status.and_then(|status| status.title)
    };
    while known().as_deref() != Some(title) {
        assert!(Instant::now() < end, "no report {title}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Waits until the window has read what `rustermd` knows now of the hidden tab
/// `id`. The window is not served meanwhile, so it takes nothing of it. One
/// reader asks for the hidden tabs, and asks again only when it has kept the
/// answer before: its second question shows that the first was answered.
fn is_read(app: &App, id: u64) {
    let asked = || app.daemon.asked("program_status", Some(id));
    let (first, end) = (asked(), Instant::now() + PATIENCE);
    while asked() < first + 2 {
        assert!(Instant::now() < end, "the tab {id} is not read");
        // The output of a hidden tab is not told, so the test says that
        // something changed. The answer is the same as before.
        app.daemon
            .push(&serde_json::json!({"event": "wake", "session_id": id}));
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Two tabs. The first is hidden, and has reported that it works.
fn hidden_that_works(tag: &str) -> App {
    let mut app = open(tag);
    app.harness.resize(1280., 800.);
    app.second_tab();
    report(&app, 0, "working", "first", 1);
    rest(&mut app);
    // The values that wait now have been taken.
    watch(&mut app, AGE + Duration::from_millis(300));
    app
}

/// The most that a value waits which the window does not show.
const AGE: Duration = Duration::from_secs(5);
const SOON: Duration = Duration::from_millis(700);

/// Longer than one period of the looks at the processes of the tabs.
const PASSES: Duration = Duration::from_secs(8);

/// The looks at the processes of a tab find nothing new in a shell, also the
/// first one of each kind, which can come seconds after the tab.
#[test]
fn tabs_in_which_nothing_happens_give_no_news() {
    let mut app = open("nothing");
    rest(&mut app);
    let before = counts();
    watch(&mut app, PASSES);
    assert_eq!(tabs_heard(&before), 0, "{}", since(&before));
}

#[test]
fn an_answer_that_equals_the_last_one_gives_no_frame() {
    let mut app = open("equal");
    app.second_tab();
    rest(&mut app);
    let states = app.daemon.asked("program_status", None);
    let before = counts();
    // The window subscribes again, and reads every tab again.
    app.daemon.cut_subscriptions();
    watch(&mut app, Duration::from_millis(1500));
    assert!(app.daemon.asked("program_status", None) >= states + 2);
    assert_eq!(tabs_heard(&before), 0, "{}", since(&before));
}

/// `rustermd` tells of the output at once, and of a report that follows
/// another one within 100 ms later. The window has read both by then, or reads
/// them together.
#[test]
fn a_line_of_output_with_its_report_gives_one_frame() {
    let mut app = open("one");
    rest(&mut app);
    for n in 1..=5 {
        let before = counts();
        report(&app, 0, "working", &format!("one-{n}"), n);
        watch(&mut app, Duration::from_millis(40));
        report(&app, 0, "working", &format!("two-{n}"), n);
        wait(&mut app.harness, "a report", |_| tabs_heard(&before) > 0);
        watch(&mut app, Duration::from_millis(400));
        // One is right too: both lines can come with one answer.
        let heard = tabs_heard(&before);
        assert!((1..=2).contains(&heard), "{n}: {}", since(&before));
        app.print(0, &format!("end-{n}"));
        wait(&mut app.harness, "the last line", |h| {
            grid(h, 0).contains(&format!("got-end-{n}"))
        });
        app.settle();
    }
}

#[test]
fn each_output_of_the_shown_tab_is_drawn() {
    let mut app = open("drawn");
    rest(&mut app);
    for n in 1..=5 {
        let before = counts();
        app.print(0, &format!("line-{n}"));
        wait(&mut app.harness, "the line", |h| {
            grid(h, 0).contains(&format!("got-line-{n}"))
        });
        app.settle();
        assert_eq!(tabs_heard(&before), 1, "{n}: {}", since(&before));
    }
}

#[test]
fn a_report_that_a_hidden_tab_does_not_show_waits_and_then_comes_with_the_others() {
    let mut app = hidden_that_works("waits");
    let before = counts();
    for n in 1..=5 {
        report(&app, 0, "working", &format!("title-{n}"), 10 * n);
        watch(&mut app, Duration::from_millis(150));
    }
    // The values may come along with a frame of the system metrics.
    assert_eq!(frames_for_tabs(&before), 0, "{}", since(&before));
    // Who asks gets the newest, whatever the window has heard.
    is_read(&app, 0);
    let tab = app.call("tab.status", serde_json::json!({"session_id": 0}));
    assert_eq!(tab["task_summary"], "title-5");
    // The question had a frame of its own.
    let asked = counts();
    // Not longer than the limit, and once for all of them.
    watch(&mut app, AGE);
    assert!(tabs_heard(&before) >= 1, "{}", since(&before));
    assert!(frames_for_tabs(&asked) <= 1, "{}", since(&asked));
}

#[test]
fn a_new_state_of_a_hidden_tab_is_shown_at_once_also_with_a_new_title() {
    let mut app = hidden_that_works("state");
    report(&app, 0, "working", "waits", 20);
    let before = counts();
    report(&app, 0, "blocked", "asks", 30);
    let start = Instant::now();
    let (end, old) = (start + SOON, app.harness.frame().clone());
    while tabs_heard(&before) == 0 || *app.harness.frame() == old {
        assert!(Instant::now() < end, "not at once: {}", since(&before));
        app.harness.take_wake(Duration::from_millis(20));
    }
}

#[test]
fn a_tab_that_is_shown_again_has_its_newest_report_at_once() {
    let mut app = hidden_that_works("again");
    let runtime = app.harness.runtime_mut();
    runtime.activate("inspector-toggle-btn").expect("a press");
    app.harness.draw();
    report(&app, 0, "working", "newest", 77);
    watch(&mut app, Duration::from_millis(200));
    command(&mut app.harness, "[", true);
    let end = Instant::now() + SOON;
    let shown = |app: &App| {
        let nodes = app.harness.runtime().snapshot().dom.nodes;
        nodes
            .iter()
            .any(|node| format!("{node:?}").contains("newest"))
    };
    while !shown(&app) {
        assert!(
            Instant::now() < end,
            "the report before the newest is shown"
        );
        app.harness.take_wake(Duration::from_millis(20));
    }
}

#[test]
fn a_quit_saves_the_newest_report_of_a_hidden_tab() {
    let mut app = hidden_that_works("quit");
    // `rustermd` is slow to answer, so a late reader is always tested.
    app.daemon
        .hold(&["program_status"], Duration::from_millis(300));
    let before = counts();
    report(&app, 0, "working", "last", 90);
    // The reader has it, and the window has not heard of it.
    is_read(&app, 0);
    assert_eq!(tabs_heard(&before), 0, "{}", since(&before));
    app.daemon
        .hold(&["save_layout"], Duration::from_millis(300));
    let runtime = app.harness.runtime_mut();
    assert!(!runtime.request_close().expect("a question"));
    app.harness.draw();
    let runtime = app.harness.runtime_mut();
    runtime.activate("quit-detach").expect("a press");
    // The window is not served any more, so only the quit can have taken the
    // report. The app ends now, so the layout has to be there already.
    let layout = app.direct.status().expect("status").layout;
    let saved = format!("{:?}", layout.expect("a layout").snapshot);
    assert!(saved.contains("\"last\""), "{saved}");
}

/// The look at the Claude session of a tab hung on the wakes of the window.
#[test]
fn an_answer_that_wakes_nobody_still_asks_for_a_look_at_the_claude_sessions() {
    let mut app = hidden_that_works("look");
    let (looks, before) = (app.daemon.asked("status", None), counts());
    app.daemon.cut_subscriptions();
    // A look that comes less than 5 s after the last one is made then.
    watch(&mut app, AGE + Duration::from_secs(1));
    assert_eq!(tabs_heard(&before), 0, "{}", since(&before));
    assert!(app.daemon.asked("status", None) > looks);
}

#[test]
fn output_of_a_hidden_tab_gives_no_frame() {
    let mut app = hidden_that_works("output");
    let before = counts();
    for n in 1..=5 {
        app.print(0, &format!("line-{n}"));
        watch(&mut app, Duration::from_millis(100));
    }
    watch(&mut app, Duration::from_millis(500));
    assert_eq!(tabs_heard(&before), 0, "{}", since(&before));
    assert_eq!(frames_for_tabs(&before), 0, "{}", since(&before));
}

/// Goes from one repository to another and out of it, and then says nothing.
fn the_branch_follows(tag: &str, hidden: bool) {
    let scratch = Scratch::new(tag);
    let repo = |name: &str| {
        let folder = scratch.folder(name);
        std::fs::create_dir(folder.join(".git")).expect("a repository");
        let head = format!("ref: refs/heads/branch-{name}\n");
        std::fs::write(folder.join(".git/HEAD"), head).expect("a branch");
        folder
    };
    let stops = [
        (repo("one"), Some("branch-one")),
        (repo("two"), Some("branch-two")),
        (scratch.folder("plain"), None),
    ];
    let mut app = open(tag);
    app.harness.resize(1280., 800.);
    if hidden {
        app.second_tab();
    }
    rest(&mut app);
    for (folder, branch) in &stops {
        let line = format!("{}\r", folder.display());
        app.direct.write_user(0, line.as_bytes()).expect("write");
        let end = Instant::now() + PATIENCE;
        loop {
            watch(&mut app, Duration::from_millis(100));
            let tab = app.call("tab.status", serde_json::json!({"session_id": 0}));
            if tab["path"] == folder.to_str().unwrap() && tab["branch"].as_str() == *branch {
                break;
            }
            assert!(Instant::now() < end, "{folder:?}, {branch:?}: {tab}");
        }
        if hidden {
            command(&mut app.harness, "[", true);
            watch(&mut app, Duration::from_millis(300));
        }
        let nodes = app.harness.runtime().snapshot().dom.nodes;
        // The paths on the screen have `branch-shown` or `branch-hidden`, and
        // not the name of a branch.
        let view = format!("{nodes:?}");
        for name in ["branch-one", "branch-two"] {
            assert_eq!(
                view.contains(name),
                *branch == Some(name),
                "{name} at {folder:?}"
            );
        }
        if hidden {
            command(&mut app.harness, "]", true);
            app.settle();
        }
    }
}

#[test]
fn a_shown_tab_that_goes_to_another_repository_shows_its_branch() {
    the_branch_follows("branch-shown", false);
}

#[test]
fn a_hidden_tab_that_goes_to_another_repository_has_its_branch() {
    the_branch_follows("branch-hidden", true);
}
