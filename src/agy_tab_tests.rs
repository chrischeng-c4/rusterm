//! The id of an `agy` conversation in the state and in the saved file (#412).

use crate::agy_scan::Look;
use crate::other_agent::{is_agy_id, AgentSession};
use crate::store::SavedTab;
use crate::terminal::{ExitStatus, ProgramStatus, State};
use crate::{Program, Rusterm, Session, Status, Workspace};

const A: &str = "11111111-2222-3333-4444-555555555555";

fn saved(tab: serde_json::Value) -> SavedTab {
    serde_json::from_value(tab).unwrap()
}

fn restored(tab: serde_json::Value) -> Session {
    super::saved_tab_session(&saved(tab), "/x".to_owned())
}

fn tab() -> Session {
    let mut tab = Session::new("/x", None, Program::Shell, Status::Idle);
    tab.live = Some(7);
    tab
}

fn report(app: &str) -> ProgramStatus {
    ProgramStatus {
        state: State::Idle,
        app: Some(app.to_owned()),
        kind: None,
        title: None,
        message: None,
        progress: None,
        subtasks: 0,
        job: None,
    }
}

fn seen(tab: Session, app: Option<&str>, look: &Look) -> Option<AgentSession> {
    let mut tab = tab;
    tab.see_agent(None, app.map(report).as_ref(), look);
    tab.other_agent
}

fn holding() -> Session {
    let mut tab = tab();
    tab.other_agent = Some(AgentSession::agy(A));
    tab
}

#[test]
fn only_a_well_formed_id_is_one_of_agy() {
    assert!(is_agy_id(A));
    for bad in [
        "",
        "abc-1",
        "1111111122223333444455555555555555",
        "a; rm -rf /",
    ] {
        assert!(!is_agy_id(bad), "{bad}");
    }
}

#[test]
fn the_id_round_trips_and_an_older_file_loads() {
    let tab = restored(serde_json::json!({ "folder": "/x",
        "other_agent": { "kind": "agy", "session_id": A } }));
    assert_eq!(tab.other_agent, Some(AgentSession::agy(A)));
    assert_eq!(tab.claude_session_id, None);
    assert_eq!(
        restored(serde_json::json!({ "folder": "/x" })).other_agent,
        None
    );
    let mut app = Rusterm::default();
    app.workspaces.clear();
    app.workspaces.push(Workspace::new("w", vec![tab]));
    let written = serde_json::to_value(app.saved()).unwrap();
    let written = &written["workspaces"][0]["tabs"][0];
    assert_eq!(written["other_agent"]["session_id"], A);
    assert!(written["claude_session_id"].is_null(), "{written}");
}

#[test]
fn an_ill_formed_id_is_dropped_and_another_agent_is_kept() {
    let bad = restored(serde_json::json!({ "folder": "/x",
        "other_agent": { "kind": "agy", "session_id": "x; rm -rf /" } }));
    assert_eq!(bad.other_agent, None);
    let later = restored(serde_json::json!({ "folder": "/x",
        "other_agent": { "kind": "later", "session_id": "abc-1" } }));
    assert_eq!(
        later.other_agent.map(|agent| agent.kind).as_deref(),
        Some("later")
    );
}

#[test]
fn what_is_read_is_the_id_of_a_tab_that_reports_antigravity() {
    let read = Look::Conversation(A.to_owned());
    assert_eq!(
        seen(tab(), Some("antigravity"), &read),
        Some(AgentSession::agy(A))
    );
    assert_eq!(seen(tab(), None, &read), None);
    assert_eq!(seen(tab(), Some("claude-code"), &read), None);
}

#[test]
fn an_agy_that_ended_is_forgotten_and_nothing_else_is() {
    assert_eq!(seen(holding(), None, &Look::Gone), None);
    assert_eq!(seen(holding(), Some("antigravity"), &Look::Fresh), None);
    assert!(seen(holding(), None, &Look::Unknown).is_some());
    let mut later = tab();
    later.other_agent = Some(AgentSession {
        kind: "later".to_owned(),
        session_id: "abc-1".to_owned(),
        waits: false,
        asked: false,
    });
    assert!(seen(later, None, &Look::Gone).is_some());
}

#[test]
fn the_end_of_the_shell_is_not_the_end_of_the_conversation() {
    let mut tab = holding();
    tab.see_agent(Some(ExitStatus::Code(0)), None, &Look::Gone);
    assert!(tab.other_agent.is_some());
}

