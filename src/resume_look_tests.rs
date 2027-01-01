//! The conversation of a tab while the disk is late (#298). A stand-in for the
//! disk keeps the questions until the test lets it answer. Every folder and
//! process is made up.

use std::cell::RefCell;
use std::rc::Rc;

use super::*;
use crate::claude_scan::{Pass, ScanOutcome};
use crate::claude_session::{for_process_tree_in, set_test_sessions_dir, ClaudeSessionInfo};
use crate::profiles::{AuthSource, Binding, DEFAULT};
use crate::resume_guard::tests::{after, both, first, ids, open, rusterm, tab, Home, Ids, PROFILE};
use crate::resume_guard::transcripts_read_by_this_thread as reads;
use crate::resume_notice::State;
use crate::resume_once::{Found, Pending};
use crate::stop_check::{checked, Ask, Check, Seen, Stop};
use crate::terminal::{ExitStatus, ProgramStatus};
use crate::{reopen_closed_tab_now, ClosedTab, Session, Shared, Status};

/// A disk that answers when the test says so.
struct Disk {
    asked: Rc<RefCell<Vec<Question>>>,
    /// The ids of every question that ever came.
    all: Rc<RefCell<Vec<Vec<String>>>>,
    answers: Arc<Mailbox>,
}

impl Disk {
    fn under(shown: &mut Rusterm) -> Self {
        let disk = Self {
            asked: Rc::default(),
            all: Rc::default(),
            answers: Arc::default(),
        };
        let (asked, all) = (Rc::clone(&disk.asked), Rc::clone(&disk.all));
        shown.looks.desk = Some(Desk {
            ask: Box::new(move |question| {
                let mut ids = question.ids.clone();
                ids.sort();
                all.borrow_mut().push(ids);
                asked.borrow_mut().push(question);
            }),
            forget: Box::new(|_| {}),
            answers: Arc::clone(&disk.answers),
        });
        disk
    }

    fn waiting(&self) -> usize {
        self.asked.borrow().len()
    }

    fn questions(&self) -> usize {
        self.all.borrow().len()
    }

    /// Answers the question at `at`, which is read on another thread.
    fn answer(&self, at: usize) {
        let question = self.asked.borrow_mut().remove(at);
        let answers = Arc::clone(&self.answers);
        std::thread::spawn(move || {
            answers.put(Answer {
                number: question.number,
                chains: question.read(),
            });
        })
        .join()
        .unwrap();
    }

    /// Answers until the window asks nothing more.
    fn catch_up(&self, shown: &mut Rusterm) {
        while self.waiting() > 0 {
            self.answer(0);
            shown.take_answers();
        }
    }
}

fn info(id: &str, resumed: Option<&str>) -> ClaudeSessionInfo {
    ClaudeSessionInfo {
        id: id.to_owned(),
        name: Some(format!("name-{id}")),
        resumed: resumed.map(str::to_owned),
        derived: false,
        auto: false,
        inner: false,
    }
}

fn report(app: Option<&str>) -> ProgramStatus {
    ProgramStatus {
        state: crate::terminal::State::Working,
        app: app.map(str::to_owned),
        kind: None,
        title: Some("a title".to_owned()),
        message: None,
        progress: Some(40),
        subtasks: 0,
        job: None,
    }
}

fn binding(profile: &str) -> Binding {
    Binding {
        profile_id: profile.to_owned(),
        auth_source: AuthSource::Native,
    }
}

