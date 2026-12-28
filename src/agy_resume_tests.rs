//! An `agy` tab comes back to its conversation (#412, part 2). `agy` is a
//! script that notes each start, and every folder is made up.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::other_agent::AgentSession;
use crate::resume_guard::tests::{age, first, open, open_with, rusterm, tab, Home};
use crate::resume_notice::State;
use crate::sessions::Sessions;
use crate::{ClosedTab, Rusterm, Session};

const A: &str = "11111111-2222-3333-4444-555555555555";
const B: &str = "66666666-7777-8888-9999-aaaaaaaaaaaa";

fn data(home: &Home) -> PathBuf {
    home.root.join(".gemini/antigravity-cli")
}

/// The file of the conversation `id`, written `seconds` ago.
fn said(home: &Home, id: &str, seconds: u64) {
    let dir = data(home).join("conversations");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{id}.db"));
    fs::write(&path, "made up").unwrap();
    age(&path, seconds);
}

/// An `agy` and a `claude` that note how they were started.
fn fakes(home: &Home) -> (PathBuf, PathBuf) {
    let bin = home.root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let log = home.root.join("agents.log");
    for name in ["agy", "claude"] {
        let fake = bin.join(name);
        let script = format!("#!/bin/sh\necho {name} \"$@\" >> {}\n", log.display());
        fs::write(&fake, script).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    }
    (bin, log)
}

