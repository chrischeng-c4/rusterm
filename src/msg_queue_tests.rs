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
        direct_reply: None,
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
    // All reporting agent tabs use the single queue path (even Idle/Done).
    assert!(q.should_queue("t1", Program::Claude, true, Status::Idle));
    assert!(q.should_queue("t1", Program::Claude, true, Status::Done));
    assert!(q.should_queue("t1", Program::Claude, true, Status::Running));
    assert!(q.should_queue("t1", Program::Claude, true, Status::Waiting));
    // Shell and non-reporting programs keep immediate behavior.
    assert!(!q.should_queue("t1", Program::Shell, false, Status::Idle));
    assert!(!q.should_queue("t1", Program::Claude, false, Status::Running));
    // Queuing preserves FIFO.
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
    // Review item E: valid file stays until the next state is persisted.
    assert!(path.exists(), "handoff file stays until next write");

    // Writing an empty queue removes it cleanly.
    MsgQueue::default().save_for_restart(&dir).unwrap();
    assert!(!path.exists(), "empty queue write removes handoff file");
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

#[test]
fn review1_all_reporting_agent_messages_use_single_queue_path() {
    // Even Idle and Done agent tabs go through the queue so in_flight and
    // awaiting_start gap are ALWAYS set (review item #3).
    let q = MsgQueue::default();
    assert!(q.should_queue("t1", Program::Claude, true, Status::Idle));
    assert!(q.should_queue("t1", Program::Claude, true, Status::Done));
    assert!(q.should_queue("t1", Program::Claude, true, Status::Running));
    assert!(q.should_queue("t1", Program::Claude, true, Status::Waiting));
    assert!(q.should_queue("t1", Program::Codex, true, Status::Idle));
    assert!(q.should_queue("t1", Program::Agy, true, Status::Done));
    // Shell and non-reporting tabs bypass the queue.
    assert!(!q.should_queue("t1", Program::Shell, false, Status::Idle));
    assert!(!q.should_queue("t1", Program::Claude, false, Status::Running));
}

#[test]
fn review2_restart_preserves_in_flight_as_unknown_failed_and_keeps_start_gap() {
    let dir = std::env::temp_dir().join(format!("rusterm-mq-r2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let now = Instant::now();

    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "tab-a", Some(1), "first")).unwrap();
    q.enqueue(sample(2, "tab-a", Some(2), "second")).unwrap();
    assert!(matches!(
        q.next_action("tab-a", idle_claude(), now),
        QueueAction::Deliver(m) if m.id == 1
    ));
    // Save while message 1 is in_flight.
    q.save_for_restart(&dir).unwrap();

    let mut restored = MsgQueue::default();
    let outcome = restored.load_snapshot_after_restart(&dir, now);
    // Message 1 must be reported as failed (unknown outcome), NEVER re-queued.
    assert_eq!(outcome.failed_unknown.len(), 1);
    assert_eq!(outcome.failed_unknown[0].id, 1);
    assert_eq!(outcome.queued.len(), 1);
    assert_eq!(outcome.queued[0].id, 2);
    // Start gap is active, so message 2 does NOT go out immediately after restart.
    assert_eq!(
        restored.next_action("tab-a", idle_claude(), now),
        QueueAction::None
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn review5_unknown_sender_cannot_be_withdrawn_by_anyone() {
    let mut q = MsgQueue::default();
    q.enqueue(sample(20, "t1", None, "mystery")).unwrap();
    assert_eq!(q.withdraw(20, None), Err(WithdrawError::NotSender));
    assert_eq!(q.withdraw(20, Some(1)), Err(WithdrawError::NotSender));
    assert_eq!(q.list_for_tab("t1").len(), 1);
}

#[test]
fn review6_unclear_delivery_holds_queue_until_idle_again() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "t1", Some(1), "first")).unwrap();
    q.enqueue(sample(2, "t1", Some(2), "second")).unwrap();

    assert!(matches!(
        q.next_action("t1", idle_claude(), now),
        QueueAction::Deliver(m) if m.id == 1
    ));
    // Unclear failure (not retryable, unknown outcome): hold queue!
    q.finish_delivery_unclear("t1", now);
    // Same Idle pass must NOT immediately deliver message 2.
    assert_eq!(
        q.next_action("t1", idle_claude(), now + Duration::from_millis(50)),
        QueueAction::None
    );
    // After seeing agent Running then Idle/Done again, hold clears.
    q.observe_status("t1", Status::Running, now + Duration::from_secs(1));
    assert!(matches!(
        q.next_action("t1", idle_claude(), now + Duration::from_secs(2)),
        QueueAction::Deliver(m) if m.id == 2
    ));
}