/// What happens in the shell of a tab.
#[derive(Clone, Debug)]
enum Happens {
    Claude(&'static str, Option<&'static str>),
    /// Plain output, and no Claude.
    Shell,
    /// No Claude is seen, and a program reports: Claude Code or another one.
    Reports(bool),
    Exit,
    /// The Claude is seen while the window keeps the ids.
    Kept(&'static str),
    SignedIn,
}

use Happens::{Claude, Exit, Kept, Reports, Shell, SignedIn};

fn happens(shown: &mut Rusterm, event: &Happens) {
    let see = |shown: &mut Rusterm, exit, report: Option<&ProgramStatus>, claude, keep| {
        let claude: Option<ClaudeSessionInfo> = claude;
        // As a wake does it.
        if shown.is_outdated(1, exit, report, claude.as_ref()) {
            shown.session_changed(1, exit, report, claude.as_ref(), keep);
        }
    };
    match event {
        Claude(id, resumed) => see(shown, None, None, Some(info(id, *resumed)), false),
        Shell => see(shown, None, None, None, false),
        Reports(claude) => {
            let report = report(Some(if *claude { "claude-code" } else { "codex" }));
            see(shown, None, Some(&report), None, false);
        }
        Exit => see(shown, Some(ExitStatus::Code(0)), None, None, false),
        Kept(id) => see(shown, None, None, Some(info(id, None)), true),
        SignedIn => shown.signed_in_answer(shown.profile.id.clone(), true),
    }
}

/// One tab with a shell.
fn with_shell(own: Option<&str>, waiting: Option<&str>) -> Session {
    let mut tab = tab(own, waiting);
    tab.live = Some(1);
    tab
}

fn window_of(own: Option<&str>, waiting: Option<&str>) -> Rusterm {
    rusterm(vec![with_shell(own, waiting)])
}

fn tab_id(shown: &Rusterm) -> String {
    first(shown).tab_id.clone()
}

/// x went on in y, and own in z.
fn chains(home: &Home) {
    home.moved("x", "y");
    home.moved("own", "z");
    for id in ["y", "z", "new", "other"] {
        home.said(id);
    }
}

// ----- the window does not wait ---------------------------------------------------

#[test]
fn a_wake_with_a_late_disk_does_not_stop_the_window() {
    let home = Home::new();
    chains(&home);
    let mut shown = window_of(Some("own"), Some("x"));
    let id = tab_id(&shown);
    shown.note(&id, "x", State::Elsewhere, &binding(DEFAULT));
    let disk = Disk::under(&mut shown);
    let before = reads();
    let seen = info("y", None);
    let working = report(Some("claude-code"));
    assert!(shown.is_outdated(1, None, Some(&working), Some(&seen)));
    shown.session_changed(1, None, Some(&working), Some(&seen), false);
    assert_eq!(reads(), before, "the window has read the disk");
    // The state of the tab goes on, and what belongs to the conversation waits.
    let now = first(&shown);
    assert_eq!((now.status, now.progress), (Status::Running, Some(40)));
    assert_eq!(now.task_title.as_deref(), Some("a title"));
    assert_eq!(ids(now), both(Some("own"), Some("x")));
    assert_eq!(now.session_name.as_deref(), Some("Build room"));
    assert!(shown.notice(&id).is_some());
    assert!(shown.has_open_looks());
    // Then they change in one step.
    disk.answer(0);
    assert_eq!(shown.take_answers(), [1]);
    assert_eq!(ids(first(&shown)), both(Some("y"), Some("own")));
    assert_eq!(first(&shown).session_name.as_deref(), Some("name-y"));
    assert!(shown.notice(&id).is_none());
    assert!(!shown.has_open_looks());
    assert_eq!(reads(), before, "the window has read the disk");
}

#[test]
fn a_new_conversation_is_looked_for_once() {
    let home = Home::new();
    chains(&home);
    let mut shown = window_of(Some("own"), Some("x"));
    let disk = Disk::under(&mut shown);
    for _ in 0..5 {
        happens(&mut shown, &Claude("new", None));
    }
    // Nothing is new, so the window is not drawn for it either.
    assert!(!shown.is_outdated(1, None, None, Some(&info("new", None))));
    assert_eq!(*disk.all.borrow(), [["own", "x"]]);
    disk.catch_up(&mut shown);
    for _ in 0..5 {
        happens(&mut shown, &Claude("new", None));
    }
    assert_eq!(disk.questions(), 1);
    happens(&mut shown, &Claude("other", None));
    disk.catch_up(&mut shown);
    assert_eq!(disk.questions(), 2);
    // Also while the window keeps the ids, when nothing is decided.
    // Only the sign-in of the profile can need it.
    let mut shown = window_of(Some("own"), Some("x"));
    shown.profile.id = PROFILE.to_owned();
    let disk = Disk::under(&mut shown);
    for _ in 0..5 {
        happens(&mut shown, &Kept("new"));
        disk.catch_up(&mut shown);
    }
    assert_eq!(disk.questions(), 1);
    assert_eq!(ids(first(&shown)), both(Some("own"), Some("x")));
}

#[test]
fn what_needs_no_transcript_is_decided_at_once() {
    let home = Home::new();
    chains(&home);
    for (own, waiting, seen, resumed, want) in [
        // It waits for nothing.
        (Some("own"), None, "new", None, both(Some("new"), None)),
        (None, None, "new", None, both(Some("new"), None)),
        // It is the one it waits for, or its process says so.
        (None, Some("x"), "x", None, both(Some("x"), None)),
        (None, Some("x"), "new", Some("x"), both(Some("new"), None)),
        // Its own one goes on.
        (
            Some("own"),
            Some("x"),
            "own",
            None,
            both(Some("own"), Some("x")),
        ),
    ] {
        let mut shown = window_of(own, waiting);
        let disk = Disk::under(&mut shown);
        happens(&mut shown, &Claude(seen, resumed));
        assert_eq!(disk.questions(), 0, "{own:?} {waiting:?} {seen}");
        assert_eq!(ids(first(&shown)), want, "{own:?} {waiting:?} {seen}");
    }
}

// ----- the ids come out as with a quick disk ----------------------------------------

/// Everything that depends on what is decided.
fn outcome(shown: &Rusterm) -> String {
    let tab = first(shown);
    let notice = shown.notices.contains_key(&tab.tab_id);
    format!(
        "{:?} {:?} {:?} {:?} {:?} {} {:?} {:?} {notice}",
        ids(tab),
        tab.taken_up_early,
        tab.counted_resume,
        tab.session_name,
        tab.former_name,
        tab.resume_pending,
        tab.status,
        tab.program,
    )
}

struct Numbers(u64);

impl Numbers {
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % end as u64).unwrap()
    }

    fn one<T: Clone>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())].clone()
    }
}

fn any_event(numbers: &mut Numbers) -> Happens {
    const IDS: [&str; 6] = ["own", "x", "y", "z", "new", "other"];
    match numbers.below(12) {
        0 => Shell,
        1 => Reports(true),
        2 => Reports(false),
        3 => Exit,
        4 => Kept(numbers.one(&IDS)),
        5 => SignedIn,
        _ => Claude(
            numbers.one(&IDS),
            numbers.one(&[None, None, Some("x"), Some("own"), Some("y")]),
        ),
    }
}

