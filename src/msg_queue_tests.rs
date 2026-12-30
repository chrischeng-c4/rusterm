use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use super::*;

fn sample(id: u64, tab_id: &str, from: Option<SessionId>, text: &str) -> QueuedMsg {
    QueuedMsg {
        id,
        profile_id: "default".to_owned(),
        tab_id: tab_id.to_owned(),
        workspace: "demo".to_owned(),
        from_session_id: from,
        from_label: format!("sender-{}", from.unwrap_or(0)),
        raw_message: text.to_owned(),
        formatted: format!("[Message from sender] {text}"),
        expected_program: ProgramKind::Claude,
        expected_live: Some(10),
        queued_at_ms: 1_700_000_000_000 + id,
    }
}

fn idle_claude() -> TabState {
    TabState {
        exists: true,
        program: Program::Claude,
        reported: true,
        status: Status::Idle,
        exited: false,
        live: Some(10),
    }
}

#[test]
fn idle_and_shell_send_now_while_busy_and_waiting_queue() {
    let mut q = MsgQueue::default();
    assert!(!q.should_queue("t1", Program::Claude, true, Status::Idle));
    assert!(!q.should_queue("t1", Program::Claude, true, Status::Done));
    assert!(q.should_queue("t1", Program::Claude, true, Status::Running));
    assert!(q.should_queue("t1", Program::Claude, true, Status::Waiting));
    // Shell and non-reporting programs keep immediate behavior.
    assert!(!q.should_queue("t1", Program::Shell, false, Status::Idle));
    assert!(!q.should_queue("t1", Program::Claude, false, Status::Running));
    // Once a message is already queued, later arrivals queue behind it to preserve FIFO.
    q.enqueue(sample(1, "t1", Some(1), "first")).unwrap();
    assert!(q.should_queue("t1", Program::Claude, true, Status::Idle));
}

#[test]
fn start_gap_blocks_second_message_until_agent_starts_and_finishes_or_times_out() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "t1", Some(1), "one")).unwrap();
    q.enqueue(sample(2, "t1", Some(2), "two")).unwrap();

    // First message leaves when idle.
    let first = q.next_action("t1", idle_claude(), now);
    assert!(matches!(first, QueueAction::Deliver(m) if m.id == 1));
    q.finish_delivery("t1", true, false, now, Duration::from_secs(30), RETRY_DELAY);

    // Still Idle 1 second later (start gap): second message MUST NOT go out.
    assert_eq!(
        q.next_action("t1", idle_claude(), now + Duration::from_secs(1)),
        QueueAction::None
    );

    // Agent reports Running -> gap marked Started; still must wait while Running.
    assert_eq!(
        q.observe_status("t1", Status::Running, now + Duration::from_secs(2)),
        Some(GapOutcome::Started)
    );
    let mut running = idle_claude();
    running.status = Status::Running;
    assert_eq!(
        q.next_action("t1", running, now + Duration::from_secs(3)),
        QueueAction::None
    );

    // Agent ends turn (Done) -> now second message goes out.
    let mut done = idle_claude();
    done.status = Status::Done;
    let second = q.next_action("t1", done, now + Duration::from_secs(5));
    assert!(matches!(second, QueueAction::Deliver(m) if m.id == 2));
}

#[test]
fn start_gap_timeout_is_explicit_and_does_not_resend_first_message() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "t1", Some(1), "one")).unwrap();
    q.enqueue(sample(2, "t1", Some(2), "two")).unwrap();

    assert!(matches!(
        q.next_action("t1", idle_claude(), now),
        QueueAction::Deliver(m) if m.id == 1
    ));
    q.finish_delivery("t1", true, false, now, Duration::from_secs(10), RETRY_DELAY);

    // Before deadline: quiet.
    assert_eq!(
        q.next_action("t1", idle_claude(), now + Duration::from_secs(9)),
        QueueAction::None
    );
    // At deadline: reports explicit GapTimedOut (never resends id 1).
    assert_eq!(
        q.next_action("t1", idle_claude(), now + Duration::from_secs(10)),
        QueueAction::GapTimedOut
    );
    // Subsequent check can hand over id 2, not id 1.
    assert!(matches!(
        q.next_action("t1", idle_claude(), now + Duration::from_secs(11)),
        QueueAction::Deliver(m) if m.id == 2
    ));
}