#[test]
fn the_id_stays_with_a_tab_that_attaches_again_and_one_that_is_reopened() {
    use crate::resume_guard::tests::{kept, listed, open, rusterm, Home};
    let _home = Home::new();
    let tab_id = "00000000-0000-4000-8000-000000000001";
    let file = kept(&format!(
        r#"{{"tab_id":"{tab_id}","folder":"/",
            "other_agent":{{"kind":"agy","session_id":"{A}"}}}}"#
    ));
    let (_harness, _, sessions) = open(rusterm(Vec::new()), None);
    let status = listed(Some(tab_id.to_owned()));
    let shown = Rusterm::reattach_from_daemon(&status, &sessions, Some(&file));
    let attached = &shown.workspaces[0].sessions[0];
    assert_eq!(attached.other_agent, Some(AgentSession::agy(A)));

    let mut shown = rusterm(vec![Session::new("/x", None, Program::Shell, Status::Idle)]);
    shown.closed_tabs.push(crate::ClosedTab {
        workspace_name: "home".to_owned(),
        workspace_folder: None,
        tab_index: 1,
        session: holding(),
        closed_at: std::time::Instant::now(),
    });
    let (_harness, state, sessions) = open(shown, Some("/var/empty".into()));
    crate::reopen_closed_tab_now(state, &Some(sessions)).unwrap();
    let back = state.0.with(|h| {
        let ws = &h.workspaces[0];
        ws.sessions[ws.selected].other_agent.clone()
    });
    let waits = AgentSession {
        waits: true,
        ..AgentSession::agy(A)
    };
    assert_eq!(back, Some(waits));
}

#[test]
fn a_new_shell_does_not_end_the_conversation_that_the_tab_came_back_with() {
    let mut tab = holding();
    let mut started = Session::new("/x", None, Program::Shell, Status::Idle);
    started.live = Some(8);
    super::apply_started_session(&mut tab, started);
    tab.see_agent(None, None, &Look::Gone);
    assert_eq!(
        tab.other_agent.as_ref().map(|a| a.session_id.as_str()),
        Some(A)
    );
    // An `agy` was seen there, so its end counts again.
    let read = Look::Conversation(A.to_owned());
    tab.see_agent(None, Some(&report("antigravity")), &read);
    tab.see_agent(None, None, &Look::Gone);
    assert_eq!(tab.other_agent, None);
}

#[test]
fn a_tab_of_an_old_daemon_taken_by_its_folder_keeps_the_id() {
    use crate::resume_guard::tests::{kept, listed, open, rusterm, Home};
    let _home = Home::new();
    let file = kept(&format!(
        r#"{{"folder":"/","other_agent":{{"kind":"agy","session_id":"{A}"}}}}"#
    ));
    let (_harness, _, sessions) = open(rusterm(Vec::new()), None);
    let shown = Rusterm::reattach_from_daemon(&listed(None), &sessions, Some(&file));
    let tabs = &shown.workspaces[0].sessions;
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].other_agent, Some(AgentSession::agy(A)));
}

#[test]
fn an_agy_that_is_used_in_the_new_shell_ends_the_wait() {
    let mut tab = holding();
    tab.other_agent.as_mut().unwrap().waits = true;
    // Not the report of `agy` yet: it may be another program of that name.
    tab.see_agent(None, None, &Look::Running);
    assert!(tab.other_agent.is_some());
    tab.see_agent(None, Some(&report("antigravity")), &Look::Running);
    assert_eq!(tab.other_agent, None);
    // One that has its shell keeps what it had.
    let kept = seen(holding(), Some("antigravity"), &Look::Running);
    assert_eq!(kept, Some(AgentSession::agy(A)));
}

#[test]
fn the_conversation_of_a_stopped_agy_comes_back() {
    let stopped = Look::Stopped(A.to_owned());
    assert_eq!(seen(tab(), None, &stopped), Some(AgentSession::agy(A)));
}

#[test]
fn a_shape_of_a_later_version_is_dropped_and_the_file_still_loads() {
    for other in [
        serde_json::json!({ "kind": null, "session_id": A }),
        serde_json::json!({ "kind": "agy", "session_id": ["two"] }),
        serde_json::json!([A]),
        serde_json::json!(7),
    ] {
        let tab = serde_json::json!({ "folder": "/x", "other_agent": other });
        let tab: SavedTab = serde_json::from_value(tab).unwrap();
        assert_eq!(tab.other_agent, None, "{other}");
    }
}

#[test]
fn start_again_keeps_the_id_for_the_new_shell() {
    use crate::resume_guard::tests::{open, rusterm, Home};
    let _home = Home::new();
    let mut ended = holding();
    ended.live = Some(99);
    let (_harness, state, sessions) = open(rusterm(vec![ended]), Some("/var/empty".into()));
    crate::start_again(state, &Some(sessions), 99)();
    let now = state
        .0
        .with(|h| h.workspaces[0].sessions[0].other_agent.clone());
    let waits = AgentSession {
        waits: true,
        ..AgentSession::agy(A)
    };
    assert_eq!(now, Some(waits));
}