/// A tab, a profile and perhaps a notice, the same for the same number.
fn any_window(seed: u64) -> Rusterm {
    let mut numbers = Numbers(seed * 2 + 1);
    let own = numbers.one(&[None, Some("own"), Some("own"), Some("x")]);
    let waiting = numbers.one(&[None, Some("x"), Some("x"), Some("own")]);
    let mut shown = window_of(own, waiting);
    shown.workspaces[0].sessions[0].tab_id = "tab".to_owned();
    shown.workspaces[0].sessions[0].resume_pending = own.is_some() && numbers.below(2) == 0;
    if numbers.below(2) == 0 {
        shown.profile.id = PROFILE.to_owned();
    }
    if let Some(waiting) = waiting.filter(|_| numbers.below(2) == 0) {
        shown.note("tab", waiting, State::Elsewhere, &binding(DEFAULT));
    }
    shown
}

/// Many quick changes in one tab, with answers that come late and in any
/// order: whenever nothing is open, the tab is as with a quick disk.
#[test]
fn many_quick_changes_come_out_as_with_a_quick_disk() {
    let home = Home::new();
    chains(&home);
    let mut late = 0;
    for seed in 1..400 {
        let mut numbers = Numbers(seed * 7919);
        let events: Vec<Happens> = (0..12).map(|_| any_event(&mut numbers)).collect();
        let (mut quick, mut slow) = (any_window(seed), any_window(seed));
        let disk = Disk::under(&mut slow);
        for (n, event) in events.iter().enumerate() {
            happens(&mut quick, event);
            happens(&mut slow, event);
            while disk.waiting() > 0 && numbers.below(3) == 0 {
                disk.answer(numbers.below(disk.waiting()));
                slow.take_answers();
            }
            late += usize::from(slow.waiting_changes("tab") > 1);
            if !slow.has_open_looks() {
                let seen = &events[..=n];
                assert_eq!(outcome(&slow), outcome(&quick), "{seed}: {seen:?}");
            }
        }
        disk.catch_up(&mut slow);
        assert_eq!(outcome(&slow), outcome(&quick), "{seed}: {events:?}");
    }
    // Else the test has shown nothing.
    assert!(late > 300, "{late}");
}

/// The first of them is not in the tab any more when its answer comes. It
/// still says that x was taken up, so own waits.
#[test]
fn a_change_that_is_over_still_counts() {
    let home = Home::new();
    chains(&home);
    for last_first in [false, true] {
        let mut shown = window_of(Some("own"), Some("x"));
        let disk = Disk::under(&mut shown);
        happens(&mut shown, &Claude("y", None));
        happens(&mut shown, &Claude("new", None));
        assert_eq!(ids(first(&shown)), both(Some("own"), Some("x")));
        if last_first {
            disk.answer(1);
            assert!(shown.take_answers().is_empty());
            assert_eq!(ids(first(&shown)), both(Some("own"), Some("x")));
        }
        disk.catch_up(&mut shown);
        assert_eq!(ids(first(&shown)), both(Some("new"), Some("own")));
    }
}

#[test]
fn a_claude_that_ended_meanwhile_costs_no_id() {
    let home = Home::new();
    chains(&home);
    for (end, profile, want) in [
        (Shell, DEFAULT, both(None, Some("own"))),
        (Exit, DEFAULT, both(None, Some("own"))),
        // Perhaps it only asked for the sign-in.
        (Shell, PROFILE, both(Some("own"), Some("x"))),
    ] {
        let mut shown = window_of(Some("own"), Some("x"));
        shown.profile.id = profile.to_owned();
        let disk = Disk::under(&mut shown);
        happens(&mut shown, &Claude("y", None));
        happens(&mut shown, &end);
        happens(&mut shown, &end);
        assert_eq!(ids(first(&shown)), both(Some("own"), Some("x")), "{end:?}");
        disk.catch_up(&mut shown);
        assert_eq!(ids(first(&shown)), want, "{end:?} {profile}");
    }
}

/// A conversation that came into the tab while the disk was late.
#[test]
fn an_id_that_was_not_asked_about_is_asked_about_then() {
    let home = Home::new();
    chains(&home);
    let mut shown = window_of(None, Some("other"));
    let disk = Disk::under(&mut shown);
    happens(&mut shown, &Claude("y", None));
    shown.workspaces[0].sessions[0].waiting_claude_session_id = Some("x".to_owned());
    disk.answer(0);
    shown.take_answers();
    assert_eq!(disk.waiting(), 1);
    disk.catch_up(&mut shown);
    assert_eq!(ids(first(&shown)), both(Some("y"), None));
}

// ----- a limit in length and in time ---------------------------------------------

#[test]
fn the_changes_of_a_tab_have_a_limit_when_the_disk_never_answers() {
    let home = Home::new();
    chains(&home);
    let mut shown = window_of(Some("own"), Some("x"));
    let id = tab_id(&shown);
    let disk = Disk::under(&mut shown);
    for n in 0..500 {
        let event = [
            Claude("new", None),
            Shell,
            Claude("other", None),
            Reports(true),
            Reports(false),
        ][n % 5]
            .clone();
        happens(&mut shown, &event);
        assert!(shown.waiting_changes(&id) <= MOST);
    }
    assert!(shown.waiting_changes(&id) > MOST / 2);
    // The one that it waits for is never forgotten for that.
    assert_eq!(
        first(&shown).waiting_claude_session_id.as_deref(),
        Some("x")
    );
    disk.catch_up(&mut shown);
    assert!(!shown.has_open_looks());
    assert_eq!(
        first(&shown).waiting_claude_session_id.as_deref(),
        Some("x")
    );
}

