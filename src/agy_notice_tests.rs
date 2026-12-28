//! When the answer about a conversation of `agy` makes a notice, and when it
//! does not (#412).

use super::*;
use crate::other_agent::AgentSession;
use crate::resume_guard::tests::{rusterm, tab, Home};
use crate::Session;

const A: &str = "11111111-2222-3333-4444-555555555555";

/// A tab with a running shell that waits for `agy`.
fn waits(live: u64) -> Session {
    let mut session = tab(None, None);
    session.live = Some(live);
    session.other_agent = Some(AgentSession {
        waits: true,
        ..AgentSession::agy(A)
    });
    session
}

/// The answer for the first tab, asked while its shell was `live`.
fn answer(shown: &mut Rusterm, live: u64) {
    let tab_id = shown.workspaces[0].sessions[0].tab_id.clone();
    shown.told(Told {
        kind: Kind::FirstAgy,
        tab_id,
        id: A.to_owned(),
        live: Some(live),
        outcome: Outcome::Free,
    });
}

fn noted(shown: &Rusterm) -> Option<&Notice> {
    shown.notices.get(&shown.workspaces[0].sessions[0].tab_id)
}

#[test]
fn the_answer_makes_the_notice_of_a_tab_that_still_waits() {
    let _home = Home::new();
    let mut shown = rusterm(vec![waits(7)]);
    answer(&mut shown, 7);
    assert_eq!(noted(&shown).unwrap().state, State::Free);
}

#[test]
fn a_tab_that_does_not_wait_any_more_gets_none() {
    let _home = Home::new();
    let mut asked = waits(7);
    asked.typed_agy();
    let mut ended = waits(7);
    ended.other_agent = None;
    for tab in [asked, ended] {
        let mut shown = rusterm(vec![tab]);
        answer(&mut shown, 7);
        assert!(noted(&shown).is_none());
    }
}

#[test]
fn a_tab_in_which_claude_runs_by_now_gets_none() {
    let _home = Home::new();
    let mut tab = waits(7);
    tab.claude_session_id = Some("x".to_owned());
    let mut shown = rusterm(vec![tab]);
    answer(&mut shown, 7);
    assert!(noted(&shown).is_none());
}

#[test]
fn an_answer_about_an_earlier_shell_makes_none() {
    let _home = Home::new();
    let mut shown = rusterm(vec![waits(8)]);
    answer(&mut shown, 7);
    assert!(noted(&shown).is_none());
}

#[test]
fn a_notice_that_is_there_already_stays() {
    let _home = Home::new();
    let mut shown = rusterm(vec![waits(7)]);
    answer(&mut shown, 7);
    let tab_id = shown.workspaces[0].sessions[0].tab_id.clone();
    shown.notices.get_mut(&tab_id).unwrap().dismissed = true;
    answer(&mut shown, 7);
    assert!(noted(&shown).unwrap().dismissed);
}

#[test]
fn a_notice_of_claude_that_came_meanwhile_stays() {
    let _home = Home::new();
    let mut tab = waits(7);
    tab.waiting_claude_session_id = Some("x".to_owned());
    let mut shown = rusterm(vec![tab]);
    let tab_id = shown.workspaces[0].sessions[0].tab_id.clone();
    shown.note(&tab_id, "x", State::Elsewhere, &Default::default());
    answer(&mut shown, 7);
    let notice = noted(&shown).unwrap();
    assert!(!notice.agy);
    assert_eq!(notice.id, "x");
}

#[test]
fn a_conversation_that_another_tab_got_meanwhile_is_said_to_be_there() {
    let _home = Home::new();
    let mut other = waits(9);
    other.typed_agy();
    let mut shown = rusterm(vec![waits(7), other]);
    answer(&mut shown, 7);
    assert_eq!(noted(&shown).unwrap().state, State::Elsewhere);
}
