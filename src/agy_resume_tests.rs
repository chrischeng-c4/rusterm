//! An `agy` tab comes back to its conversation (#412, part 2). `agy` is a
//! script that notes each start, and every folder is made up.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::other_agent::AgentSession;
use crate::resume_guard::tests::{age, first, open, rusterm, tab, Home};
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
    crate::reopen_closed_tab_now(state, &Some(sessions)).unwrap();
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