#[test]
fn a_change_does_not_wait_for_ever() {
    let home = Home::new();
    chains(&home);
    let mut shown = window_of(Some("own"), Some("x"));
    let disk = Disk::under(&mut shown);
    happens(&mut shown, &Claude("new", None));
    assert!(shown.give_up_late_looks(Instant::now()).is_empty());
    assert_eq!(ids(first(&shown)), both(Some("own"), Some("x")));
    let late = Instant::now() + LONGEST;
    assert_eq!(shown.give_up_late_looks(late), [1]);
    assert_eq!(ids(first(&shown)), both(Some("new"), Some("x")));
    assert!(!shown.has_open_looks());
    // An answer after that changes nothing.
    disk.answer(0);
    assert!(shown.take_answers().is_empty());
    assert_eq!(ids(first(&shown)), both(Some("new"), Some("x")));
}

/// The thread of the disk answers whatever happens to it.
#[test]
fn a_look_that_breaks_counts_as_one_that_found_nothing() {
    let home = Home::new();
    chains(&home);
    let (told, hears) = std::sync::mpsc::channel();
    let desk = Desk::reading(
        |question| {
            assert!(question.ids.contains(&"own".to_owned()), "a broken disk");
            question.read()
        },
        move || {
            let _ = told.send(());
        },
    );
    let mut shown = window_of(None, Some("x"));
    shown.looks.desk = Some(desk);
    happens(&mut shown, &Claude("y", None));
    let patience = Duration::from_secs(20);
    hears.recv_timeout(patience).expect("no answer");
    shown.take_answers();
    // As a transcript that cannot be read: nothing is forgotten.
    assert_eq!(ids(first(&shown)), both(Some("y"), Some("x")));
    // The next one is answered as ever.
    let mut other = window_of(Some("own"), Some("x"));
    other.looks.desk = shown.looks.desk.take();
    happens(&mut other, &Claude("y", None));
    hears.recv_timeout(patience).expect("no second answer");
    other.take_answers();
    assert_eq!(ids(first(&other)), both(Some("y"), Some("own")));
}

// ----- the state that is saved ------------------------------------------------------

fn saved_ids(shown: &Rusterm) -> Ids {
    let back = Rusterm::restored(&shown.saved(), |_| "~".to_owned());
    let tab = first(&back);
    ids(tab)
}

/// The Claude runs on, and the next window sees it again.
#[test]
fn a_restart_of_the_window_without_an_answer_decides_again() {
    let home = Home::new();
    chains(&home);
    let mut shown = window_of(Some("own"), Some("x"));
    let _disk = Disk::under(&mut shown);
    happens(&mut shown, &Claude("y", None));
    assert_eq!(saved_ids(&shown), both(Some("own"), Some("x")));
    let mut next = Rusterm::restored(&shown.saved(), |_| "~".to_owned());
    next.workspaces[0].sessions[0].live = Some(1);
    happens(&mut next, &Claude("y", None));
    assert_eq!(ids(first(&next)), both(Some("y"), Some("own")));
}

/// The tabs end, and the disk has not answered: what the user saw last is in
/// the file. With two ids nothing is lost.
#[test]
fn a_stop_without_an_answer_saves_the_conversation_that_was_seen() {
    let home = Home::new();
    chains(&home);
    for (own, waiting, seen, want) in [
        (None, "x", "y", both(Some("y"), Some("x"))),
        (None, "x", "new", both(Some("new"), Some("x"))),
        (Some("own"), "x", "x", both(Some("x"), Some("own"))),
        // Three, and the file has room for two: as today.
        (Some("own"), "x", "new", both(Some("new"), Some("x"))),
    ] {
        let mut shown = window_of(own, Some(waiting));
        let disk = Disk::under(&mut shown);
        happens(&mut shown, &Claude(seen, None));
        shown.tabs_end(true);
        assert_eq!(saved_ids(&shown), want, "{own:?} {seen}");
        // The window itself still waits, and the answer counts.
        assert!(shown.has_open_looks());
        assert_eq!(ids(first(&shown)), both(own, Some(waiting)));
        disk.catch_up(&mut shown);
        assert_eq!(saved_ids(&shown), ids(first(&shown)));
    }
    // The user goes back: the tabs stay, and so do their ids.
    let mut shown = window_of(Some("own"), Some("x"));
    let _disk = Disk::under(&mut shown);
    happens(&mut shown, &Claude("new", None));
    shown.tabs_end(true);
    shown.tabs_end(false);
    assert_eq!(saved_ids(&shown), both(Some("own"), Some("x")));
}

/// The one case that is worse than with an answer: x went on in y, so with the
/// answer own waits, and without it the tab forgets own. Decided on 2026-12-25
/// (#298). docs/restart-window.md names it.
#[test]
fn a_stop_without_an_answer_can_forget_the_first_of_three() {
    let home = Home::new();
    chains(&home);
    let mut shown = window_of(Some("own"), Some("x"));
    let disk = Disk::under(&mut shown);
    happens(&mut shown, &Claude("y", None));
    shown.tabs_end(true);
    assert_eq!(saved_ids(&shown), both(Some("y"), Some("x")));
    // Not when the answer comes before the state is written.
    disk.catch_up(&mut shown);
    assert_eq!(saved_ids(&shown), both(Some("y"), Some("own")));
}

/// Whether an id of the first tab depends on the sign-in of its profile.
fn wants_sign_in(shown: &Rusterm, seen: Option<&ClaudeSessionInfo>) -> bool {
    let question = Question {
        number: 0,
        places: Places::current(),
        profile: shown.profile.id.clone(),
        ids: first(shown)
            .waiting_claude_session_id
            .iter()
            .cloned()
            .collect(),
    };
    let (sight, chains) = (shown.sight(None, None, seen, true), question.read());
    let mut links = Links::of(&chains);
    decide(&mut first(shown).clone(), &sight, &mut links, None, &|_| {
        false
    })
    .wants_sign_in
}