#[test]
fn retryable_block_keeps_message_queued_and_backs_off() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "t1", Some(1), "hello")).unwrap();

    assert!(matches!(
        q.next_action("t1", idle_claude(), now),
        QueueAction::Deliver(_)
    ));
    // Blocked by draft or question (retryable = true).
    q.finish_delivery(
        "t1",
        false,
        true,
        now,
        START_GAP_LIMIT,
        Duration::from_secs(2),
    );
    assert_eq!(q.list_for_tab("t1").len(), 1);
    assert_eq!(
        q.next_action("t1", idle_claude(), now + Duration::from_secs(1)),
        QueueAction::None
    );
    assert!(matches!(
        q.next_action("t1", idle_claude(), now + Duration::from_secs(2)),
        QueueAction::Deliver(m) if m.id == 1
    ));
}

#[test]
fn fifo_order_from_two_senders_no_duplicates_no_loss() {
    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "t1", Some(1), "a1")).unwrap();
    q.enqueue(sample(2, "t1", Some(2), "b1")).unwrap();
    q.enqueue(sample(3, "t1", Some(1), "a2")).unwrap();

    let ids: Vec<u64> = q.list_for_tab("t1").iter().map(|m| m.id).collect();
    assert_eq!(ids, vec![1, 2, 3]);
    assert_eq!(q.take_next_for_tab("t1").unwrap().id, 1);
    assert_eq!(q.take_next_for_tab("t1").unwrap().id, 2);
    assert_eq!(q.take_next_for_tab("t1").unwrap().id, 3);
    assert!(q.take_next_for_tab("t1").is_none());
}

#[test]
fn tab_close_program_change_and_exit_fail_queued_messages() {
    let now = Instant::now();
    for (label, state) in [
        (
            "closed",
            TabState {
                exists: false,
                ..idle_claude()
            },
        ),
        (
            "program_changed",
            TabState {
                program: Program::Codex,
                ..idle_claude()
            },
        ),
        (
            "exited_to_shell",
            TabState {
                program: Program::Shell,
                exited: true,
                ..idle_claude()
            },
        ),
    ] {
        let mut q = MsgQueue::default();
        q.enqueue(sample(1, "t1", Some(1), "secret")).unwrap();
        let action = q.next_action("t1", state, now);
        assert!(
            matches!(action, QueueAction::FailTab { ref messages, .. } if messages.len() == 1),
            "expected FailTab for {label}, got {action:?}"
        );
        assert!(q.list_for_tab("t1").is_empty());
    }
}

#[test]
fn restart_handoff_uses_0600_and_deletes_file_after_read() {
    let dir = std::env::temp_dir().join(format!("rusterm-mq-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut q = MsgQueue::default();
    q.enqueue(sample(7, "tab-a", Some(1), "first")).unwrap();
    q.enqueue(sample(8, "tab-a", Some(2), "second")).unwrap();
    q.save_for_restart(&dir).unwrap();

    let path = dir.join(RESTART_FILE);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "restart handoff file must be 0600");

    let mut restored = MsgQueue::default();
    let loaded = restored.load_after_restart(&dir);
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].id, 7);
    assert_eq!(loaded[1].id, 8);
    assert!(!path.exists(), "handoff file must be deleted after reading");

    // Reading again yields nothing (no duplicate delivery).
    assert!(restored.load_after_restart(&dir).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn withdraw_checks_sender_and_next_does_not_duplicate() {
    let mut q = MsgQueue::default();
    q.enqueue(sample(10, "t1", Some(1), "from-one")).unwrap();
    q.enqueue(sample(11, "t1", Some(2), "from-two")).unwrap();

    assert_eq!(q.withdraw(10, Some(2)), Err(WithdrawError::NotSender));
    assert_eq!(q.withdraw(10, Some(1)).unwrap().id, 10);
    assert_eq!(q.withdraw(10, Some(1)), Err(WithdrawError::NotFound));

    // Only id 11 remains for `msg next`.
    assert_eq!(q.take_next_for_tab("t1").unwrap().id, 11);
    assert!(q.take_next_for_tab("t1").is_none());
}

#[test]
fn limits_reject_too_many_and_too_large_and_empty_queue_has_no_wake() {
    let mut q = MsgQueue::default();
    assert!(q.next_wake_at().is_none());

    let too_big = "x".repeat(MAX_MESSAGE_BYTES + 1);
    assert_eq!(
        q.enqueue(sample(1, "t1", Some(1), &too_big)),
        Err(EnqueueError::TooLarge)
    );
    for i in 1..=(MAX_QUEUED_PER_TAB as u64) {
        q.enqueue(sample(i, "t1", Some(1), "ok")).unwrap();
    }
    assert_eq!(
        q.enqueue(sample(999, "t1", Some(1), "overflow")),
        Err(EnqueueError::TooMany)
    );
}
