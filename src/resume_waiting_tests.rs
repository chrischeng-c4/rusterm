//! A tab keeps every conversation that was not resumed in it (#289), also the
//! third one. The further ones are in `further_waiting_session_ids`.

use super::tests::{
    after, age, both, first, ids, info, kept, launched, listed, open, rusterm, tab, Home, PROFILE,
};
use crate::Session;
use crate::{Rusterm, Saved};
use serde_json::{json, Value};

/// The first tab as the file has it.
fn saved_tab(shown: &Rusterm) -> Value {
    let saved = serde_json::to_value(shown.saved()).unwrap();
    saved["workspaces"][0]["tabs"][0].clone()
}

/// The first tab of the file: its own, the waiting one and the further ones.
fn held(shown: &Rusterm) -> (Value, Value, Value) {
    let tab = saved_tab(shown);
    (
        tab["claude_session_id"].clone(),
        tab["waiting_claude_session_id"].clone(),
        tab["further_waiting_session_ids"].clone(),
    )
}

/// The tabs of a window that starts with the file that `tab` is in.
fn from_file(mut tab: Value) -> Rusterm {
    tab["folder"] = Value::Null;
    let file = json!({
        "version": 2, "selected": 0,
        "workspaces": [{ "name": "home", "folder": null, "selected": 0, "tabs": [tab] }],
    });
    let saved: Saved = serde_json::from_value(file).unwrap();
    Rusterm::restored(&saved, |path| path.display().to_string())
}

fn start(shown: Rusterm) -> Rusterm {
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some("/var/empty".into()));
    let mut shown = shown;
    shown.resume_every_tab(&sessions);
    shown
}

/// A tab that waits for `a` and `x`, as neither could be resumed, after the
/// user has started a new Claude `c` in it.
fn with_a_third(home: &Home) -> Rusterm {
    home.unknown("a");
    home.unknown("x");
    home.said("c");
    let shown = launched(vec![tab(Some("a"), Some("x"))]);
    after(shown, false, info("c", None))
}

#[test]
fn a_new_claude_in_a_tab_with_two_leaves_it_all_three() {
    let home = Home::new();
    let shown = with_a_third(&home);
    assert_eq!(held(&shown), (json!("c"), json!("x"), json!(["a"])));
}

/// Also when the shell reports Claude Code before the process is seen.
#[test]
fn a_report_before_the_process_is_seen_forgets_nothing() {
    let home = Home::new();
    home.unknown("a");
    home.unknown("x");
    let mut shown = launched(vec![tab(Some("a"), Some("x"))]);
    shown.workspaces[0].sessions[0].live = Some(1);
    let report = crate::terminal::ProgramStatus {
        state: crate::terminal::State::Working,
        app: Some("claude-code".to_owned()),
        kind: None,
        title: None,
        message: None,
        progress: None,
        subtasks: 0,
        job: None,
    };
    shown.session_changed(1, None, Some(&report), None, false);
    let shown = after(shown, false, info("c", None));
    assert_eq!(held(&shown), (json!("c"), json!("x"), json!(["a"])));
}

#[test]
fn all_three_are_there_after_a_restart() {
    let home = Home::new();
    let saved = saved_tab(&with_a_third(&home));
    let shown = from_file(saved);
    assert_eq!(held(&shown), (json!("c"), json!("x"), json!(["a"])));
}

/// The tab's own, the waiting one, then the further ones: one is resumed.
#[test]
fn a_further_one_is_resumed_when_the_first_two_cannot_be() {
    let home = Home::new();
    home.unknown("a");
    home.unknown("x");
    age(&home.said("f"), 600);
    age(&home.said("g"), 120);
    let shown = from_file(json!({
        "claude_session_id": "a", "waiting_claude_session_id": "x",
        "further_waiting_session_ids": ["f", "g"],
    }));
    let shown = start(shown);
    assert_eq!(held(&shown), (json!("f"), json!("a"), json!(["x", "g"])));
}

/// Also when the first one was watched, and somebody writes it.
#[test]
fn a_further_one_is_resumed_when_the_watched_one_is_written() {
    let home = Home::new();
    home.unknown("x");
    age(&home.said("f"), 600);
    let watched = home.said("a");
    age(&watched, 1);
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(700));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(watched)
            .unwrap();
        std::io::Write::write_all(&mut file, b"{}\n").unwrap();
    });
    let shown = from_file(json!({
        "claude_session_id": "a", "waiting_claude_session_id": "x",
        "further_waiting_session_ids": ["f"],
    }));
    let shown = start(shown);
    writer.join().unwrap();
    assert_eq!(held(&shown), (json!("f"), json!("a"), json!(["x"])));
}

#[test]
fn a_further_one_leaves_the_list_when_it_is_taken_up() {
    let home = Home::new();
    for id in ["a", "x", "c", "f"] {
        home.said(id);
    }
    let shown = from_file(json!({
        "claude_session_id": "c", "waiting_claude_session_id": "x",
        "further_waiting_session_ids": ["f", "a"],
    }));
    let shown = after(shown, false, info("f", None));
    let (claude, waiting, further) = held(&shown);
    assert_eq!(claude, "f");
    // The notice stays about the one that it was about, and the tab's own one,
    // which was not resumed, waits on.
    assert_eq!((waiting, further), (json!("x"), json!(["c", "a"])));
}