/// The first answer can come before the user has signed in.
#[test]
fn the_sign_in_is_asked_again_while_the_taken_up_conversation_runs() {
    let home = Home::new();
    home.said("own");
    home.said("x");
    let mut shown = rusterm(vec![tab(Some("own"), Some("x"))]);
    shown.profile.id = PROFILE.to_owned();
    let seen = Some(info("x", Some("x")));
    assert!(wants_sign_in(&shown, seen.as_ref()));
    let mut shown = after(shown, false, seen.clone());
    shown.signed_in_answer(PROFILE.to_owned(), false);
    assert!(wants_sign_in(&shown, seen.as_ref()));
    assert!(!wants_sign_in(&shown, None));
    shown.signed_in_answer(PROFILE.to_owned(), true);
    assert!(!wants_sign_in(&shown, seen.as_ref()));
}

// ----- other ways to the ids of a tab ---------------------------------------------

/// The Claude that the shell `live` of the window shows. The shell is real, and
/// so is what watches it: it finds the same one, in a made-up folder.
fn runs(home: &Home, sessions: &Sessions, live: SessionId, claude: Option<ClaudeSessionInfo>) {
    let live = sessions.live(live).unwrap();
    let watched = home.root.join("watched/sessions");
    let pid = live.pid().unwrap();
    let file = watched.join(format!("{pid}.json"));
    match &claude {
        Some(info) => {
            let text = serde_json::json!({ "sessionId": info.id, "name": info.name });
            // In one step: a half written file is no conversation.
            let half = watched.join("half");
            std::fs::write(&half, text.to_string()).unwrap();
            std::fs::rename(half, file).unwrap();
        }
        None => drop(std::fs::remove_file(file)),
    }
    assert_eq!(for_process_tree_in(pid, &watched), claude);
    // Waits for a look that began before the file was there.
    live.folder();
    *live.claude_slot().lock().unwrap() = claude;
}

/// A window whose first tab has a shell, and the disk below it.
fn live_window(
    home: &Home,
    tabs: Vec<Session>,
) -> (
    weave_desktop::testing::Harness,
    Shared,
    Rc<Sessions>,
    SessionId,
    Disk,
) {
    let (harness, state, sessions) = open(rusterm(Vec::new()), Some("/var/empty".into()));
    let mut tabs = tabs;
    // What watches the shell takes its folder when the shell starts.
    let watched = home.root.join("watched/sessions");
    std::fs::create_dir_all(&watched).unwrap();
    set_test_sessions_dir(Some(watched));
    let started = sessions.start_in(&tabs[0].tab_id, None, Some("home"), true, &binding(DEFAULT));
    set_test_sessions_dir(None);
    let live = started.live.unwrap();
    tabs[0].live = Some(live);
    tabs[0].pinned = false;
    let mut disk = None;
    state.1.update(|h| {
        *h = rusterm(tabs);
        disk = Some(Disk::under(h));
    });
    (harness, state, sessions, live, disk.unwrap())
}

fn see(state: Shared, sessions: &Rc<Sessions>, live: SessionId) {
    crate::apply_claude(state, sessions, live);
}

fn close_first(state: Shared, sessions: &Rc<Sessions>) {
    crate::close_tab(state, &Some(Rc::clone(sessions)), Some(0))();
}

#[test]
fn a_tab_that_is_closed_meanwhile_keeps_its_ids_and_comes_back_with_them() {
    let home = Home::new();
    chains(&home);
    // The answer comes while it is closed, or after it came back.
    for closed in [true, false] {
        let tabs = vec![tab(Some("own"), Some("x")), tab(None, None)];
        let (_harness, state, sessions, live, disk) = live_window(&home, tabs);
        runs(&home, &sessions, live, Some(info("y", None)));
        see(state, &sessions, live);
        let before = reads();
        close_first(state, &sessions);
        let entry = |h: &Rusterm| ids(&h.closed_tabs[0].session);
        assert_eq!(state.0.with(entry), both(Some("own"), Some("x")));
        if closed {
            state.1.update(|h| disk.catch_up(h));
            assert_eq!(state.0.with(entry), both(Some("y"), Some("own")));
        }
        let back = reopen_closed_tab_now(state, &Some(sessions.clone())).unwrap();
        assert!(back.revived_live);
        state.1.update(|h| disk.catch_up(h));
        assert_eq!(reads(), before, "the window has read the disk");
        let back = state.0.with(|h| ids(&h.workspaces[0].sessions[back.index]));
        assert_eq!(back, both(Some("y"), Some("own")), "{closed}");
    }
}

/// The window had not seen the conversation before the close.
#[test]
fn a_conversation_that_the_close_finds_is_looked_for_too() {
    let home = Home::new();
    chains(&home);
    let tabs = vec![tab(Some("own"), Some("x")), tab(None, None)];
    let (_harness, state, sessions, live, disk) = live_window(&home, tabs);
    runs(&home, &sessions, live, Some(info("y", None)));
    close_first(state, &sessions);
    state.1.update(|h| disk.catch_up(h));
    let entry = state.0.with(|h| ids(&h.closed_tabs[0].session));
    assert_eq!(entry, both(Some("y"), Some("own")));
}

/// "Resume" in another tab: the conversation that a tab is about to have counts
/// as open, and the one that it is about to leave does not.
#[test]
fn a_press_in_another_tab_knows_the_conversation_that_was_seen() {
    let home = Home::new();
    chains(&home);
    let mut shown = rusterm(vec![with_shell(Some("own"), Some("x")), tab(None, None)]);
    let other = shown.workspaces[0].sessions[1].tab_id.clone();
    let disk = Disk::under(&mut shown);
    happens(&mut shown, &Claude("y", None));
    let open = |shown: &Rusterm| Vec::from_iter(shown.click(&other, "y").unwrap().open);
    assert_eq!(open(&shown), ["y"]);
    disk.catch_up(&mut shown);
    assert_eq!(open(&shown), ["y"]);
}

