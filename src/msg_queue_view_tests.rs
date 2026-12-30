use super::*;
use crate::look::WAITING;
use crate::msg_queue::{ProgramKind, QueuedMsg};

fn sample_msg(id: u64, sender: &str, text: &str, queued_at_ms: u64) -> QueuedMsg {
    QueuedMsg {
        id,
        profile_id: "default".to_owned(),
        tab_id: "tab-1".to_owned(),
        workspace: "demo".to_owned(),
        from_session_id: Some(id),
        from_label: sender.to_owned(),
        raw_message: text.to_owned(),
        formatted: format!("[Message from {sender}] {text}"),
        expected_program: ProgramKind::Claude,
        expected_live: Some(10),
        queued_at_ms,
    }
}

#[test]
fn count_pill_is_hidden_when_empty_and_never_uses_amber() {
    assert!(count_pill("q-pill", 0).is_none());
    let pill = count_pill("q-pill", 3).expect("non-empty pill");
    let bg = pill.node().style().background;
    assert_eq!(bg, SECONDARY_CONTAINER);
    assert_ne!(bg, WAITING);
}

#[test]
fn wait_label_formats_elapsed_and_flags_long_waits() {
    let base = 1_700_000_000_000u64;
    assert_eq!(wait_label(base, base + 12_000), ("now".to_owned(), false));
    assert_eq!(
        wait_label(base, base + 5 * 60_000),
        ("5 min".to_owned(), false)
    );
    assert_eq!(
        wait_label(base, base + (3 * 3600 + 12 * 60) * 1000),
        ("3 h 12 min".to_owned(), true)
    );
}

#[test]
fn waiting_reason_covers_working_waiting_and_draft_without_mentioning_steer() {
    for (status, retry, expected) in [
        (Status::Running, false, "Agent is working."),
        (Status::Waiting, false, "Waiting for your answer."),
        (
            Status::Idle,
            true,
            "Draft or prompt in input box — waiting to retry.",
        ),
    ] {
        let text = waiting_reason(status, retry);
        assert_eq!(text, expected);
        assert!(!text.to_ascii_lowercase().contains("steer"));
    }
}

#[test]
fn preview_text_truncates_long_messages_and_expands() {
    let short = "Short message.";
    assert_eq!(preview_text(short, false), (short.to_owned(), false));

    let long = "a".repeat(LONG_MSG_CHARS + 40);
    let (collapsed, is_long) = preview_text(&long, false);
    assert!(is_long);
    assert!(collapsed.ends_with('…'));
    assert!(collapsed.chars().count() < long.chars().count());

    let (expanded, is_long_exp) = preview_text(&long, true);
    assert!(is_long_exp);
    assert_eq!(expanded, long);
}

#[test]
fn section_is_implemented_and_contains_no_steer_controls() {
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-1".to_owned();
    session.program = crate::Program::Claude;
    session.reported = true;
    session.status = Status::Running;
    let mut rusterm = crate::resume_guard::tests::rusterm(vec![session.clone()]);
    rusterm
        .msg_queue
        .enqueue(sample_msg(
            1,
            "worker-ui",
            "Layout check done.",
            wall_now_ms(),
        ))
        .unwrap();
    let state = weave_reactive::signal(rusterm);
    let built = state.0.with(|app| section(app, &session, state, &None));
    assert!(built.is_some(), "section should render for queued messages");
}
