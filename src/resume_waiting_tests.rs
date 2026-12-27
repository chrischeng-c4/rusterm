//! A tab keeps every conversation that was not resumed in it (#289), also the
//! third one. The further ones are in `further_waiting_session_ids`.

use super::tests::{after, age, both, first, ids, info, launched, open, rusterm, tab, Home};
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
fn from_file(tab: Value) -> Rusterm {
    let file = json!({
        "version": 2, "selected": 0,
        "workspaces": [{ "name": "home", "tabs": [tab] }],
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
        app: Some("claude-code".to_owned()),
        ..Default::default()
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

/// Also when the first one was watched, and somebody still writes it.
#[test]
fn a_further_one_is_resumed_when_the_watched_one_is_written() {
    let home = Home::new();
    home.said("f");
    home.held("a");
    let shown = from_file(json!({
        "claude_session_id": "a", "further_waiting_session_ids": ["f"],
    }));
    let shown = start(shown);
    assert_eq!(held(&shown), (json!("f"), json!("a"), Value::Null));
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
    assert_eq!((waiting, further), (json!("x"), json!(["a"])));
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