/// The list that offers conversations leaves out those of other tabs.
#[test]
fn a_conversation_that_was_seen_is_not_offered_in_another_tab() {
    let home = Home::new();
    chains(&home);
    let mut shown = rusterm(vec![with_shell(Some("own"), Some("x")), tab(None, None)]);
    let other = shown.workspaces[0].sessions[1].tab_id.clone();
    let _disk = Disk::under(&mut shown);
    happens(&mut shown, &Claude("y", None));
    let open = crate::start_claude::open_elsewhere(&shown, &other);
    assert_eq!(open, ["own", "x", "y"]);
}

/// A window in which nothing happens gets no wake, and the time of a change
/// would never be over.
#[test]
fn a_change_that_waits_wakes_the_window_until_it_is_decided() {
    let home = Home::new();
    chains(&home);
    for answers in [true, false] {
        let tabs = vec![tab(Some("own"), Some("x"))];
        let (_harness, state, sessions, live, disk) = live_window(&home, tabs);
        let asked = Rc::new(std::cell::Cell::new(0));
        let count = Rc::clone(&asked);
        state
            .1
            .update(|h| h.looks.clock = Some(Box::new(move || count.set(count.get() + 1))));
        runs(&home, &sessions, live, Some(info("y", None)));
        see(state, &sessions, live);
        assert!(asked.get() > 0, "nothing wakes the window");
        for _ in 0..3 {
            asked.set(0);
            woken(state, &sessions);
            assert!(asked.get() > 0, "nothing wakes the window again");
        }
        let want = if answers {
            disk.answer(0);
            both(Some("y"), Some("own"))
        } else {
            state.1.update(|h| {
                let tab = &mut h.workspaces[0].sessions[0];
                let change = tab.changes.list.front_mut().unwrap();
                change.since = change.since.checked_sub(LONGEST).unwrap();
            });
            both(Some("y"), Some("x"))
        };
        asked.set(0);
        woken(state, &sessions);
        assert_eq!(state.0.with(|h| ids(first(h))), want);
        assert_eq!(asked.get(), 0, "it is woken for nothing");
    }
}

#[test]
fn an_answer_ends_the_wait_for_it() {
    let mailbox = Arc::<Mailbox>::default();
    let from = Arc::clone(&mailbox);
    let begun = move || {
        std::thread::spawn(move || {
            from.put(Answer {
                number: 1,
                chains: Chains::default(),
            });
        });
    };
    *lock(&mailbox.begun) = Some(Box::new(begun));
    assert!(mailbox.wait(Instant::now() + Duration::from_secs(60)));
}

/// Its shell has ended, and the new one starts before the disk has answered:
/// what was seen in the old one says nothing about the new one.
#[test]
fn a_tab_that_gets_a_new_shell_meanwhile_keeps_the_conversation_that_was_seen() {
    let home = Home::new();
    chains(&home);
    let tabs = vec![tab(None, None)];
    let (_harness, state, sessions, _, disk) = live_window(&home, tabs);
    let mut gone = window_of(None, Some("x"));
    state.1.update(|h| {
        std::mem::swap(&mut gone.looks, &mut h.looks);
        happens(&mut gone, &Claude("y", None));
        std::mem::swap(&mut gone.looks, &mut h.looks);
        let mut session = gone.workspaces[0].sessions.remove(0);
        session.live = None;
        h.closed_tabs.push(ClosedTab {
            workspace_name: "home".to_owned(),
            workspace_folder: None,
            tab_index: 0,
            session,
            closed_at: Instant::now(),
        });
    });
    let back = reopen_closed_tab_now(state, &Some(sessions.clone())).unwrap();
    assert!(!back.revived_live);
    let tab = |h: &Rusterm| ids(&h.workspaces[0].sessions[back.index]);
    assert_eq!(state.0.with(tab), both(Some("y"), Some("x")));
    state.1.update(|h| disk.catch_up(h));
    assert_eq!(state.0.with(tab), both(Some("y"), Some("x")));
}

/// The check of a start answers while the conversation of the tab is open.
#[test]
fn the_answer_of_a_resume_waits_for_the_ids() {
    let home = Home::new();
    chains(&home);
    let tabs = vec![tab(None, Some("x")), tab(None, None)];
    let (_harness, state, sessions, live, disk) = live_window(&home, tabs);
    runs(&home, &sessions, live, Some(info("new", None)));
    see(state, &sessions, live);
    let wait = Pending {
        tab_id: state.0.with(tab_id),
        live,
        binding: binding(DEFAULT),
        places: home.places(),
        input_seq: 0,
        user_keys: 0,
        seen: None,
        look: crate::resume_once::Look::First {
            tab: Box::new(tab(None, Some("x"))),
            held: std::collections::HashSet::new(),
            gone: None,
            left: None,
        },
    };
    let found = Found::Kept("x".to_owned(), State::Elsewhere);
    state.1.update(|h| {
        h.resume_confirmed(vec![(wait, found)], &sessions);
        assert_eq!(ids(first(h)), both(None, Some("x")));
        disk.catch_up(h);
        h.go_on_after_looks(&sessions);
    });
    // Another Claude is in the tab: its id stays, and there is no notice.
    let now = state.0.with(|h| (ids(first(h)), h.notices.len()));
    assert_eq!(now, (both(Some("new"), Some("x")), 0));
}