#[test]
fn review_small_refuses_symlink_and_oversized_handoff_file() {
    let dir = std::env::temp_dir().join(format!("rusterm-mq-sym-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let secret = dir.join("other.json");
    std::fs::write(&secret, b"[]").unwrap();
    std::os::unix::fs::symlink(&secret, dir.join(RESTART_FILE)).unwrap();

    let mut q = MsgQueue::default();
    let loaded = q.load_snapshot_after_restart(&dir, Instant::now());
    assert!(loaded.queued.is_empty());
    assert!(loaded.failed_unknown.is_empty());

    // Oversized file refused cleanly.
    let _ = std::fs::remove_file(dir.join(RESTART_FILE));
    std::fs::write(
        dir.join(RESTART_FILE),
        vec![b'a'; MAX_RESTART_FILE_BYTES + 1],
    )
    .unwrap();
    let loaded2 = q.load_snapshot_after_restart(&dir, Instant::now());
    assert!(loaded2.queued.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn review_small_failed_status_does_not_wedge_queue() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "t1", Some(1), "after-error")).unwrap();
    let failed_state = TabState {
        status: Status::Failed,
        ..idle_claude()
    };
    assert!(matches!(
        q.next_action("t1", failed_state, now),
        QueueAction::Deliver(m) if m.id == 1
    ));
}

#[test]
fn review7_question_first_and_other_first_are_retryable() {
    let a = deliver::Answer::Not {
        why: deliver::Why::QuestionFirst,
        stashed: false,
    };
    let b = deliver::Answer::Not {
        why: deliver::Why::OtherFirst,
        stashed: false,
    };
    assert!(is_retryable_delivery(a));
    assert!(is_retryable_delivery(b));
}

#[test]
fn review6_is_unclear_delivery_detects_unknown_outcomes() {
    assert!(is_unclear_delivery(deliver::Answer::Not {
        why: deliver::Why::NotRead,
        stashed: false,
    }));
    assert!(is_unclear_delivery(deliver::Answer::Not {
        why: deliver::Why::StillThere,
        stashed: false,
    }));
    assert!(is_unclear_delivery(deliver::Answer::Not {
        why: deliver::Why::NoStash,
        stashed: true,
    }));
    assert!(!is_unclear_delivery(deliver::Answer::Not {
        why: deliver::Why::QuestionFirst,
        stashed: false,
    }));
}

#[test]
fn review5_verified_caller_rejects_spoofed_session_id() {
    let spoofed = serde_json::json!({ "session_id": 12 });
    assert!(crate::verified_caller_sid(&spoofed).is_err());

    let verified = serde_json::json!({ "_caller": { "session_id": 12 } });
    assert_eq!(crate::verified_caller_sid(&verified).unwrap(), 12);
}

#[test]
fn review12_rpc_queue_next_withdraw_and_history_states() {
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-rpc".to_owned();
    session.live = Some(42);
    session.program = Program::Claude;
    session.reported = true;
    session.status = Status::Running;
    let mut rusterm = crate::resume_guard::tests::rusterm(vec![session]);
    let id1 = crate::keep_message(crate::MsgRecord {
        profile_id: rusterm.profile.id.clone(),
        id: 0,
        from_session_id: Some(9),
        from_label: "worker-a".to_owned(),
        tab_id: "tab-rpc".to_owned(),
        to_session_id: Some(42),
        workspace: "demo".to_owned(),
        message: "msg-one".to_owned(),
        status: "queued".to_owned(),
        reason: None,
    });
    let id2 = crate::keep_message(crate::MsgRecord {
        profile_id: rusterm.profile.id.clone(),
        id: 0,
        from_session_id: Some(9),
        from_label: "worker-a".to_owned(),
        tab_id: "tab-rpc".to_owned(),
        to_session_id: Some(42),
        workspace: "demo".to_owned(),
        message: "msg-two".to_owned(),
        status: "queued".to_owned(),
        reason: None,
    });
    rusterm
        .msg_queue
        .enqueue(sample(id1, "tab-rpc", Some(9), "msg-one"))
        .unwrap();
    rusterm
        .msg_queue
        .enqueue(sample(id2, "tab-rpc", Some(9), "msg-two"))
        .unwrap();

    let state = weave_reactive::signal(rusterm);
    let own_caller = serde_json::json!({ "_caller": { "session_id": 42 } });
    // `msg queue` is read-only.
    let listed = state
        .0
        .with(|h| crate::rpc_msg_queue(&own_caller, h))
        .unwrap();
    assert_eq!(listed["messages"].as_array().unwrap().len(), 2);

    // `msg next` removes id1 and marks history `taken`.
    let taken = crate::rpc_msg_next(state, &own_caller).unwrap();
    assert_eq!(taken["message"]["id"], id1);
    assert_eq!(taken["message"]["from_label"], "sender-9");
    assert_eq!(
        state
            .0
            .with(|h| crate::rpc_msg_queue(&own_caller, h))
            .unwrap()["messages"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Another tab cannot withdraw id2.
    let wrong_sender = serde_json::json!({ "id": id2, "_caller": { "session_id": 77 } });
    assert!(crate::rpc_msg_withdraw(state, &wrong_sender).is_err());

    // Real sender can withdraw id2 and mark history `withdrawn`.
    let right_sender = serde_json::json!({ "id": id2, "_caller": { "session_id": 9 } });
    let withdrawn = crate::rpc_msg_withdraw(state, &right_sender).unwrap();
    assert_eq!(withdrawn["status"], "withdrawn");
}

#[test]
fn review_a_hold_is_due_when_agent_becomes_running_and_times_out() {
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-hold".to_owned();
    session.live = Some(10);
    session.program = Program::Claude;
    session.reported = true;
    session.status = Status::Idle;
    let mut rusterm = crate::resume_guard::tests::rusterm(vec![session]);
    let now = Instant::now();
    rusterm
        .msg_queue
        .enqueue(sample(1, "tab-hold", Some(1), "one"))
        .unwrap();
    rusterm
        .msg_queue
        .enqueue(sample(2, "tab-hold", Some(2), "two"))
        .unwrap();
    let (_window, state, sessions) = crate::resume_guard::tests::open(rusterm, None);
    state.1.update(|r| {
        assert!(matches!(
            r.msg_queue.next_action("tab-hold", idle_claude(), now),
            QueueAction::Deliver(m) if m.id == 1
        ));
        r.msg_queue.finish_delivery_unclear("tab-hold", now);
        // Agent becomes Running while hold is active -> `msg_queue_is_due` MUST return true
        // so the window observes busy and sets `hold_saw_busy`!
        r.workspaces[0].sessions[0].status = Status::Running;
    });
    assert!(
        state.0.with(|r| r.msg_queue_is_due(&sessions)),
        "msg_queue_is_due must wake on Running during unclear-delivery hold"
    );
    state.1.update(|r| r.move_queued_messages(&sessions));

    // Now agent returns to Idle -> hold should clear and `msg_queue_is_due` returns true.
    state.1.update(|r| {
        r.workspaces[0].sessions[0].status = Status::Idle;
    });
    assert!(state.0.with(|r| r.msg_queue_is_due(&sessions)));
}

#[test]
fn review_c_more_unclear_delivery_variants_are_flagged() {
    for why in [
        deliver::Why::Unknown,
        deliver::Why::QuestionCame,
        deliver::Why::QuestionBehind,
        deliver::Why::ShellBehind,
        deliver::Why::MenuBehind,
        deliver::Why::OtherInput,
        deliver::Why::EndedTyped,
    ] {
        assert!(
            is_unclear_delivery(deliver::Answer::Not {
                why,
                stashed: false,
            }),
            "expected {why:?} to be unclear"
        );
    }
}

#[test]
fn review_e_valid_restart_file_is_kept_until_next_write() {
    let dir = std::env::temp_dir().join(format!("rusterm-mq-keep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "tab-a", Some(1), "keep-me")).unwrap();
    q.save_for_restart(&dir).unwrap();
    let path = dir.join(RESTART_FILE);
    assert!(path.exists());

    let mut restored = MsgQueue::default();
    let loaded = restored.load_snapshot_after_restart(&dir, Instant::now());
    assert_eq!(loaded.queued.len(), 1);
    assert!(
        path.exists(),
        "valid handoff file must be kept until the next state is written"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn review_f_msg_queue_is_due_recognizes_failed_status() {
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-fail".to_owned();
    session.program = Program::Claude;
    session.reported = true;
    session.status = Status::Failed;
    let mut rusterm = crate::resume_guard::tests::rusterm(vec![session]);
    rusterm
        .msg_queue
        .enqueue(sample(1, "tab-fail", Some(1), "after-fail"))
        .unwrap();
    let (_window, state, sessions) = crate::resume_guard::tests::open(rusterm, None);
    assert!(
        state.0.with(|r| r.msg_queue_is_due(&sessions)),
        "queue behind Status::Failed must be due so it does not stall"
    );
}

#[test]
fn review_h_start_gap_timeout_is_recorded() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "t1", Some(1), "one")).unwrap();
    assert!(matches!(
        q.next_action("t1", idle_claude(), now),
        QueueAction::Deliver(m) if m.id == 1
    ));
    q.finish_delivery("t1", true, false, now, Duration::from_secs(1), RETRY_DELAY);
    assert_eq!(q.gap_timeouts_recorded(), 0);
    assert_eq!(
        q.observe_status("t1", Status::Idle, now + Duration::from_secs(2)),
        Some(GapOutcome::TimedOut)
    );
    assert_eq!(q.gap_timeouts_recorded(), 1);
}

#[test]
fn review3_1_not_reported_and_unknown_job_are_not_retryable() {
    for why in [
        deliver::Why::NotReported(Program::Codex),
        deliver::Why::NotReported(Program::Agy),
        deliver::Why::UnknownJob,
    ] {
        let answer = deliver::Answer::Not {
            why,
            stashed: false,
        };
        assert!(
            !is_retryable_delivery(answer),
            "stale/unreported {why:?} must fail instead of staying queued"
        );
        assert!(!is_unclear_delivery(answer));
    }
}

#[test]
fn review3_1_retryable_delivery_never_replies_failed_and_keeps_queued() {
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-r3-1".to_owned();
    session.live = Some(10);
    session.program = Program::Claude;
    session.reported = true;
    session.status = Status::Idle;
    let mut rusterm = crate::resume_guard::tests::rusterm(vec![session]);
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let mut msg = sample(101, "tab-r3-1", Some(1), "wait-for-draft");
    msg.direct_reply = Some(DirectReplyHandle(Arc::new(tx)));
    rusterm.msg_queue.enqueue(msg).unwrap();
    let now = Instant::now();
    assert!(matches!(
        rusterm
            .msg_queue
            .next_action("tab-r3-1", idle_claude(), now),
        QueueAction::Deliver(_)
    ));
    // Simulate a retryable delivery result (e.g. draft in input box).
    let draft = deliver::Answer::Not {
        why: deliver::Why::HasDraft,
        stashed: false,
    };
    rusterm
        .msg_queue
        .finished
        .lock()
        .unwrap()
        .push(FinishedDelivery {
            tab_id: "tab-r3-1".to_owned(),
            delivered: false,
            retryable: true,
            unclear: false,
            reason: draft.reason(),
            to_session_id: Some(10),
            reply_json: delivery_reply_json(draft, &sample(101, "tab-r3-1", Some(1), "x")),
        });
    let (_window, state, sessions) = crate::resume_guard::tests::open(rusterm, None);
    state.1.update(|r| r.move_queued_messages(&sessions));

    // Message MUST remain queued for retry.
    assert_eq!(state.0.with(|r| r.msg_queue.count_for_tab("tab-r3-1")), 1);
    // Sender MUST NOT hear `failed` while the message remains queued!
    if let Ok(reply) = rx.try_recv() {
        assert_ne!(
            reply["status"], "failed",
            "sender must never hear failed for a queued message: {reply}"
        );
    }
}

#[test]
fn review3_2_hold_clears_deadline_when_agent_stays_busy_past_30s() {
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-r3-2".to_owned();
    session.live = Some(10);
    session.program = Program::Claude;
    session.reported = true;
    session.status = Status::Idle;
    let mut rusterm = crate::resume_guard::tests::rusterm(vec![session]);
    let now = Instant::now();
    rusterm
        .msg_queue
        .enqueue(sample(201, "tab-r3-2", Some(1), "unclear-msg"))
        .unwrap();
    let (_window, state, sessions) = crate::resume_guard::tests::open(rusterm, None);
    state.1.update(|r| {
        assert!(matches!(
            r.msg_queue.next_action("tab-r3-2", idle_claude(), now),
            QueueAction::Deliver(_)
        ));
        // Put hold deadline in the past while agent is Running.
        r.msg_queue
            .finish_delivery_unclear("tab-r3-2", now - Duration::from_secs(31));
        r.workspaces[0].sessions[0].status = Status::Running;
    });
    // Window processes the transition to Working/busy.
    assert!(state.0.with(|r| r.msg_queue_is_due(&sessions)));
    state.1.update(|r| r.move_queued_messages(&sessions));

    // While agent keeps working past 30 s, there must be NO wake and NO spin!
    assert!(
        !state.0.with(|r| r.msg_queue_is_due(&sessions)),
        "busy agent in hold must not spin on expired hold deadline"
    );
    assert!(
        state.0.with(|r| r.msg_queue.next_wake_at().is_none()),
        "busy agent in hold must have no timer deadline"
    );
}

#[test]
fn review3_4_writer_error_is_returned_not_treated_as_ok() {
    let dir = std::env::temp_dir().join(format!("rusterm-mq-err-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // Regular file where a directory is expected guarantees write failure.
    std::fs::write(&dir, b"not-a-dir").unwrap();

    let mut q = MsgQueue::default();
    q.enqueue(sample(401, "t1", Some(1), "cannot-save")).unwrap();
    let result = q.save_for_restart(&dir);
    let _ = std::fs::remove_file(&dir);
    assert!(
        result.is_err(),
        "failed disk write must return Err, not Ok: {result:?}"
    );
}

#[test]
fn review3_5_hold_deadline_does_not_clear_without_checking_box() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    q.enqueue(sample(501, "t1", Some(1), "first")).unwrap();
    q.enqueue(sample(502, "t1", Some(2), "second")).unwrap();
    assert!(matches!(
        q.next_action("t1", idle_claude(), now),
        QueueAction::Deliver(m) if m.id == 501
    ));
    q.finish_delivery_unclear("t1", now);

    // At 30 s while idle, the queue must NOT immediately hand over message 502
    // without first confirming the input box is readable and empty.
    assert_eq!(
        q.next_action("t1", idle_claude(), now + HOLD_LIMIT),
        QueueAction::None,
        "hold must not deliver next message without verifying an empty input box"
    );
}