/// It went on in the conversation that the tab has.
#[test]
fn an_earlier_part_of_what_the_tab_has_leaves_the_list() {
    let home = Home::new();
    home.said("x");
    home.moved("a", "a-2");
    home.said("a-2");
    let shown = from_file(json!({
        "waiting_claude_session_id": "x",
        "further_waiting_session_ids": ["a"],
    }));
    let shown = after(shown, false, info("a-2", None));
    assert_eq!(held(&shown), (json!("a-2"), json!("x"), Value::Null));
}

#[test]
fn the_list_is_as_long_as_it_may_be_and_has_only_safe_ids() {
    let ids: Vec<String> = (0..12).map(|n| format!("f{n}")).collect();
    let mut further = vec![json!("../x"), json!("x"), json!("f0")];
    further.extend(ids.iter().map(|id| json!(id)));
    let shown = from_file(json!({
        "waiting_claude_session_id": "x",
        "further_waiting_session_ids": further,
    }));
    assert_eq!(held(&shown).2, json!(ids[..8]));
}

/// A file with further ids alone: the first of them is the waiting one.
#[test]
fn the_first_further_one_waits_when_no_other_does() {
    let shown = from_file(json!({ "further_waiting_session_ids": ["f", "g"] }));
    assert_eq!(held(&shown), (Value::Null, json!("f"), json!(["g"])));
}

#[test]
fn no_conversation_of_the_list_is_resumed_beside_the_tab_that_has_it() {
    let home = Home::new();
    home.said("f");
    home.unknown("x");
    let mut beside = tab(Some("f"), None);
    beside.live = Some(7);
    beside.program = crate::Program::Claude;
    let mut waits = from_file(json!({
        "waiting_claude_session_id": "x", "further_waiting_session_ids": ["f"],
    }));
    waits.workspaces[0].sessions.push(beside);
    let shown = start(waits);
    assert_eq!(ids(first(&shown)), both(None, Some("x")));
    assert_eq!(held(&shown).2, json!(["f"]));
}

/// Two tabs without a shell have `f` in their lists: one waits for it.
#[test]
fn of_two_tabs_that_wait_for_one_only_the_first_keeps_it() {
    let _home = Home::new();
    let mut shown = from_file(json!({
        "waiting_claude_session_id": "x", "further_waiting_session_ids": ["f"],
    }));
    let other = from_file(json!({
        "waiting_claude_session_id": "y", "further_waiting_session_ids": ["f", "g"],
    }));
    let other = other.workspaces[0].sessions[0].clone();
    shown.workspaces[0].sessions.push(other);
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some("/var/empty".into()));
    shown.sort_out_saved_tabs(&sessions);
    let saved = serde_json::to_value(shown.saved()).unwrap();
    let tabs = &saved["workspaces"][0]["tabs"];
    assert_eq!(tabs[0]["further_waiting_session_ids"], json!(["f"]));
    assert_eq!(tabs[1]["further_waiting_session_ids"], json!(["g"]));
}

/// The id is open elsewhere also while a tab has it only in its list.
#[test]
fn a_further_one_counts_as_open_elsewhere() {
    let shown = from_file(json!({
        "waiting_claude_session_id": "x", "further_waiting_session_ids": ["f"],
    }));
    let open = crate::start_claude::open_elsewhere(&shown, "another tab");
    assert!(open.contains(&"f".to_owned()), "{open:?}");
}

/// A tab without a shell that waits for `x` and, behind it, for `further`.
fn waiting(further: &[&str]) -> Session {
    let mut session = tab(None, Some("x"));
    session.further_waiting_session_ids = further.iter().map(|id| (*id).to_owned()).collect();
    session
}

#[test]
fn further_ids_survive_a_reattach() {
    let _home = Home::new();
    let tab_id = "00000000-0000-4000-8000-000000000001";
    let saved = kept(&format!(
        r#"{{"tab_id":"{tab_id}","folder":"/","waiting_claude_session_id":"x",
            "further_waiting_session_ids":["f"]}}"#
    ));
    let (_harness, _, sessions) = open(rusterm(Vec::new()), None);
    let status = listed(Some(tab_id.to_owned()));
    let shown = Rusterm::reattach_from_daemon(&status, &sessions, Some(&saved));
    assert_eq!(first(&shown).further_waiting_session_ids, ["f"]);
}

#[test]
fn further_ids_come_back_with_a_reopened_tab() {
    let home = Home::new();
    home.unknown("x");
    home.unknown("f");
    let mut shown = rusterm(vec![tab(None, None)]);
    shown.closed_tabs.push(crate::ClosedTab {
        workspace_name: "home".to_owned(),
        workspace_folder: None,
        tab_index: 1,
        session: waiting(&["f"]),
        closed_at: std::time::Instant::now(),
    });
    let (_harness, state, sessions) = open(shown, Some("/var/empty".into()));
    crate::reopen_closed_tab_now(state, &Some(sessions)).unwrap();
    let back = state.0.with(|h| {
        let ws = &h.workspaces[0];
        ws.sessions[ws.selected].further_waiting_session_ids.clone()
    });
    assert_eq!(back, ["f"]);
}