/// The tab was in no list when that answer went on, as while it is reopened.
/// It does not stop what happens in the tab after that.
#[test]
fn an_answer_of_a_resume_that_is_gone_stops_nothing() {
    let home = Home::new();
    chains(&home);
    let tabs = vec![tab(Some("own"), Some("x")), tab(None, None)];
    let (_harness, state, sessions, live, disk) = live_window(&home, tabs);
    runs(&home, &sessions, live, Some(info("y", None)));
    see(state, &sessions, live);
    let id = state.0.with(tab_id);
    let told = Held::Found(Box::new((
        Pending {
            tab_id: id.clone(),
            live,
            binding: binding(DEFAULT),
            places: home.places(),
            input_seq: 0,
            user_keys: 0,
            seen: None,
            look: crate::resume_once::Look::First {
                tab: Box::new(tab(None, Some("x"))),
                held: std::collections::HashSet::new(),
                gone: None,
                left: None,
            },
        },
        Found::InUse,
    )));
    state.1.update(|h| {
        assert!(h.hold(&id, told).is_none());
        let mut tab = h.workspaces[0].sessions.remove(0);
        h.go_on_after_looks(&sessions);
        h.ask_afresh(&mut tab);
        h.workspaces[0].sessions.insert(0, tab);
        disk.catch_up(h);
        assert_eq!(h.waiting_changes(&id), 0);
        assert_eq!(ids(first(h)), both(Some("y"), Some("own")));
    });
}

/// The open tab has own only until the disk answers, so the closed one does
/// not give it up.
#[test]
fn a_closed_tab_keeps_what_another_one_is_about_to_leave() {
    let home = Home::new();
    chains(&home);
    let tabs = vec![tab(Some("own"), Some("x"))];
    let (_harness, state, sessions, live, disk) = live_window(&home, tabs);
    runs(&home, &sessions, live, Some(info("new", None)));
    see(state, &sessions, live);
    state.1.update(|h| {
        h.closed_tabs.push(ClosedTab {
            workspace_name: "home".to_owned(),
            workspace_folder: None,
            tab_index: 1,
            session: tab(Some("own"), None),
            closed_at: Instant::now(),
        });
    });
    let back = reopen_closed_tab_now(state, &Some(sessions.clone())).unwrap();
    state.1.update(|h| disk.catch_up(h));
    let of = |at: usize| state.0.with(|h| ids(&h.workspaces[0].sessions[at]));
    assert_eq!(of(back.index), both(Some("own"), None));
    assert_eq!(of(1 - back.index), both(Some("new"), Some("x")));
}

/// Another tab keeps its id until this one has it.
#[test]
fn no_tab_loses_a_conversation_before_the_other_one_has_it() {
    let home = Home::new();
    chains(&home);
    let mut other = tab(Some("new"), None);
    other.live = Some(77);
    let tabs = vec![tab(Some("own"), Some("x")), other];
    let (_harness, state, sessions, live, disk) = live_window(&home, tabs);
    runs(&home, &sessions, live, Some(info("new", None)));
    see(state, &sessions, live);
    let second = |h: &Rusterm| ids(&h.workspaces[0].sessions[1]);
    crate::stop_check::settle(state, &sessions, live);
    assert_eq!(state.0.with(second), both(Some("new"), None));
    disk.answer(0);
    looked(state, &sessions);
    assert_eq!(
        state.0.with(|h| ids(first(h))),
        both(Some("new"), Some("x"))
    );
    assert_eq!(state.0.with(second), both(None, None));
    // And what is open in the other one is decided there.
    let mut shown = rusterm(vec![with_shell(Some("own"), Some("x")), tab(None, None)]);
    let _disk = Disk::under(&mut shown);
    happens(&mut shown, &Claude("y", None));
    shown.claim_claude(2, "own", &|_| Seen::Runs(Some(info("y", None))));
    assert_eq!(ids(first(&shown)), both(Some("own"), Some("x")));
}

// ----- a stop and a quit --------------------------------------------------------------

fn stopping(state: Shared, stop: Stop) {
    state.1.update(|h| {
        let mut ask = Ask::new(stop);
        ask.check = Check::Checking;
        ask.then = Some(Check::Clean);
        ask.seq = 7;
        h.restart_ask = Some(ask);
    });
}

fn done() -> ScanOutcome {
    ScanOutcome::Done(Pass::default())
}

#[test]
fn stop_all_waits_for_the_disk_and_then_goes_on() {
    let home = Home::new();
    chains(&home);
    let tabs = vec![tab(Some("own"), Some("x"))];
    let (_harness, state, sessions, live, disk) = live_window(&home, tabs);
    runs(&home, &sessions, live, Some(info("y", None)));
    see(state, &sessions, live);
    stopping(state, Stop::Quit);
    checked(state, &sessions, 7, done());
    assert!(!state.0.with(|h| h.quit_confirmed), "it did not wait");
    let ask = state.0.with(|h| h.restart_ask.clone()).unwrap();
    assert_eq!(ask.check, Check::Checking);
    disk.answer(0);
    looked(state, &sessions);
    assert!(state.0.with(|h| h.quit_confirmed));
    assert_eq!(state.0.with(saved_ids), both(Some("y"), Some("own")));
}