/// What was started, once `count` lines are there, or after a while without
/// them.
fn started(log: &Path, count: usize) -> Vec<String> {
    let wait = if count == 0 { 1 } else { 60 };
    let until = Instant::now() + Duration::from_secs(wait);
    loop {
        let text = fs::read_to_string(log).unwrap_or_default();
        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        if count > 0 && lines.len() >= count || Instant::now() > until {
            return lines;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn line(id: &str) -> String {
    format!("agy --no-server --conversation {id}")
}

fn agy_tab(id: &str) -> Session {
    let mut session = tab(None, None);
    session.other_agent = Some(AgentSession::agy(id));
    session
}

/// The window whose shells run; they end with it.
type Window = (weave_desktop::testing::Harness, std::rc::Rc<Sessions>);

/// The tabs of a window that starts with `tabs`, once all of them have started.
fn launch(home: &Home, tabs: Vec<Session>) -> (Rusterm, PathBuf, Window) {
    let (bin, log) = fakes(home);
    let (harness, _, sessions) = open(rusterm(Vec::new()), Some(bin));
    let mut shown = rusterm(tabs);
    shown.resume_every_tab(&sessions);
    (shown, log, (harness, sessions))
}

fn kept(tab: &Session) -> Option<&str> {
    tab.other_agent
        .as_ref()
        .map(|agent| agent.session_id.as_str())
}

#[test]
fn a_pinned_agy_tab_is_resumed_when_it_is_first_shown() {
    let home = Home::new();
    said(&home, A, 120);
    let (shown, log, _window) = launch(&home, vec![agy_tab(A)]);
    assert_eq!(started(&log, 1), [line(A)]);
    assert_eq!(kept(first(&shown)), Some(A));
}

#[test]
fn a_reopened_agy_tab_is_resumed() {
    let home = Home::new();
    said(&home, A, 120);
    let (bin, log) = fakes(&home);
    let mut shown = rusterm(vec![tab(None, None)]);
    shown.closed_tabs.push(ClosedTab {
        workspace_name: "home".to_owned(),
        workspace_folder: None,
        tab_index: 1,
        session: agy_tab(A),
        closed_at: Instant::now(),
    });
    let (_harness, state, sessions) = open(shown, Some(bin));
    crate::reopen_closed_tab_now(state, &Some(sessions.clone())).unwrap();
    // Without a window, what waits for its check is asked about here.
    state.1.update(|h| {
        let pending = std::mem::take(&mut h.pending_resume);
        h.resume_confirmed(crate::resume_once::look(pending), &sessions);
    });
    assert_eq!(started(&log, 1), [line(A)]);
}

#[test]
fn an_id_without_its_file_is_not_resumed_and_the_tab_says_so() {
    let home = Home::new();
    let (shown, log, _window) = launch(&home, vec![agy_tab(A)]);
    assert!(started(&log, 0).is_empty());
    assert_eq!(kept(first(&shown)), Some(A));
    assert!(shown.notice(&first(&shown).tab_id).is_some());
}

#[test]
fn a_conversation_that_another_process_has_open_is_not_resumed() {
    let home = Home::new();
    said(&home, A, 120);
    let presence = data(&home).join("presence");
    fs::create_dir_all(&presence).unwrap();
    let _held = fs::File::create(presence.join(format!("{A}.lock"))).unwrap();
    let (shown, log, _window) = launch(&home, vec![agy_tab(A)]);
    assert!(started(&log, 0).is_empty());
    assert_eq!(kept(first(&shown)), Some(A));
    let notice = shown.notice(&first(&shown).tab_id).unwrap();
    assert_eq!(notice.state, State::Elsewhere);
}

#[test]
fn a_lock_that_nothing_holds_does_not_stop_the_resume() {
    let home = Home::new();
    said(&home, A, 120);
    let presence = data(&home).join("presence");
    fs::create_dir_all(&presence).unwrap();
    fs::write(presence.join(format!("{A}.lock")), "").unwrap();
    let (_, log, _window) = launch(&home, vec![agy_tab(A)]);
    assert_eq!(started(&log, 1), [line(A)]);
}

#[test]
fn when_it_cannot_be_told_whether_it_is_open_the_tab_says_so() {
    let home = Home::new();
    said(&home, A, 120);
    let presence = data(&home).join("presence");
    fs::create_dir_all(&presence).unwrap();
    fs::write(presence.join(format!("{A}.lock")), "").unwrap();
    fs::set_permissions(&presence, fs::Permissions::from_mode(0o000)).unwrap();
    let (shown, log, _window) = launch(&home, vec![agy_tab(A)]);
    fs::set_permissions(&presence, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(started(&log, 0).is_empty());
    assert_eq!(kept(first(&shown)), Some(A));
    let notice = shown.notice(&first(&shown).tab_id).unwrap();
    assert!(matches!(notice.state, State::Unknown { .. }), "{notice:?}");
}

#[test]
fn one_conversation_is_resumed_in_one_tab_only() {
    let home = Home::new();
    said(&home, A, 120);
    let (_, log, _window) = launch(&home, vec![agy_tab(A), agy_tab(A)]);
    assert_eq!(started(&log, 1), [line(A)]);
    assert_eq!(started(&log, 0), [line(A)]);
}

#[test]
fn of_two_agents_the_one_used_last_is_resumed_and_the_other_is_kept() {
    let home = Home::new();
    home.said("x");
    said(&home, A, 10);
    let mut both = tab(Some("x"), None);
    both.other_agent = Some(AgentSession::agy(A));
    let (shown, log, _window) = launch(&home, vec![both]);
    assert_eq!(started(&log, 1), [line(A)]);
    assert_eq!(
        first(&shown).waiting_claude_session_id.as_deref(),
        Some("x")
    );
    assert_eq!(kept(first(&shown)), Some(A));
}

#[test]
fn claude_comes_first_when_it_was_used_last() {
    let home = Home::new();
    home.said("x");
    said(&home, B, 3600);
    let mut both = tab(Some("x"), None);
    both.other_agent = Some(AgentSession::agy(B));
    let (shown, log, _window) = launch(&home, vec![both]);
    assert_eq!(started(&log, 1), ["claude --resume x"]);
    assert_eq!(started(&log, 0).len(), 1);
    assert_eq!(kept(first(&shown)), Some(B));
}

#[test]
fn claude_comes_first_when_the_time_of_agy_cannot_be_read() {
    let home = Home::new();
    home.said("x");
    let mut both = tab(Some("x"), None);
    both.other_agent = Some(AgentSession::agy(A));
    let (shown, log, _window) = launch(&home, vec![both]);
    assert_eq!(started(&log, 1), ["claude --resume x"]);
    assert_eq!(kept(first(&shown)), Some(A));
}

#[test]
fn a_typed_command_without_a_lock_forgets_nothing() {
    let home = Home::new();
    said(&home, A, 120);
    let (mut shown, log, _window) = launch(&home, vec![agy_tab(A)]);
    assert_eq!(started(&log, 1), [line(A)]);
    // The script has ended, and no lock ever appeared.
    let tab = &mut shown.workspaces[0].sessions[0];
    tab.see_agent(None, None, &crate::agy_scan::Look::Gone);
    assert_eq!(kept(tab), Some(A));
}

fn notice_of(shown: &Rusterm, at: usize) -> &crate::resume_notice::Notice {
    let tab = &shown.workspaces[0].sessions[at];
    shown.notice(&tab.tab_id).expect("a notice")
}

#[test]
fn the_notices_have_the_approved_words() {
    let binding = Default::default();
    let notice = |state| {
        let mut notice = crate::resume_notice::Notice::new(A, state, &binding, None);
        notice.agy = true;
        (notice.title(), notice.text(None))
    };
    assert_eq!(
        notice(State::Elsewhere),
        (
            "This tab’s agy conversation is still open somewhere else",
            "It was not opened a second time. Close it there, then check again.".to_owned()
        )
    );
    assert_eq!(
        notice(State::Free),
        (
            "This tab’s agy conversation can be resumed",
            "It is no longer open anywhere else.".to_owned()
        )
    );
    assert_eq!(
        notice(State::Missing),
        (
            "This tab’s agy conversation was not resumed",
            "agy no longer has it. To begin a new one, run: agy".to_owned()
        )
    );
    assert_eq!(
        notice(State::Unknown { end: None }),
        (
            "This tab’s agy conversation was not resumed",
            "Rusterm could not check whether it is open somewhere else.".to_owned()
        )
    );
}

#[test]
fn a_tab_that_does_not_get_it_names_the_tab_that_has_it() {
    let home = Home::new();
    said(&home, A, 120);
    let mut first = agy_tab(A);
    first.session_name = Some("api-gateway".to_owned());
    let (shown, log, _window) = launch(&home, vec![first, agy_tab(A)]);
    assert_eq!(started(&log, 1), [line(A)]);
    let second = &shown.workspaces[0].sessions[1].tab_id;
    let says = crate::agy_resume::says(&shown, second, notice_of(&shown, 1)).unwrap();
    assert_eq!(
        says.title,
        "This tab’s agy conversation is open in another tab"
    );
    assert_eq!(
        says.text,
        "It was not opened a second time. Tab “api-gateway” has it."
    );
}

#[test]
fn check_again_and_resume_of_the_notice_type_the_line_of_agy() {
    let home = Home::new();
    said(&home, A, 120);
    let presence = data(&home).join("presence");
    fs::create_dir_all(&presence).unwrap();
    let held = fs::File::create(presence.join(format!("{A}.lock"))).unwrap();
    let (bin, log) = fakes(&home);
    // A shell at a marked prompt that notes what is typed.
    let prompt = format!(
        "stty raw -echo\nprintf '\\033]133;A\\007$ \\033]133;B\\007\\033[?2004h'\n\
         exec cat >> {}\n",
        log.display()
    );
    fs::write(bin.join("prompt.sh"), prompt).unwrap();
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some(bin));
    let mut shown = rusterm(vec![agy_tab(A)]);
    shown.resume_every_tab(&sessions);
    assert_eq!(notice_of(&shown, 0).state, State::Elsewhere);
    let id = shown.workspaces[0].sessions[0].tab_id.clone();
    drop(held);
    shown.check_again(&id, &sessions);
    assert_eq!(notice_of(&shown, 0).state, State::Free);
    assert!(started(&log, 0).is_empty());
    let live = shown.workspaces[0].sessions[0].live.unwrap();
    let live = sessions.live(live).unwrap();
    let until = Instant::now() + Duration::from_secs(60);
    while live.transport().prompt() != crate::terminal::Prompt::Ready {
        assert!(Instant::now() < until, "no prompt");
        std::thread::sleep(Duration::from_millis(20));
    }
    shown.resume_again(&id, &sessions);
    let typed = || fs::read_to_string(&log).unwrap_or_default();
    while !typed().contains(&format!("{}\r", line(A))) {
        assert!(Instant::now() < until, "{:?}", typed());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(shown.notice(&id).is_none());
}

#[test]
fn the_agy_that_was_typed_keeps_the_id_until_its_lock_is_there() {
    use crate::agy_scan::Look;
    let report = crate::terminal::ProgramStatus {
        state: crate::terminal::State::Idle,
        app: Some("antigravity".to_owned()),
        kind: None,
        title: None,
        message: None,
        progress: None,
        subtasks: 0,
        job: None,
    };
    let home = Home::new();
    said(&home, A, 120);
    let (mut shown, log, _window) = launch(&home, vec![agy_tab(A)]);
    assert_eq!(started(&log, 1), [line(A)]);
    let tab = &mut shown.workspaces[0].sessions[0];
    assert!(tab.runs_agy());
    // It reports, and has no lock yet.
    tab.see_agent(None, Some(&report), &Look::Running);
    assert_eq!(kept(tab), Some(A));
    tab.see_agent(None, Some(&report), &Look::Gone);
    assert_eq!(kept(tab), Some(A));
    // One that the person starts after it takes nothing over.
    tab.see_agent(None, Some(&report), &Look::Running);
    assert_eq!(kept(tab), None);
}

#[test]
fn a_text_for_an_agy_tab_goes_once_its_agy_reports() {
    let home = Home::new();
    said(&home, A, 120);
    let (bin, log) = fakes(&home);
    let script = format!(
        "#!/bin/sh\nprintf '\\033]7501;app=antigravity:state=idle\\007'\n\
         echo agy \"$@\" >> {}\nsleep 30\n",
        log.display()
    );
    fs::write(bin.join("agy"), script).unwrap();
    let (_harness, state, sessions) = open(rusterm(vec![agy_tab(A)]), Some(bin));
    state.1.update(|h| h.resume_every_tab(&sessions));
    assert_eq!(started(&log, 1), [line(A)]);
    let live = state.0.with(|h| h.workspaces[0].sessions[0].live).unwrap();
    let until = Instant::now() + Duration::from_secs(30);
    while !state.0.with(|h| h.texts_are_due(&sessions)) {
        assert!(Instant::now() < until, "the text waits on");
        sessions.sync_claude(live);
        crate::apply_claude(state, &sessions, live);
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn two_tabs_in_which_one_agy_conversation_runs_say_so() {
    let running = |name: &str, id: &str| {
        let mut tab = agy_tab(id);
        tab.session_name = Some(name.to_owned());
        tab.program = crate::Program::Agy;
        tab.live = Some(1);
        tab
    };
    let two = rusterm(vec![running("one", A), running("two", A)]);
    let id = |at: usize| two.workspaces[0].sessions[at].tab_id.clone();
    let says = crate::two_tabs::says(&two, &id(0)).expect("a notice");
    assert_eq!(
        says.title,
        "This tab’s agy conversation is also open in another tab"
    );
    assert_eq!(
        says.text,
        "Tab “two” has it too. What you write in one does not appear in the other."
    );
    assert_eq!(says.go, id(1));
    let apart = rusterm(vec![running("one", A), running("two", B)]);
    let first = apart.workspaces[0].sessions[0].tab_id.clone();
    assert!(crate::two_tabs::says(&apart, &first).is_none());
}

/// A shell at a marked prompt that notes what is typed.
fn noting_prompt(bin: &Path, log: &Path) {
    let prompt = format!(
        "stty raw -echo\nprintf '\\033]133;A\\007$ \\033]133;B\\007\\033[?2004h'\n\
         exec cat >> {}\n",
        log.display()
    );
    fs::write(bin.join("prompt.sh"), prompt).unwrap();
}

/// The waiting shell has a look that says no `agy` is there. Applied after the
/// line is typed, it would end the wait for the `agy` that the line starts.
#[test]
fn a_look_from_before_the_typing_counts_no_more() {
    let home = Home::new();
    said(&home, A, 120);
    let presence = data(&home).join("presence");
    fs::create_dir_all(&presence).unwrap();
    let held = fs::File::create(presence.join(format!("{A}.lock"))).unwrap();
    let (bin, log) = fakes(&home);
    noting_prompt(&bin, &log);
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some(bin));
    let mut shown = rusterm(vec![agy_tab(A)]);
    shown.resume_every_tab(&sessions);
    let id = shown.workspaces[0].sessions[0].tab_id.clone();
    let live = shown.workspaces[0].sessions[0].live.unwrap();
    let live = sessions.live(live).unwrap();
    drop(held);
    shown.check_again(&id, &sessions);
    let until = Instant::now() + Duration::from_secs(60);
    while live.transport().prompt() != crate::terminal::Prompt::Ready {
        assert!(Instant::now() < until, "no prompt");
        std::thread::sleep(Duration::from_millis(20));
    }
    live.agy_slot().lock().unwrap().look = crate::agy_scan::Look::Gone;
    shown.resume_again(&id, &sessions);
    assert_ne!(live.agy_look(), crate::agy_scan::Look::Gone);
}

/// A tab with a closed tab reopened, whose check has not been asked yet.
fn reopened(home: &Home) -> (crate::Shared, PathBuf, Window) {
    let (bin, log) = fakes(home);
    let mut shown = rusterm(vec![tab(None, None)]);
    shown.closed_tabs.push(ClosedTab {
        workspace_name: "home".to_owned(),
        workspace_folder: None,
        tab_index: 1,
        session: agy_tab(A),
        closed_at: Instant::now(),
    });
    let (harness, state, sessions) = open(shown, Some(bin));
    crate::reopen_closed_tab_now(state, &Some(sessions.clone())).unwrap();
    (state, log, (harness, sessions))
}

#[test]
fn a_look_from_before_the_automatic_line_counts_no_more() {
    let home = Home::new();
    said(&home, A, 120);
    let (state, log, (_harness, sessions)) = reopened(&home);
    let live = state.0.with(|h| h.workspaces[0].sessions[1].live).unwrap();
    let live = sessions.live(live).unwrap();
    live.agy_slot().lock().unwrap().look = crate::agy_scan::Look::Gone;
    state.1.update(|h| {
        let pending = std::mem::take(&mut h.pending_resume);
        h.resume_confirmed(crate::resume_once::look(pending), &sessions);
    });
    assert_ne!(live.agy_look(), crate::agy_scan::Look::Gone);
    assert_eq!(started(&log, 1), [line(A)]);
}

#[test]
fn input_before_the_line_keeps_it_out_and_reserves_nothing() {
    let home = Home::new();
    said(&home, A, 120);
    let (state, log, (_harness, sessions)) = reopened(&home);
    let live = state.0.with(|h| h.workspaces[0].sessions[1].live).unwrap();
    let live = sessions.live(live).unwrap();
    state.1.update(|h| {
        let pending = std::mem::take(&mut h.pending_resume);
        let found = crate::resume_once::look(pending);
        live.transport().write_user(b"x").unwrap();
        h.resume_confirmed(found, &sessions);
    });
    assert!(started(&log, 0).is_empty());
    state.0.with(|h| {
        let id = &h.workspaces[0].sessions[1].tab_id;
        assert_eq!(h.notice(id).expect("a notice").state, State::Free);
        let key = crate::agy_resume::key(A);
        assert!(h.typed.reserve(&key, "another tab").is_some(), "reserved");
    });
}

#[test]
fn a_conversation_that_runs_in_another_tab_is_not_typed_again() {
    let home = Home::new();
    said(&home, A, 120);
    let mut running = agy_tab(A);
    running.program = crate::Program::Agy;
    running.live = Some(9999);
    let (shown, log, _window) = launch(&home, vec![running, agy_tab(A)]);
    assert!(started(&log, 0).is_empty());
    assert_eq!(notice_of(&shown, 1).state, State::Elsewhere);
}

#[test]
fn a_new_shell_has_not_been_asked() {
    let home = Home::new();
    said(&home, A, 120);
    let (mut shown, log, _window) = launch(&home, vec![agy_tab(A)]);
    assert_eq!(started(&log, 1), [line(A)]);
    let tab = &mut shown.workspaces[0].sessions[0];
    assert!(tab.other_agent.as_ref().unwrap().asked);
    let next = crate::Session::new("/tmp", None, crate::Program::Shell, crate::Status::Idle);
    crate::apply_started_session(tab, next);
    assert!(!tab.other_agent.as_ref().unwrap().asked);
}

/// A tab whose shell ran on while no window looked, as it was saved.
fn left(home: &Home, sessions: &Sessions, asked: bool) -> Session {
    let mut tab = sessions.open(Some(&home.root), Some("home"));
    // As the tab was saved after the line.
    if asked {
        tab.program = crate::Program::Agy;
    }
    tab.other_agent = Some(AgentSession {
        waits: true,
        asked,
        ..AgentSession::agy(A)
    });
    tab
}

fn attached(home: &Home, asked: bool) -> (Rusterm, Window) {
    let (bin, _) = fakes(home);
    let (harness, _, sessions) = open(rusterm(Vec::new()), Some(bin));
    let mut shown = rusterm(vec![left(home, &sessions, asked)]);
    shown.resume_every_tab(&sessions);
    (shown, (harness, sessions))
}

#[test]
fn a_window_that_attaches_says_why_an_agy_tab_waits() {
    let home = Home::new();
    said(&home, A, 120);
    let (shown, _window) = attached(&home, false);
    assert_eq!(notice_of(&shown, 0).state, State::Free);
}

#[test]
fn a_window_that_attaches_says_nothing_while_the_typed_agy_comes() {
    let home = Home::new();
    said(&home, A, 120);
    let (shown, _window) = attached(&home, true);
    let tab = &shown.workspaces[0].sessions[0];
    assert!(shown.notice(&tab.tab_id).is_none());
    assert!(tab.runs_agy());
}

/// Asking takes a while when a lock is there: the first picture does not wait
/// for it.
#[test]
fn a_window_that_attaches_asks_about_an_agy_off_its_own_thread() {
    let home = Home::new();
    said(&home, A, 120);
    let (bin, _) = fakes(&home);
    let (mut harness, state, sessions) = open_with(rusterm(Vec::new()), Some(bin), |cx, state| {
        let (tx, answers) = cx.channel();
        state.1.update(|h| h.notice_tx = Some(tx));
        cx.receive(answers, move |told| state.1.update(|h| h.told(told)));
    });
    let tab = left(&home, &sessions, false);
    let id = tab.tab_id.clone();
    let noted = || {
        state
            .0
            .with(|h| h.notice(&id).map(|notice| notice.state.clone()))
    };
    state.1.update(|h| {
        h.workspaces[0].sessions = vec![tab];
        h.sort_out_saved_tabs(&sessions);
    });
    assert_eq!(noted(), None);
    let until = Instant::now() + Duration::from_secs(60);
    while noted().is_none() {
        assert!(Instant::now() < until, "no notice");
        harness.settle(Duration::from_millis(50), Duration::from_secs(5));
    }
    assert_eq!(noted(), Some(State::Free));
}

#[test]
fn a_typed_agy_that_never_came_is_said_in_the_window_that_attached() {
    let home = Home::new();
    said(&home, A, 120);
    let (bin, _) = fakes(&home);
    let (_harness, state, sessions) = open(rusterm(Vec::new()), Some(bin));
    let tab = left(&home, &sessions, true);
    let (id, live) = (tab.tab_id.clone(), tab.live.unwrap());
    state.1.update(|h| {
        h.workspaces[0].sessions = vec![tab];
        h.sort_out_saved_tabs(&sessions);
    });
    assert!(state.0.with(|h| h.notice(&id).is_none()));
    // What the scan says when the time for the `agy` is over.
    let slot = sessions.live(live).unwrap().agy_slot();
    slot.lock().unwrap().look = crate::agy_scan::Look::Gone;
    crate::apply_claude(state, &sessions, live);
    let noted = state
        .0
        .with(|h| h.notice(&id).map(|notice| notice.state.clone()));
    assert_eq!(noted, Some(State::Free));
}

#[test]
fn a_tab_of_which_no_line_was_typed_is_not_asked_about_when_agy_is_gone() {
    let home = Home::new();
    said(&home, A, 120);
    let (bin, _) = fakes(&home);
    let (_harness, state, sessions) = open(rusterm(Vec::new()), Some(bin));
    let tab = left(&home, &sessions, false);
    let (id, live) = (tab.tab_id.clone(), tab.live.unwrap());
    state.1.update(|h| h.workspaces[0].sessions = vec![tab]);
    let slot = sessions.live(live).unwrap().agy_slot();
    slot.lock().unwrap().look = crate::agy_scan::Look::Gone;
    crate::apply_claude(state, &sessions, live);
    assert!(state.0.with(|h| h.notice(&id).is_none()));
}

/// Which of the two is resumed is read from the transcripts, which can be long:
/// the first picture does not wait for that either.
#[test]
fn a_window_that_attaches_compares_the_two_off_its_own_thread() {
    let home = Home::new();
    // Old enough that the guard answers without watching it.
    said(&home, A, 7200);
    age(&home.said("x"), 3600);
    let (bin, _) = fakes(&home);
    let (mut harness, state, sessions) = open_with(rusterm(Vec::new()), Some(bin), |cx, state| {
        let (tx, answers) = cx.channel();
        state.1.update(|h| h.notice_tx = Some(tx));
        cx.receive(answers, move |told| state.1.update(|h| h.told(told)));
    });
    let mut tab = left(&home, &sessions, false);
    tab.waiting_claude_session_id = Some("x".to_owned());
    let id = tab.tab_id.clone();
    let noted = || {
        state
            .0
            .with(|h| h.notice(&id).map(|notice| notice.id.clone()))
    };
    state.1.update(|h| {
        h.workspaces[0].sessions = vec![tab];
        h.sort_out_saved_tabs(&sessions);
    });
    assert_eq!(noted(), None);
    let until = Instant::now() + Duration::from_secs(60);
    while noted().is_none() {
        assert!(Instant::now() < until, "no notice");
        harness.settle(Duration::from_millis(50), Duration::from_secs(5));
    }
    assert_eq!(noted().as_deref(), Some("x"), "Claude Code was used last");
}

#[test]
fn a_screen_reader_hears_that_an_agy_tab_has_not_started() {
    let mut tab = agy_tab(A);
    tab.session_name = Some("api".to_owned());
    assert_eq!(
        crate::view::spoken(&tab, "usual".to_owned()),
        "api, agy, Not started"
    );
}