#[test]
fn a_copied_tab_has_no_further_ids() {
    let mut shown = rusterm(vec![waiting(&["f"])]);
    let mut other = crate::ProfileState::default();
    other.profile.id = PROFILE.to_owned();
    shown.profiles.push(other);
    shown.profile_index = 1;
    shown.workspaces.clear();
    assert_eq!(shown.copy_workspaces(0, &[0]), 1);
    assert!(first(&shown).further_waiting_session_ids.is_empty());
}

#[test]
fn a_further_one_stays_when_the_tab_leaves_its_own() {
    let mut left = waiting(&["f"]);
    left.claude_session_id = Some("x".to_owned());
    crate::resume_once::leave_the_conversation(&mut left);
    left.tidy_waiting();
    assert_eq!(ids(&left), both(None, Some("f")));
}

#[test]
fn tab_list_shows_the_further_ids() {
    let shown = rusterm(vec![waiting(&["f"])]);
    let (_harness, _, sessions) = open(rusterm(Vec::new()), None);
    let listed = crate::tab_info_json(&shown, &sessions, 0, 0).unwrap();
    assert_eq!(listed["further_waiting_session_ids"], json!(["f"]));
}

/// Claude shows the conversation that waits, and names a further one as what
/// it was started with: the waiting one is in the tab, and it stays as long as
/// without that name.
#[test]
fn the_waiting_one_that_is_shown_is_not_displaced_by_a_further_one() {
    let home = Home::new();
    for id in ["b", "c"] {
        home.said(id);
    }
    let mut shown = rusterm(vec![waiting(&["b"])]);
    shown.workspaces[0].sessions[0].waiting_claude_session_id = Some("c".to_owned());
    shown.profile.id = PROFILE.to_owned();
    let shown = after(shown, false, info("c", Some("b")));
    let shown = after(shown, false, None);
    let tab = first(&shown);
    assert_eq!(ids(tab), both(None, Some("c")));
    assert_eq!(tab.further_waiting_session_ids, ["b"]);
}

/// The own one of two that were not resumed outlives restarts of the window,
/// also when no look and no start has said so to this window.
#[test]
fn the_own_one_stays_when_a_report_comes_before_the_process_after_a_restart() {
    let home = Home::new();
    home.said("c");
    let mut saved = tab(Some("a"), Some("x"));
    saved.resume_pending = true;
    let file = |shown: &Rusterm| from_file(saved_tab(shown));
    let mut shown = file(&rusterm(vec![saved]));
    shown.workspaces[0].sessions[0].live = Some(1);
    let report = crate::terminal::ProgramStatus {
        state: crate::terminal::State::Working,
        app: Some("claude-code".to_owned()),
        kind: None,
        title: None,
        message: None,
        progress: None,
        subtasks: 0,
        job: None,
    };
    shown.session_changed(1, None, Some(&report), None, false);
    // And the window starts again before the process is seen.
    let shown = after(file(&shown), false, info("c", None));
    assert_eq!(held(&shown), (json!("c"), json!("x"), json!(["a"])));
}

/// A further one never takes a conversation from the tab that waits for it
/// before all else.
#[test]
fn a_further_one_does_not_take_the_only_one_of_another_tab() {
    let home = Home::new();
    home.unknown("x");
    home.unknown("f");
    let shown = launched(vec![waiting(&["f"]), tab(None, Some("f"))]);
    let other = &shown.workspaces[0].sessions[1];
    assert_eq!(ids(other), both(None, Some("f")));
    assert!(first(&shown).further_waiting_session_ids.is_empty());
}

/// The user runs the waiting one by hand: it is the tab's own from then on,
/// and it is forgotten when it ends, as any other. The one that was not
/// resumed still waits.
#[test]
fn what_ran_after_the_own_one_that_waits_is_forgotten_when_it_ends() {
    for restart in [false, true] {
        let home = Home::new();
        home.unknown("a");
        home.unknown("x");
        let shown = launched(vec![tab(Some("a"), Some("x"))]);
        let mut shown = after(shown, false, info("x", Some("x")));
        if restart {
            shown = from_file(saved_tab(&shown));
            shown = after(shown, false, info("x", Some("x")));
        }
        let shown = after(shown, false, None);
        assert_eq!(
            held(&shown),
            (Value::Null, json!("a"), Value::Null),
            "restart: {restart}"
        );
    }
}

/// The same when the own one that waits went on in what runs.
#[test]
fn what_an_own_one_went_on_in_is_forgotten_when_it_ends() {
    let home = Home::new();
    home.moved("a", "b");
    home.said("b");
    home.unknown("x");
    let mut saved = tab(Some("a"), Some("x"));
    saved.resume_pending = true;
    saved.own_waits = true;
    let shown = after(rusterm(vec![saved]), false, info("b", None));
    let shown = after(shown, false, None);
    assert_eq!(held(&shown), (Value::Null, json!("x"), Value::Null));
}