/// The time of the look is over. The window says what it says of a look that
/// failed, and the user goes on all the same.
#[test]
fn stop_all_says_so_when_the_disk_does_not_answer() {
    let home = Home::new();
    chains(&home);
    let tabs = vec![tab(Some("own"), Some("x"))];
    let (_harness, state, sessions, live, disk) = live_window(&home, tabs);
    runs(&home, &sessions, live, Some(info("new", None)));
    see(state, &sessions, live);
    stopping(state, Stop::Quit);
    checked(state, &sessions, 7, done());
    let ask = |h: &Rusterm| h.restart_ask.clone().unwrap();
    checked(
        state,
        &sessions,
        state.0.with(ask).seq,
        ScanOutcome::TimedOut,
    );
    assert_eq!(state.0.with(ask).check, Check::Failed);
    assert!(state.0.with(|h| h.looks.stop.is_none()));
    assert!(!state.0.with(|h| h.quit_confirmed));
    assert_eq!(state.0.with(saved_ids), both(Some("own"), Some("x")));
    // The second press looks again, and says the same.
    state.1.update(|h| {
        let ask = h.restart_ask.as_mut().unwrap();
        (ask.check, ask.then, ask.seq) = (Check::Checking, Some(Check::Failed), 8);
    });
    checked(state, &sessions, 8, ScanOutcome::TimedOut);
    assert!(state.0.with(|h| h.quit_confirmed));
    assert_eq!(state.0.with(saved_ids), both(Some("new"), Some("x")));
    // Nothing is written for good yet, so the answer still counts.
    disk.answer(0);
    looked(state, &sessions);
    assert_eq!(
        state.0.with(|h| ids(first(h))),
        both(Some("new"), Some("x"))
    );
    assert!(!state.0.with(Rusterm::has_open_looks));
}

#[test]
fn a_stop_that_is_called_off_leaves_the_ids_alone() {
    let home = Home::new();
    chains(&home);
    let tabs = vec![tab(Some("own"), Some("x"))];
    let (_harness, state, sessions, live, disk) = live_window(&home, tabs);
    runs(&home, &sessions, live, Some(info("y", None)));
    see(state, &sessions, live);
    stopping(state, Stop::Quit);
    checked(state, &sessions, 7, done());
    crate::stop_check::cancel(state, &sessions);
    disk.answer(0);
    looked(state, &sessions);
    assert!(!state.0.with(|h| h.quit_confirmed));
    assert_eq!(
        state.0.with(|h| ids(first(h))),
        both(Some("y"), Some("own"))
    );
}

/// A quit that leaves the tabs running waits a moment for the disk, and no
/// longer than it waits for `rustermd`.
#[test]
fn a_quit_waits_a_moment_for_the_disk() {
    let home = Home::new();
    chains(&home);
    for answers in [true, false] {
        let tabs = vec![tab(Some("own"), Some("x"))];
        let (_harness, state, sessions, live, disk) = live_window(&home, tabs);
        runs(&home, &sessions, live, Some(info("y", None)));
        see(state, &sessions, live);
        if answers {
            // The answer comes when the quit has begun to wait for it.
            let question = disk.asked.borrow_mut().remove(0);
            let (number, mailbox) = (question.number, Arc::clone(&disk.answers));
            let chains = std::thread::spawn(move || question.read()).join().unwrap();
            let answer = move || mailbox.put(Answer { number, chains });
            *lock(&disk.answers.begun) = Some(Box::new(answer));
        }
        let clock = Instant::now();
        crate::quit_detach(state, &sessions);
        let took = clock.elapsed();
        assert!(took < Duration::from_secs(4), "{took:?}");
        let saved = state.0.with(saved_ids);
        if answers {
            assert_eq!(saved, both(Some("y"), Some("own")));
        } else {
            assert!(took >= Duration::from_millis(900), "{took:?}");
            // These shells end with their window.
            assert_eq!(saved, both(Some("y"), Some("x")));
        }
    }
}

#[test]
fn first_auto_title_and_later_given_name_while_waiting_keeps_the_rename() {
    let home = Home::new();
    chains(&home);

    for rename_words in ["Real rename", "Auto title"] {
        let mut shown = window_of(Some("own"), Some("x"));
        shown.name_pane(1, "rusterm:worker").unwrap();
        let disk = Disk::under(&mut shown);

        let first_auto: ClaudeSessionInfo = serde_json::from_value(serde_json::json!({
            "id": "new",
            "name": "Auto title",
            "auto": true
        }))
        .unwrap();
        let later_given: ClaudeSessionInfo = serde_json::from_value(serde_json::json!({
            "id": "new",
            "name": rename_words
        }))
        .unwrap();

        // Both looks arrive before the disk answers.
        assert!(shown.is_outdated(1, None, None, Some(&first_auto)));
        shown.session_changed(1, None, None, Some(&first_auto), false);
        assert!(shown.is_outdated(1, None, None, Some(&later_given)));
        shown.session_changed(1, None, None, Some(&later_given), false);
        assert_eq!(
            disk.questions(),
            1,
            "must not ask disk twice for {rename_words}"
        );

        // When the disk answers, the first look established "new" (skipping the
        // auto title), so the second look counts as a `/rename` and wins.
        disk.answer(0);
        assert_eq!(shown.take_answers(), [1]);
        assert_eq!(disk.questions(), 1, "must share chains for {rename_words}");
        let tab = first(&shown);
        assert_eq!(
            tab.session_name.as_deref(),
            Some(rename_words),
            "{rename_words}"
        );
        assert_eq!(
            tab.claude_name.as_ref().and_then(|c| c.name.as_deref()),
            Some(rename_words),
            "{rename_words}"
        );
        assert_eq!(
            tab.claude_name.as_ref().map(|c| c.conversation.as_str()),
            Some("new"),
            "{rename_words}"
        );
    }
}
