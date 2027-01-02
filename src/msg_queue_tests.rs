use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::*;
use crate::deliver::For;
use crate::terminal::{ExitStatus, LogicalLine, ProgramStatus, Prompt, SearchMatch, Snapshot};
use crate::transport::{
    ClearDone, CopyDone, FollowDone, Hold, MakeSteps, SearchDone, SentDone, SessionTransport,
};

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
        turn_over: false,
    }
}

fn start_next(q: &mut MsgQueue, tab_id: &str, state: TabState, now: Instant) -> Option<QueuedMsg> {
    let effects = q.apply_event(tab_id, StepEvent::Tick, state, now);
    let saved = effects.into_iter().find_map(|eff| match eff {
        StepEffect::SaveForHandover(msg) => Some(msg),
        _ => None,
    })?;
    let next_effs = q.apply_event(
        tab_id,
        StepEvent::Saved {
            msg_id: saved.id,
            result: Ok(()),
        },
        state,
        now,
    );
    next_effs.into_iter().find_map(|eff| match eff {
        StepEffect::StartDelivery(msg) => Some(msg),
        _ => None,
    })
}

fn finish_delivered(q: &mut MsgQueue, tab_id: &str, msg: &QueuedMsg, now: Instant) {
    q.apply_event(
        tab_id,
        StepEvent::Delivered {
            msg_id: msg.id,
            delivered: true,
            retryable: false,
            unclear: false,
            reason: None,
            to_session_id: Some(10),
            reply_json: serde_json::json!({ "status": "delivered", "id": msg.id }),
        },
        idle_claude(),
        now,
    );
}

fn finish_unclear(q: &mut MsgQueue, tab_id: &str, msg: &QueuedMsg, now: Instant) {
    q.apply_event(
        tab_id,
        StepEvent::Delivered {
            msg_id: msg.id,
            delivered: false,
            retryable: false,
            unclear: true,
            reason: Some(RESULT_UNKNOWN.to_owned()),
            to_session_id: Some(10),
            reply_json: failed_reply_json(msg, Some(10), RESULT_UNKNOWN, true),
        },
        idle_claude(),
        now,
    );
}

fn temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{}", std::process::id(), now_ms()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct FakeTransport {
    calls: AtomicUsize,
    working: AtomicBool,
    flip_working_after_first: bool,
    answer: deliver::Answer,
}

impl SessionTransport for FakeTransport {
    fn write_user(&self, _: &[u8]) -> std::io::Result<()> {
        Ok(())
    }
    fn send_control_input(&self, _: &str, _: bool) -> std::io::Result<()> {
        Ok(())
    }
    fn resize(&self, _: u16, _: u16, _: u16, _: u16) -> std::io::Result<()> {
        Ok(())
    }
    fn scroll(&self, _: i32) {}
    fn scroll_to_bottom(&self) {}
    fn snapshot(&self) -> Arc<Snapshot> {
        Arc::new(crate::terminal::snapshot_from_vt(80, 24, b""))
    }
    fn fresh_snapshot(&self) -> std::io::Result<Arc<Snapshot>> {
        Ok(self.snapshot())
    }
    fn tail_lines(&self, _: usize) -> Vec<String> {
        Vec::new()
    }
    fn text_between(&self, _: crate::terminal::Position, _: crate::terminal::Position) -> String {
        String::new()
    }
    fn copy_between(
        &self,
        _: crate::terminal::Position,
        _: crate::terminal::Position,
        done: CopyDone,
    ) {
        done(Some(String::new()));
    }
    fn program_status(&self) -> (Option<ExitStatus>, Option<ProgramStatus>) {
        let state = if self.working.load(Ordering::Acquire) {
            State::Working
        } else {
            State::Idle
        };
        (
            None,
            Some(ProgramStatus {
                state,
                app: Some("claude-code".to_owned()),
                kind: None,
                title: None,
                message: None,
                progress: None,
                subtasks: 0,
                job: None,
            }),
        )
    }
    fn acknowledge_status(&self) {}
    fn prompt(&self) -> Prompt {
        Prompt::Busy
    }
    fn type_at_prompt(&self, _: &str) -> std::io::Result<Prompt> {
        Ok(Prompt::Busy)
    }
    fn pid(&self) -> Option<u32> {
        None
    }
    fn terminate(&self) {}
    fn wait(&self) {}
    fn user_input_seq(&self) -> u64 {
        0
    }
    fn user_keys(&self) -> u64 {
        0
    }
    fn turn_marks(&self) -> crate::turn_over::TurnMarks {
        crate::turn_over::TurnMarks::default()
    }
    fn note_user_key(&self) {}
    fn search(&self, _: &str, done: SearchDone) {
        done(Some(Vec::new()));
    }
    fn scroll_to_match(&self, _: &str, _: SearchMatch) -> Option<SearchMatch> {
        None
    }
    fn clear_scrollback(&self) -> bool {
        false
    }
    fn follow_match(&self, _: &str, _: SearchMatch, done: FollowDone) {
        done(None);
    }
    fn clear_later(&self, done: ClearDone) {
        done(false);
    }
    fn write_checked(&self, _: usize, _: MakeSteps, done: SentDone) -> std::io::Result<()> {
        done(false);
        Ok(())
    }
    fn deliver(&self, _: Message) -> deliver::Answer {
        let n = self.calls.fetch_add(1, Ordering::AcqRel);
        if self.flip_working_after_first && n == 0 {
            self.working.store(true, Ordering::Release);
        }
        self.answer
    }
    fn hold_input(&self, _: Hold) {}
    fn drop_input(&self) {}
    fn flush(&self, _: Instant) -> bool {
        true
    }
    fn logical_line(&self, _: usize) -> Option<LogicalLine> {
        None
    }
    fn set_shown(&self, _: bool) {}
    fn sync_state(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn is_current(&self) -> bool {
        true
    }
    fn last_keys(&self) -> LastKeys {
        LastKeys::default()
    }
}

#[test]
fn idle_and_shell_send_now_while_busy_and_waiting_queue() {
    let mut q = MsgQueue::default();
    assert!(q.should_queue("t1", Program::Claude, true, Status::Idle));
    assert!(q.should_queue("t1", Program::Claude, true, Status::Done));
    assert!(q.should_queue("t1", Program::Claude, true, Status::Running));
    assert!(q.should_queue("t1", Program::Claude, true, Status::Waiting));
    assert!(!q.should_queue("t1", Program::Shell, false, Status::Idle));
    assert!(!q.should_queue("t1", Program::Claude, false, Status::Running));
    q.enqueue(sample(1, "t1", Some(1), "first")).unwrap();
    assert!(q.should_queue("t1", Program::Claude, true, Status::Idle));
}

#[test]
fn start_gap_blocks_second_message_until_agent_starts_and_finishes_or_times_out() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "t1", Some(1), "one")).unwrap();
    q.enqueue(sample(2, "t1", Some(2), "two")).unwrap();

    let first = start_next(&mut q, "t1", idle_claude(), now).expect("first starts");
    assert_eq!(first.id, 1);
    finish_delivered(&mut q, "t1", &first, now);
    assert!(matches!(q.phase_of("t1"), Phase::AwaitStart { .. }));

    // Still Idle 1 second later (start gap): second message MUST NOT go out.
    assert!(start_next(&mut q, "t1", idle_claude(), now + Duration::from_secs(1)).is_none());

    // Agent reports Running -> Working (clears deadline).
    let running = TabState {
        status: Status::Running,
        ..idle_claude()
    };
    assert!(q
        .apply_event("t1", StepEvent::Tick, running, now + Duration::from_secs(2))
        .is_empty());
    assert_eq!(q.phase_of("t1"), Phase::Working);
    assert!(q.next_wake_at().is_none());
    assert!(start_next(&mut q, "t1", running, now + Duration::from_secs(3)).is_none());

    // Agent ends turn (Done) -> Ready, then second message starts.
    let done = TabState {
        status: Status::Done,
        ..idle_claude()
    };
    q.apply_event("t1", StepEvent::Tick, done, now + Duration::from_secs(5));
    assert_eq!(q.phase_of("t1"), Phase::Ready);
    let second =
        start_next(&mut q, "t1", done, now + Duration::from_secs(5)).expect("second starts");
    assert_eq!(second.id, 2);
}

#[test]
fn start_gap_timeout_is_explicit_and_does_not_resend_first_message() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "t1", Some(1), "one")).unwrap();
    q.enqueue(sample(2, "t1", Some(2), "two")).unwrap();

    let first = start_next(&mut q, "t1", idle_claude(), now).unwrap();
    assert_eq!(first.id, 1);
    finish_delivered(&mut q, "t1", &first, now);

    // Before deadline: quiet.
    assert!(q
        .apply_event(
            "t1",
            StepEvent::Tick,
            idle_claude(),
            now + START_GAP_LIMIT - Duration::from_secs(1)
        )
        .is_empty());
    // At deadline: explicit LogGapTimeout, phase -> Ready, never resends id 1.
    let effs = q.apply_event("t1", StepEvent::Tick, idle_claude(), now + START_GAP_LIMIT);
    assert_eq!(effs, vec![StepEffect::LogGapTimeout]);
    assert_eq!(q.gap_timeouts_recorded(), 1);
    assert_eq!(q.phase_of("t1"), Phase::Ready);
    // Next message is id 2, not id 1.
    let second = start_next(&mut q, "t1", idle_claude(), now + START_GAP_LIMIT).unwrap();
    assert_eq!(second.id, 2);
}

#[test]
fn retryable_block_keeps_message_queued_and_backs_off() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "t1", Some(1), "hello")).unwrap();

    let msg = start_next(&mut q, "t1", idle_claude(), now).unwrap();
    q.apply_event(
        "t1",
        StepEvent::Delivered {
            msg_id: msg.id,
            delivered: false,
            retryable: true,
            unclear: false,
            reason: Some("has draft".to_owned()),
            to_session_id: Some(10),
            reply_json: serde_json::json!({}),
        },
        idle_claude(),
        now,
    );
    assert_eq!(q.list_for_tab("t1").len(), 1);
    assert!(matches!(
        q.phase_of("t1"),
        Phase::Retry {
            reason: RetryReason::Blocked,
            ..
        }
    ));
    assert!(start_next(&mut q, "t1", idle_claude(), now + Duration::from_secs(1)).is_none());
    let effs = q.apply_event("t1", StepEvent::Tick, idle_claude(), now + RETRY_DELAY);
    assert_eq!(effs, vec![StepEffect::CheckBox]);
    let save_effs = q.apply_event(
        "t1",
        StepEvent::BoxChecked {
            result: BoxCheck::Empty,
        },
        idle_claude(),
        now + RETRY_DELAY,
    );
    let saved = save_effs
        .into_iter()
        .find_map(|e| match e {
            StepEffect::SaveForHandover(m) => Some(m),
            _ => None,
        })
        .unwrap();
    let deliver_effs = q.apply_event(
        "t1",
        StepEvent::Saved {
            msg_id: saved.id,
            result: Ok(()),
        },
        idle_claude(),
        now + RETRY_DELAY,
    );
    let retried = deliver_effs
        .into_iter()
        .find_map(|e| match e {
            StepEffect::StartDelivery(m) => Some(m),
            _ => None,
        })
        .unwrap();
    assert_eq!(retried.id, 1);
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
        let effects = q.apply_event("t1", StepEvent::Tick, state, now);
        assert!(
            matches!(effects.as_slice(), [StepEffect::FailMsg { msg, .. }] if msg.id == 1),
            "expected FailMsg for {label}, got {effects:?}"
        );
        assert!(q.list_for_tab("t1").is_empty());
    }
}

#[test]
fn restart_handoff_uses_0600_and_keeps_file_until_next_write() {
    let dir = temp_dir("rusterm-mq-test");

    let mut q = MsgQueue::default();
    q.enqueue(sample(7, "tab-a", Some(1), "first")).unwrap();
    q.enqueue(sample(8, "tab-a", Some(2), "second")).unwrap();
    q.save_for_restart(&dir).unwrap();

    let path = dir.join(RESTART_FILE);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "restart handoff file must be 0600");

    let mut restored = MsgQueue::default();
    let loaded = restored.load_snapshot_after_restart(&dir, Instant::now());
    assert_eq!(loaded.queued.len(), 2);
    assert_eq!(loaded.queued[0].id, 7);
    assert_eq!(loaded.queued[1].id, 8);
    assert!(path.exists(), "handoff file stays until next write");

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
    let q = MsgQueue::default();
    assert!(q.should_queue("t1", Program::Claude, true, Status::Idle));
    assert!(q.should_queue("t1", Program::Claude, true, Status::Done));
    assert!(q.should_queue("t1", Program::Claude, true, Status::Running));
    assert!(q.should_queue("t1", Program::Claude, true, Status::Waiting));
    assert!(q.should_queue("t1", Program::Codex, true, Status::Idle));
    assert!(q.should_queue("t1", Program::Agy, true, Status::Done));
    assert!(!q.should_queue("t1", Program::Shell, false, Status::Idle));
    assert!(!q.should_queue("t1", Program::Claude, false, Status::Running));
}

#[test]
fn review2_restart_preserves_in_flight_as_unknown_failed_and_keeps_start_gap() {
    let dir = temp_dir("rusterm-mq-r2");
    let now = Instant::now();

    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "tab-a", Some(1), "first")).unwrap();
    q.enqueue(sample(2, "tab-a", Some(2), "second")).unwrap();
    let first = start_next(&mut q, "tab-a", idle_claude(), now).unwrap();
    assert_eq!(first.id, 1);
    q.save_for_restart(&dir).unwrap();

    let mut restored = MsgQueue::default();
    let outcome = restored.load_snapshot_after_restart(&dir, now);
    assert_eq!(outcome.failed_unknown.len(), 1);
    assert_eq!(outcome.failed_unknown[0].id, 1);
    assert_eq!(outcome.queued.len(), 1);
    assert_eq!(outcome.queued[0].id, 2);
    assert!(matches!(
        restored.phase_of("tab-a"),
        Phase::AwaitStart { .. }
    ));
    assert!(start_next(&mut restored, "tab-a", idle_claude(), now).is_none());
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

    let first = start_next(&mut q, "t1", idle_claude(), now).unwrap();
    finish_unclear(&mut q, "t1", &first, now);
    assert!(matches!(q.phase_of("t1"), Phase::Hold { .. }));
    assert!(start_next(&mut q, "t1", idle_claude(), now + Duration::from_millis(50)).is_none());

    // Busy clears deadline and moves to Working.
    let running = TabState {
        status: Status::Running,
        ..idle_claude()
    };
    q.apply_event("t1", StepEvent::Tick, running, now + Duration::from_secs(1));
    assert_eq!(q.phase_of("t1"), Phase::Working);
    assert!(q.next_wake_at().is_none());

    // Idle again moves to Ready and delivers message 2.
    q.apply_event(
        "t1",
        StepEvent::Tick,
        idle_claude(),
        now + Duration::from_secs(2),
    );
    let second = start_next(&mut q, "t1", idle_claude(), now + Duration::from_secs(2)).unwrap();
    assert_eq!(second.id, 2);
}

#[test]
fn review_small_refuses_symlink_and_oversized_handoff_file() {
    let dir = temp_dir("rusterm-mq-sym");
    let secret = dir.join("other.json");
    std::fs::write(&secret, b"[]").unwrap();
    std::os::unix::fs::symlink(&secret, dir.join(RESTART_FILE)).unwrap();

    let mut q = MsgQueue::default();
    let loaded = q.load_snapshot_after_restart(&dir, Instant::now());
    assert!(loaded.queued.is_empty());
    assert!(loaded.failed_unknown.is_empty());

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
    let msg = start_next(&mut q, "t1", failed_state, now).unwrap();
    assert_eq!(msg.id, 1);
}

#[test]
fn review7_question_first_and_other_first_are_not_retryable() {
    let a = deliver::Answer::Not {
        stage: deliver::Stage::Prepared { clean: false },
        why: deliver::Why::QuestionFirst,
        stashed: false,
    };
    let b = deliver::Answer::Not {
        stage: deliver::Stage::Prepared { clean: false },
        why: deliver::Why::OtherFirst,
        stashed: false,
    };
    assert!(!is_retryable_delivery(a));
    assert!(!is_retryable_delivery(b));
    assert!(is_unclear_delivery(a));
    assert!(is_unclear_delivery(b));
}

#[test]
fn review6_is_unclear_delivery_detects_unknown_outcomes() {
    assert!(is_unclear_delivery(deliver::Answer::Not {
        stage: deliver::Stage::InBox,
        why: deliver::Why::NotRead,
        stashed: false,
    }));
    assert!(is_unclear_delivery(deliver::Answer::Not {
        stage: deliver::Stage::Entered,
        why: deliver::Why::StillThere,
        stashed: false,
    }));
    assert!(is_unclear_delivery(deliver::Answer::Not {
        stage: deliver::Stage::Prepared { clean: false },
        why: deliver::Why::NoStash,
        stashed: true,
    }));
    assert!(is_unclear_delivery(deliver::Answer::Not {
        stage: deliver::Stage::Prepared { clean: false },
        why: deliver::Why::QuestionFirst,
        stashed: false,
    }));
    assert!(!is_unclear_delivery(deliver::Answer::Not {
        stage: deliver::Stage::Untouched,
        why: deliver::Why::Question,
        stashed: false,
    }));
    assert!(!is_unclear_delivery(deliver::Answer::Not {
        stage: deliver::Stage::Prepared { clean: true },
        why: deliver::Why::Working,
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
        from_tab_id: None,
        from_label: "worker-a".to_owned(),
        tab_id: "tab-rpc".to_owned(),
        to_session_id: Some(42),
        to_name: None,
        workspace: "demo".to_owned(),
        message: "msg-one".to_owned(),
        status: "queued".to_owned(),
        reason: None,
        outcome_unknown: false,
        sent_at_ms: 0,
    });
    let id2 = crate::keep_message(crate::MsgRecord {
        profile_id: rusterm.profile.id.clone(),
        id: 0,
        from_session_id: Some(9),
        from_tab_id: None,
        from_label: "worker-a".to_owned(),
        tab_id: "tab-rpc".to_owned(),
        to_session_id: Some(42),
        to_name: None,
        workspace: "demo".to_owned(),
        message: "msg-two".to_owned(),
        status: "queued".to_owned(),
        reason: None,
        outcome_unknown: false,
        sent_at_ms: 0,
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
    let listed = state
        .0
        .with(|h| crate::rpc_msg_queue(&own_caller, h))
        .unwrap();
    assert_eq!(listed["messages"].as_array().unwrap().len(), 2);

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

    let wrong_sender = serde_json::json!({ "id": id2, "_caller": { "session_id": 77 } });
    assert!(crate::rpc_msg_withdraw(state, &wrong_sender).is_err());

    let right_sender = serde_json::json!({ "id": id2, "_caller": { "session_id": 9 } });
    let withdrawn = crate::rpc_msg_withdraw(state, &right_sender).unwrap();
    assert_eq!(withdrawn["status"], "withdrawn");
}

#[test]
fn review_a_hold_is_due_when_agent_becomes_running_and_clears_on_idle() {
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
        let first = start_next(&mut r.msg_queue, "tab-hold", idle_claude(), now).unwrap();
        finish_unclear(&mut r.msg_queue, "tab-hold", &first, now);
        r.workspaces[0].sessions[0].status = Status::Running;
    });
    assert!(
        state.0.with(|r| r.msg_queue_is_due(&sessions)),
        "msg_queue_is_due must wake on Running during unclear-delivery hold"
    );
    state.1.update(|r| r.move_queued_messages(&sessions));
    assert_eq!(
        state.0.with(|r| r.msg_queue.phase_of("tab-hold")),
        Phase::Working
    );
    assert!(state.0.with(|r| r.msg_queue.next_wake_at().is_none()));

    state.1.update(|r| {
        r.workspaces[0].sessions[0].status = Status::Idle;
    });
    assert!(state.0.with(|r| r.msg_queue_is_due(&sessions)));
}

#[test]
fn review_c_more_unclear_delivery_variants_are_flagged() {
    for (stage, why) in [
        (deliver::Stage::Entered, deliver::Why::Unknown),
        (deliver::Stage::InBox, deliver::Why::QuestionCame),
        (deliver::Stage::InBox, deliver::Why::QuestionBehind),
        (deliver::Stage::InBox, deliver::Why::ShellBehind),
        (deliver::Stage::InBox, deliver::Why::MenuBehind),
        (
            deliver::Stage::Prepared { clean: false },
            deliver::Why::OtherInput,
        ),
        (deliver::Stage::InBox, deliver::Why::EndedTyped),
    ] {
        assert!(
            is_unclear_delivery(deliver::Answer::Not {
                stage,
                why,
                stashed: false,
            }),
            "expected {stage:?}/{why:?} to be unclear"
        );
    }
}

#[test]
fn review_e_valid_restart_file_is_kept_until_next_write() {
    let dir = temp_dir("rusterm-mq-keep");

    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "tab-a", Some(1), "keep-me")).unwrap();
    q.save_for_restart(&dir).unwrap();
    let path = dir.join(RESTART_FILE);
    assert!(path.exists());

    let mut restored = MsgQueue::default();
    let loaded = restored.load_snapshot_after_restart(&dir, Instant::now());
    assert_eq!(loaded.queued.len(), 1);
    assert!(path.exists());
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
    let first = start_next(&mut q, "t1", idle_claude(), now).unwrap();
    finish_delivered(&mut q, "t1", &first, now);
    assert_eq!(q.gap_timeouts_recorded(), 0);
    let effs = q.apply_event("t1", StepEvent::Tick, idle_claude(), now + START_GAP_LIMIT);
    assert_eq!(effs, vec![StepEffect::LogGapTimeout]);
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
            stage: deliver::Stage::Untouched,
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
    let (reply_tx, rx) = DirectReplyHandle::channel();
    let mut msg = sample(101, "tab-r3-1", Some(1), "wait-for-draft");
    msg.direct_reply = Some(reply_tx);
    rusterm.msg_queue.enqueue(msg).unwrap();
    let now = Instant::now();
    let handed = start_next(&mut rusterm.msg_queue, "tab-r3-1", idle_claude(), now).unwrap();
    let draft = deliver::Answer::Not {
        stage: deliver::Stage::Untouched,
        why: deliver::Why::HasDraft,
        stashed: false,
    };
    rusterm
        .msg_queue
        .pending_events
        .lock()
        .unwrap()
        .push(PendingEvent {
            tab_id: "tab-r3-1".to_owned(),
            event: StepEvent::Delivered {
                msg_id: handed.id,
                delivered: false,
                retryable: true,
                unclear: false,
                reason: draft.reason(),
                to_session_id: Some(10),
                reply_json: delivery_reply_json(draft, &handed),
            },
            reason: None,
        });
    let (_window, state, sessions) = crate::resume_guard::tests::open(rusterm, None);
    state.1.update(|r| r.move_queued_messages(&sessions));

    assert_eq!(state.0.with(|r| r.msg_queue.count_for_tab("tab-r3-1")), 1);
    let reply = rx.try_recv().expect("sender must hear queued answer");
    assert_eq!(reply["status"], "queued", "unexpected reply: {reply}");
    assert!(reply["reason"].as_str().is_some_and(|s| !s.is_empty()));
}

#[test]
fn review3_1_direct_reply_is_at_most_once_and_non_blocking() {
    let (tx, rx) = DirectReplyHandle::channel();
    let clone = tx.clone();
    tx.send_once(serde_json::json!({ "status": "delivered" }));
    // Second send through clone MUST NOT block or overwrite the first answer.
    clone.send_once(serde_json::json!({ "status": "failed" }));
    assert_eq!(rx.try_recv().unwrap()["status"], "delivered");
    assert!(rx.try_recv().is_err());
}

#[test]
fn review3_1_wait_for_replies_shares_one_deadline_concurrently() {
    let (tx1, rx1) = DirectReplyHandle::channel();
    let (_tx2, rx2) = DirectReplyHandle::channel();
    let (_tx3, rx3) = DirectReplyHandle::channel();
    let (_tx4, rx4) = DirectReplyHandle::channel();
    let (_tx5, rx5) = DirectReplyHandle::channel();
    // Send before waiting so delivery order does not depend on thread speed.
    tx1.send_once(serde_json::json!({ "id": 1, "status": "delivered" }));
    let waiters = vec![
        DirectWaiter {
            id: 1,
            session_id: Some(1),
            tab_id: "t1".into(),
            name: "a".into(),
            workspace: "w".into(),
            rx: rx1,
        },
        DirectWaiter {
            id: 2,
            session_id: Some(2),
            tab_id: "t2".into(),
            name: "b".into(),
            workspace: "w".into(),
            rx: rx2,
        },
        DirectWaiter {
            id: 3,
            session_id: Some(3),
            tab_id: "t3".into(),
            name: "c".into(),
            workspace: "w".into(),
            rx: rx3,
        },
        DirectWaiter {
            id: 4,
            session_id: Some(4),
            tab_id: "t4".into(),
            name: "d".into(),
            workspace: "w".into(),
            rx: rx4,
        },
        DirectWaiter {
            id: 5,
            session_id: Some(5),
            tab_id: "t5".into(),
            name: "e".into(),
            workspace: "w".into(),
            rx: rx5,
        },
    ];
    let started = Instant::now();
    // 4 unanswered waiters share one 600 ms deadline (sequential would take >= 2400 ms).
    let results = wait_for_replies(waiters, started + Duration::from_millis(600));
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(1800),
        "waiters must share one deadline instead of running sequentially: {elapsed:?}"
    );
    assert_eq!(results[0]["status"], "delivered");
    for res in &results[1..] {
        assert_eq!(res["status"], "queued");
    }
}

#[test]
fn review3_1_taken_and_withdrawn_while_waiting_reply_truthfully() {
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-tw".to_owned();
    session.live = Some(42);
    session.program = Program::Claude;
    session.reported = true;
    session.status = Status::Running;
    let mut rusterm = crate::resume_guard::tests::rusterm(vec![session]);
    let (tx1, rx1) = DirectReplyHandle::channel();
    let (tx2, rx2) = DirectReplyHandle::channel();
    let mut m1 = sample(301, "tab-tw", Some(9), "first");
    m1.direct_reply = Some(tx1);
    let mut m2 = sample(302, "tab-tw", Some(9), "second");
    m2.direct_reply = Some(tx2);
    rusterm.msg_queue.enqueue(m1).unwrap();
    rusterm.msg_queue.enqueue(m2).unwrap();

    let state = weave_reactive::signal(rusterm);
    crate::rpc_msg_next(
        state,
        &serde_json::json!({ "_caller": { "session_id": 42 } }),
    )
    .unwrap();
    assert_eq!(rx1.try_recv().unwrap()["status"], "taken");

    crate::rpc_msg_withdraw(
        state,
        &serde_json::json!({ "id": 302, "_caller": { "session_id": 9 } }),
    )
    .unwrap();
    assert_eq!(rx2.try_recv().unwrap()["status"], "withdrawn");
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
        let first = start_next(&mut r.msg_queue, "tab-r3-2", idle_claude(), now).unwrap();
        finish_unclear(
            &mut r.msg_queue,
            "tab-r3-2",
            &first,
            now - Duration::from_secs(31),
        );
        r.workspaces[0].sessions[0].status = Status::Running;
    });
    assert!(state.0.with(|r| r.msg_queue_is_due(&sessions)));
    state.1.update(|r| r.move_queued_messages(&sessions));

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
fn review3_2_working_returns_to_ready_on_idle_done_failed() {
    let now = Instant::now();
    for status in [Status::Idle, Status::Done, Status::Failed] {
        let state = TabState {
            status,
            ..idle_claude()
        };
        let (next, effs) = step(Phase::Working, StepEvent::Tick, None, state, now);
        assert_eq!(next, Phase::Ready);
        assert!(effs.is_empty());
    }
    for status in [Status::Running, Status::Waiting] {
        let state = TabState {
            status,
            ..idle_claude()
        };
        assert!(!phase_is_due(&Phase::Working, None, state, now));
        assert!(phase_next_wake(&Phase::Working).is_none());
    }
}

#[test]
fn review3_3_deliver_until_if_stops_at_short_deadline() {
    let transport = FakeTransport {
        calls: AtomicUsize::new(0),
        working: AtomicBool::new(false),
        flip_working_after_first: false,
        answer: deliver::Answer::Not {
            stage: deliver::Stage::Untouched,
            why: deliver::Why::HasDraft,
            stashed: false,
        },
    };
    let message = Message {
        text: "hello".into(),
        paste: false,
        call: control::Call::default(),
        came: Instant::now(),
        whom: For::Claude,
        met: deliver::Met::default(),
        guard: deliver::TurnGuard::default(),
    };
    let started = Instant::now();
    let res = deliver::deliver_until_if(
        &transport,
        &message,
        started + Duration::from_millis(80),
        || false,
    );
    assert!(matches!(res, DeliverOr::Answer(_)));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "deliver_until_if must obey strict short deadline"
    );
}

#[test]
fn review3_3_deliver_until_if_rechecks_stop_before_every_try() {
    let transport = FakeTransport {
        calls: AtomicUsize::new(0),
        working: AtomicBool::new(false),
        flip_working_after_first: true,
        answer: deliver::Answer::Not {
            stage: deliver::Stage::Untouched,
            why: deliver::Why::HasDraft,
            stashed: false,
        },
    };
    let message = Message {
        text: "hello".into(),
        paste: false,
        call: control::Call::default(),
        came: Instant::now(),
        whom: For::Claude,
        met: deliver::Met::default(),
        guard: deliver::TurnGuard::default(),
    };
    let res = deliver::deliver_until_if(
        &transport,
        &message,
        Instant::now() + Duration::from_secs(5),
        || transport.working.load(Ordering::Acquire),
    );
    assert_eq!(res, DeliverOr::Stopped);
    assert_eq!(
        transport.calls.load(Ordering::Acquire),
        1,
        "must stop before second try once agent starts working"
    );
}

#[test]
fn review3_4_writer_error_is_returned_not_treated_as_ok() {
    let dir = std::env::temp_dir().join(format!("rusterm-mq-err-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::write(&dir, b"not-a-dir").unwrap();

    let mut q = MsgQueue::default();
    q.enqueue(sample(401, "t1", Some(1), "cannot-save"))
        .unwrap();
    let result = q.save_for_restart(&dir);
    let _ = std::fs::remove_file(&dir);
    assert!(
        result.is_err(),
        "failed disk write must return Err: {result:?}"
    );
}

#[test]
fn review3_4_failed_save_types_nothing_and_retries_with_save_failed_reason() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    let (reply_tx, rx) = DirectReplyHandle::channel();
    let mut msg = sample(402, "t1", Some(1), "keep-safe");
    msg.direct_reply = Some(reply_tx);
    q.enqueue(msg).unwrap();

    let effs = q.apply_event("t1", StepEvent::Tick, idle_claude(), now);
    assert!(matches!(q.phase_of("t1"), Phase::Saving(_)));
    let saved_msg = effs
        .into_iter()
        .find_map(|eff| match eff {
            StepEffect::SaveForHandover(m) => Some(m),
            _ => None,
        })
        .unwrap();

    let after = q.apply_event(
        "t1",
        StepEvent::Saved {
            msg_id: saved_msg.id,
            result: Err("disk full".to_owned()),
        },
        idle_claude(),
        now,
    );
    assert!(
        !after
            .iter()
            .any(|e| matches!(e, StepEffect::StartDelivery(_))),
        "failed save must never start delivery"
    );
    assert!(matches!(
        q.phase_of("t1"),
        Phase::Retry {
            reason: RetryReason::SaveFailed,
            ..
        }
    ));
    assert_eq!(q.count_for_tab("t1"), 1);
    assert!(q.block_reason("t1").unwrap().contains("save"));
    assert!(matches!(
        after.as_slice(),
        [StepEffect::ReplyQueued { reason, .. }] if reason == SAVE_FAILED_REASON
    ));
    assert!(rx.try_recv().is_err());
}

#[test]
fn review3_4_writer_timeout_returns_err_and_never_hangs() {
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let rx_slot = Arc::new(Mutex::new(Some(release_rx)));
    let writer = QueueWriter::with_hooks(
        Arc::new(move |_, _, _| {
            if let Some(rx) = rx_slot.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(2));
            }
            Ok(())
        }),
        Arc::new(|job| {
            std::thread::Builder::new()
                .name("mq-test-slow-writer".into())
                .spawn(job)
                .map(|_| ())
        }),
    );
    let started = Instant::now();
    let res = writer.enqueue_and_wait(
        PathBuf::from("/unused"),
        PersistedSnapshot::default(),
        Duration::from_millis(80),
    );
    let _ = release_tx.send(());
    assert!(res.is_err(), "slow write must time out with Err");
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[test]
fn review3_4_writer_spawn_failure_returns_err_without_hanging() {
    let writer = QueueWriter::with_hooks(
        Arc::new(|_, _, _| Ok(())),
        Arc::new(|_| Err(std::io::Error::new(ErrorKind::WouldBlock, "no threads"))),
    );
    let res = writer.enqueue_and_wait(
        PathBuf::from("/unused"),
        PersistedSnapshot::default(),
        Duration::from_millis(100),
    );
    assert!(res.is_err());
    assert!(writer
        .flush_with_timeout(Duration::from_millis(100))
        .is_err());
}

#[test]
fn review3_4_save_wait_runs_off_window_thread() {
    let dir = temp_dir("rusterm-mq-offthread");

    let (release_tx, release_rx) = mpsc::channel::<()>();
    let rx_slot = Arc::new(Mutex::new(Some(release_rx)));
    let writer = QueueWriter::with_hooks(
        Arc::new(move |_, _, _| {
            if let Some(rx) = rx_slot.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(2));
            }
            Ok(())
        }),
        Arc::new(|job| {
            std::thread::Builder::new()
                .name("mq-test-offthread".into())
                .spawn(job)
                .map(|_| ())
        }),
    );

    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-save".to_owned();
    session.live = Some(10);
    session.program = Program::Claude;
    session.reported = true;
    session.status = Status::Idle;
    let mut rusterm = crate::resume_guard::tests::rusterm(vec![session]);
    rusterm.msg_queue.set_writer(writer);
    let _ = rusterm.start_msg_queue_from_disk(&dir, Instant::now());
    rusterm
        .msg_queue
        .enqueue(sample(403, "tab-save", Some(1), "off-thread"))
        .unwrap();
    let (_window, state, sessions) = crate::resume_guard::tests::open(rusterm, None);

    let started = Instant::now();
    state.1.update(|r| r.move_queued_messages(&sessions));
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "window thread must not block waiting for disk write"
    );
    assert!(matches!(
        state.0.with(|r| r.msg_queue.phase_of("tab-save")),
        Phase::Saving(_)
    ));

    let _ = release_tx.send(());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn review3_4_saving_keeps_msg_in_flight_across_coalesced_write() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "tab-a", Some(1), "first")).unwrap();
    let _ = q.apply_event("tab-a", StepEvent::Tick, idle_claude(), now);
    assert!(matches!(q.phase_of("tab-a"), Phase::Saving(_)));

    // Another tab enqueues while tab-a is still in Saving.
    q.enqueue(sample(2, "tab-b", Some(2), "other")).unwrap();
    let snap = q.persisted_snapshot(now);
    assert_eq!(snap.in_flight.len(), 1);
    assert_eq!(snap.in_flight[0].id, 1);
    assert_eq!(snap.queued.len(), 1);
    assert_eq!(snap.queued[0].id, 2);
}

#[test]
fn review3_5_hold_deadline_does_not_clear_without_checking_box() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    q.enqueue(sample(501, "t1", Some(1), "first")).unwrap();
    q.enqueue(sample(502, "t1", Some(2), "second")).unwrap();
    let first = start_next(&mut q, "t1", idle_claude(), now).unwrap();
    finish_unclear(&mut q, "t1", &first, now);

    // At 30 s while idle: advances deadline and emits CheckBox (never delivers yet).
    let effs = q.apply_event("t1", StepEvent::Tick, idle_claude(), now + HOLD_LIMIT);
    assert_eq!(effs, vec![StepEffect::CheckBox]);
    assert!(matches!(
        q.phase_of("t1"),
        Phase::Hold { deadline: Some(d), .. } if d > now + HOLD_LIMIT
    ));

    // Draft in box -> stays in Hold for another 30 s with draft reason.
    q.apply_event(
        "t1",
        StepEvent::BoxChecked {
            result: BoxCheck::HasDraft,
        },
        idle_claude(),
        now + HOLD_LIMIT,
    );
    assert!(matches!(
        q.phase_of("t1"),
        Phase::Hold {
            reason: HoldReason::HasDraft,
            deadline: Some(d),
        } if d == now + 2 * HOLD_LIMIT
    ));
    assert!(q.block_reason("t1").unwrap().contains("text"));

    // Unreadable box -> stays in Hold for another 30 s with unreadable reason.
    q.apply_event(
        "t1",
        StepEvent::BoxChecked {
            result: BoxCheck::Unreadable,
        },
        idle_claude(),
        now + 2 * HOLD_LIMIT,
    );
    assert!(matches!(
        q.phase_of("t1"),
        Phase::Hold {
            reason: HoldReason::Unreadable,
            deadline: Some(d),
        } if d == now + 3 * HOLD_LIMIT
    ));
    assert!(q.block_reason("t1").unwrap().contains("cannot be read"));

    // Empty readable box -> clears Hold to Ready.
    q.apply_event(
        "t1",
        StepEvent::BoxChecked {
            result: BoxCheck::Empty,
        },
        idle_claude(),
        now + 3 * HOLD_LIMIT,
    );
    assert_eq!(q.phase_of("t1"), Phase::Ready);
}

#[test]
fn review3_5_box_check_reads_empty_draft_and_unreadable() {
    let blank = crate::terminal::snapshot_from_vt(80, 24, b"");
    assert_eq!(
        read_box_state(Program::Claude, &blank),
        BoxCheck::Unreadable
    );
    assert_eq!(read_box_state(Program::Codex, &blank), BoxCheck::Unreadable);
    assert_eq!(read_box_state(Program::Agy, &blank), BoxCheck::Unreadable);
    assert_eq!(read_box_state(Program::Shell, &blank), BoxCheck::Unreadable);

    let line = "─".repeat(80);
    let claude_empty = crate::terminal::snapshot_from_vt(
        80,
        24,
        format!("\x1b[?2004h{line}\r\n❯ \r\n{line}\r\n  ? for shortcuts\x1b[2;3H").as_bytes(),
    );
    assert_eq!(
        read_box_state(Program::Claude, &claude_empty),
        BoxCheck::Empty
    );

    let claude_draft = crate::terminal::snapshot_from_vt(
        80,
        24,
        format!("\x1b[?2004h{line}\r\n❯ draft\r\n{line}\r\n  ? for shortcuts\x1b[2;8H").as_bytes(),
    );
    assert_eq!(
        read_box_state(Program::Claude, &claude_draft),
        BoxCheck::HasDraft
    );

    let claude_no_paste = crate::terminal::snapshot_from_vt(
        80,
        24,
        format!("\x1b[?2004l{line}\r\n❯ \r\n{line}\r\n  ? for shortcuts\x1b[2;3H").as_bytes(),
    );
    assert_eq!(
        read_box_state(Program::Claude, &claude_no_paste),
        BoxCheck::Unreadable
    );

    let agy_empty = crate::terminal::snapshot_from_vt(
        80,
        24,
        format!("\x1b[?2004h{line}\r\n> \r\n{line}\r\n? for shortcuts\x1b[2;3H").as_bytes(),
    );
    assert_eq!(read_box_state(Program::Agy, &agy_empty), BoxCheck::Empty);

    let agy_draft = crate::terminal::snapshot_from_vt(
        80,
        24,
        format!("\x1b[?2004h{line}\r\n> draft\r\n{line}\r\n? for shortcuts\x1b[2;8H").as_bytes(),
    );
    assert_eq!(read_box_state(Program::Agy, &agy_draft), BoxCheck::HasDraft);
}

#[test]
fn exhaustive_phase_matrix_never_spins() {
    let base = Instant::now();
    let msg = sample(1, "t1", Some(1), "m");
    let phases = [
        Phase::Ready,
        Phase::Saving(msg.clone()),
        Phase::HandingOver(msg.clone()),
        Phase::AwaitStart {
            deadline: base + Duration::from_secs(30),
        },
        Phase::Working,
        Phase::Retry {
            at: base + Duration::from_secs(2),
            reason: RetryReason::Blocked,
            delay: Duration::from_secs(2),
        },
        Phase::Retry {
            at: base + Duration::from_secs(2),
            reason: RetryReason::ScrolledUp,
            delay: Duration::from_secs(2),
        },
        Phase::Retry {
            at: base + Duration::from_secs(2),
            reason: RetryReason::SaveFailed,
            delay: Duration::from_secs(2),
        },
        Phase::Hold {
            deadline: None,
            reason: HoldReason::Unknown,
        },
        Phase::Hold {
            deadline: Some(base + Duration::from_secs(30)),
            reason: HoldReason::Unknown,
        },
        Phase::Hold {
            deadline: Some(base + Duration::from_secs(30)),
            reason: HoldReason::HasDraft,
        },
        Phase::Hold {
            deadline: Some(base + Duration::from_secs(30)),
            reason: HoldReason::Unreadable,
        },
        Phase::Hold {
            deadline: Some(base + Duration::from_secs(30)),
            reason: HoldReason::ScrolledUp,
        },
    ];
    let times = [
        base + Duration::from_secs(1),
        base + Duration::from_secs(2),
        base + Duration::from_secs(30),
        base + Duration::from_secs(60),
    ];

    for phase in phases {
        for has_waiting in [false, true] {
            for exists in [false, true] {
                for exited in [false, true] {
                    for program in [Program::Shell, Program::Claude, Program::Codex] {
                        for reported in [false, true] {
                            for status in [
                                Status::Idle,
                                Status::Done,
                                Status::Failed,
                                Status::Running,
                                Status::Waiting,
                            ] {
                                for live in [Some(10), Some(99)] {
                                    for now in times {
                                        let front = has_waiting.then_some(&msg);
                                        let state = TabState {
                                            exists,
                                            program,
                                            reported,
                                            status,
                                            exited,
                                            live,
                                            turn_over: false,
                                        };
                                        // 1. Tick invariant (due never spins; non-due wake is future).
                                        let due = phase_is_due(&phase, front, state, now);
                                        if !due {
                                            if let Some(wake) = phase_next_wake(&phase) {
                                                assert!(
                                                    wake > now,
                                                    "non-due phase {phase:?} had overdue wake at {now:?}: {state:?}"
                                                );
                                            }
                                        } else {
                                            let (next, effs) = step(
                                                phase.clone(),
                                                StepEvent::Tick,
                                                front,
                                                state,
                                                now,
                                            );
                                            let next_wake = phase_next_wake(&next);
                                            let changed_phase = next != phase;
                                            let drained = effs
                                                .iter()
                                                .any(|e| matches!(e, StepEffect::FailTab { .. }));
                                            let pushed_wake_future =
                                                next_wake.is_some_and(|w| w > now);
                                            assert!(
                                                changed_phase || drained || pushed_wake_future,
                                                "due wake spun: phase={phase:?} state={state:?} has_waiting={has_waiting} now={now:?} -> next={next:?} effs={effs:?}"
                                            );
                                        }

                                        // 2. Non-Tick events: Saved, Delivered, BoxChecked.
                                        let other_events = [
                                            StepEvent::Saved {
                                                msg_id: msg.id,
                                                result: Ok(()),
                                            },
                                            StepEvent::Saved {
                                                msg_id: msg.id,
                                                result: Err("disk".to_owned()),
                                            },
                                            StepEvent::Saved {
                                                msg_id: msg.id + 99,
                                                result: Ok(()),
                                            },
                                            StepEvent::Delivered {
                                                msg_id: msg.id,
                                                delivered: true,
                                                retryable: false,
                                                unclear: false,
                                                reason: None,
                                                to_session_id: live,
                                                reply_json: serde_json::json!({}),
                                            },
                                            StepEvent::Delivered {
                                                msg_id: msg.id,
                                                delivered: false,
                                                retryable: false,
                                                unclear: true,
                                                reason: Some(RESULT_UNKNOWN.to_owned()),
                                                to_session_id: live,
                                                reply_json: serde_json::json!({}),
                                            },
                                            StepEvent::Delivered {
                                                msg_id: msg.id,
                                                delivered: false,
                                                retryable: true,
                                                unclear: false,
                                                reason: Some("draft".to_owned()),
                                                to_session_id: live,
                                                reply_json: serde_json::json!({}),
                                            },
                                            StepEvent::Delivered {
                                                msg_id: msg.id,
                                                delivered: false,
                                                retryable: false,
                                                unclear: false,
                                                reason: Some("fatal".to_owned()),
                                                to_session_id: live,
                                                reply_json: serde_json::json!({}),
                                            },
                                            StepEvent::Delivered {
                                                msg_id: msg.id + 99,
                                                delivered: true,
                                                retryable: false,
                                                unclear: false,
                                                reason: None,
                                                to_session_id: live,
                                                reply_json: serde_json::json!({}),
                                            },
                                            StepEvent::BoxChecked {
                                                result: BoxCheck::Empty,
                                            },
                                            StepEvent::BoxChecked {
                                                result: BoxCheck::HasDraft,
                                            },
                                            StepEvent::BoxChecked {
                                                result: BoxCheck::Unreadable,
                                            },
                                            StepEvent::BoxChecked {
                                                result: BoxCheck::ScrolledUp,
                                            },
                                        ];
                                        for ev in other_events {
                                            let (next, effs) =
                                                step(phase.clone(), ev, front, state, now);
                                            // Hold with empty queue must never schedule a 30 s wake.
                                            if !has_waiting {
                                                if let Phase::Hold { deadline, .. } = &next {
                                                    if !matches!(
                                                        phase,
                                                        Phase::Hold {
                                                            deadline: Some(_),
                                                            ..
                                                        }
                                                    ) {
                                                        assert!(
                                                            deadline.is_none(),
                                                            "empty Hold scheduled a wake: {next:?}"
                                                        );
                                                    }
                                                }
                                            }
                                            // Never start delivery from any event except Saving -> HandingOver.
                                            if effs
                                                .iter()
                                                .any(|e| matches!(e, StepEffect::StartDelivery(_)))
                                            {
                                                assert!(
                                                    matches!(phase, Phase::Saving(_))
                                                        && matches!(next, Phase::HandingOver(_)),
                                                    "StartDelivery outside Saving->HandingOver: {phase:?} -> {next:?}"
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn review3_6_empty_queue_has_no_timer_or_wake() {
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-empty".to_owned();
    let rusterm = crate::resume_guard::tests::rusterm(vec![session]);
    let (_window, state, sessions) = crate::resume_guard::tests::open(rusterm, None);
    assert!(state.0.with(|r| r.msg_queue.is_empty()));
    assert!(!state.0.with(|r| r.msg_queue_is_due(&sessions)));
    assert!(state.0.with(|r| r.msg_queue.next_wake_at().is_none()));
    state.1.update(|r| r.move_queued_messages(&sessions));
    assert!(state.0.with(|r| r.msg_queue.timer_for.is_none()));
}

#[test]
fn review4_1_restart_schedules_wake_for_restored_await_start_and_hold() {
    for (label, is_hold) in [("await_start", false), ("hold", true)] {
        let dir = temp_dir(&format!("rusterm-mq-r4-1-{label}"));
        let now = Instant::now();
        let mut q = MsgQueue::default();
        let msg = sample(1, "tab-r4", Some(1), "waiting-behind");
        q.enqueue(msg).unwrap();
        let tab = q.tabs.get_mut("tab-r4").unwrap();
        tab.phase = if is_hold {
            Phase::Hold {
                deadline: Some(now + Duration::from_millis(60)),
                reason: HoldReason::Unknown,
            }
        } else {
            Phase::AwaitStart {
                deadline: now + Duration::from_millis(60),
            }
        };
        q.save_for_restart(&dir).unwrap();

        let woke = Arc::new(AtomicBool::new(false));
        let woke_rx = Arc::clone(&woke);
        let session = crate::resume_guard::tests::tab(None, None);
        let rusterm = crate::resume_guard::tests::rusterm(vec![session]);
        let dir_for_setup = dir.clone();
        let (mut harness, state, _sessions) =
            crate::resume_guard::tests::open_with(rusterm, None, move |cx, state| {
                let (tx, rx) = cx.channel();
                cx.receive(rx, move |told| {
                    if matches!(told, Told::TextsAreLate) {
                        woke_rx.store(true, Ordering::Release);
                    }
                });
                state.1.update(|r| {
                    r.starts.tx = Some(tx);
                    let loaded = r.start_msg_queue_from_disk(&dir_for_setup, Instant::now());
                    assert_eq!(loaded.queued.len(), 1, "{label}");
                });
            });
        assert!(
            state.0.with(|r| r.msg_queue.timer_for.is_some()),
            "{label}: restart must arm wake timer immediately"
        );
        let limit = Instant::now() + Duration::from_secs(2);
        while !woke.load(Ordering::Acquire) && Instant::now() < limit {
            harness.take_wake(Duration::from_millis(20));
        }
        assert!(
            woke.load(Ordering::Acquire),
            "{label}: restored timer must wake the window"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn review4_3_snapshot_stores_body_once_fits_many_full_tabs_and_fails_rejected() {
    let dir = temp_dir("rusterm-mq-r4-3");
    let big_body = "x".repeat(MAX_MESSAGE_BYTES);
    let mut q = MsgQueue::default();
    for i in 1..=35u64 {
        let mut m = sample(i, "tab-big", Some(1), &big_body);
        m.formatted = format_message(&m.from_label, m.from_session_id, &m.raw_message);
        q.enqueue(m).unwrap();
    }
    q.save_for_restart(&dir).unwrap();
    let bytes = std::fs::read(dir.join(RESTART_FILE)).unwrap();
    let raw_json = String::from_utf8(bytes).unwrap();
    assert!(
        !raw_json.contains("\"formatted\""),
        "formatted copy must not be persisted"
    );
    assert!(
        raw_json.len() < 3 * 1024 * 1024,
        "35 full 64 KiB messages stored once should fit well under 3 MiB, got {}",
        raw_json.len()
    );

    // A snapshot with 51 waiting messages for one tab rejects #51 visibly as failed_rejected.
    let mut extra = Vec::new();
    for i in 1..=(MAX_QUEUED_PER_TAB as u64 + 1) {
        extra.push(sample(i, "tab-over", Some(1), "ok"));
    }
    let snap = PersistedSnapshot {
        queued: extra,
        in_flight: Vec::new(),
        gaps: Vec::new(),
        holds: Vec::new(),
    };
    std::fs::write(dir.join(RESTART_FILE), serde_json::to_vec(&snap).unwrap()).unwrap();
    let mut restored = MsgQueue::default();
    let loaded = restored.load_snapshot_after_restart(&dir, Instant::now());
    assert_eq!(loaded.queued.len(), MAX_QUEUED_PER_TAB);
    assert_eq!(loaded.failed_rejected.len(), 1);
    assert_eq!(
        loaded.failed_rejected[0].0.id,
        MAX_QUEUED_PER_TAB as u64 + 1
    );
    assert_eq!(
        loaded.queued[0].formatted,
        format_message("sender-1", Some(1), "ok")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn review4_3_retry_cannot_exceed_max_queued_per_tab() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    for i in 1..=(MAX_QUEUED_PER_TAB as u64) {
        q.enqueue(sample(i, "t1", Some(1), "ok")).unwrap();
    }
    // Pop message #1 into Saving/HandingOver (49 left in VecDeque, 1 reserved in phase).
    let handed = start_next(&mut q, "t1", idle_claude(), now).unwrap();
    assert_eq!(handed.id, 1);
    // A 51st message must be rejected while #1 is in flight!
    assert_eq!(
        q.enqueue(sample(999, "t1", Some(1), "overflow")),
        Err(EnqueueError::TooMany)
    );
    // Retryable failure pushes #1 back safely at exactly MAX_QUEUED_PER_TAB (50).
    q.apply_event(
        "t1",
        StepEvent::Delivered {
            msg_id: handed.id,
            delivered: false,
            retryable: true,
            unclear: false,
            reason: Some("draft".to_owned()),
            to_session_id: Some(10),
            reply_json: serde_json::json!({}),
        },
        idle_claude(),
        now,
    );
    assert_eq!(q.count_for_tab("t1"), MAX_QUEUED_PER_TAB);
}

#[test]
fn review4_6_empty_hold_has_no_periodic_wake_until_busy_or_new_message() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "t1", Some(1), "unclear")).unwrap();
    let first = start_next(&mut q, "t1", idle_claude(), now).unwrap();
    finish_unclear(&mut q, "t1", &first, now);

    assert_eq!(q.count_for_tab("t1"), 0);
    assert!(matches!(
        q.phase_of("t1"),
        Phase::Hold { deadline: None, .. }
    ));
    assert!(q.next_wake_at().is_none());
    assert!(!phase_is_due(
        &q.phase_of("t1"),
        None,
        idle_claude(),
        now + Duration::from_secs(3600)
    ));

    // Adding a new message wakes Hold immediately to check the box.
    q.enqueue(sample(2, "t1", Some(1), "next")).unwrap();
    assert!(phase_is_due(
        &q.phase_of("t1"),
        q.list_for_tab("t1").first().copied(),
        idle_claude(),
        now
    ));
    let effs = q.apply_event("t1", StepEvent::Tick, idle_claude(), now);
    assert_eq!(effs, vec![StepEffect::CheckBox]);
}

#[test]
fn review4_6_blocked_retry_checks_box_without_disk_writes_and_backs_off_to_30s() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "t1", Some(1), "wait")).unwrap();
    let msg = start_next(&mut q, "t1", idle_claude(), now).unwrap();
    q.apply_event(
        "t1",
        StepEvent::Delivered {
            msg_id: msg.id,
            delivered: false,
            retryable: true,
            unclear: false,
            reason: Some("draft".to_owned()),
            to_session_id: Some(10),
            reply_json: serde_json::json!({}),
        },
        idle_claude(),
        now,
    );

    let mut t = now;
    let mut observed = Vec::new();
    for expected in [4u64, 8, 16, 30, 30] {
        let at = q.next_wake_at().unwrap();
        t = at;
        let prev = phase_persist_key(&q.phase_of("t1"), q.count_for_tab("t1"));
        let effs = q.apply_event("t1", StepEvent::Tick, idle_claude(), t);
        let next = phase_persist_key(&q.phase_of("t1"), q.count_for_tab("t1"));
        assert_eq!(effs, vec![StepEffect::CheckBox]);
        assert!(
            !should_persist_step(Some(prev), Some(next), &effs),
            "blocked retry box check must not write to disk"
        );
        // Box still has a draft: no SaveForHandover, no disk write.
        let prev2 = phase_persist_key(&q.phase_of("t1"), q.count_for_tab("t1"));
        let box_effs = q.apply_event(
            "t1",
            StepEvent::BoxChecked {
                result: BoxCheck::HasDraft,
            },
            idle_claude(),
            t,
        );
        let next2 = phase_persist_key(&q.phase_of("t1"), q.count_for_tab("t1"));
        assert!(box_effs.is_empty());
        assert!(!should_persist_step(Some(prev2), Some(next2), &box_effs));
        let Phase::Retry { delay, .. } = q.phase_of("t1") else {
            panic!("expected Retry");
        };
        observed.push(delay.as_secs());
        assert_eq!(delay.as_secs(), expected);
    }
    assert_eq!(observed, vec![4, 8, 16, 30, 30]);

    // Once the box is empty, Retry moves straight to Saving (now writes to disk).
    let effs = q.apply_event(
        "t1",
        StepEvent::BoxChecked {
            result: BoxCheck::Empty,
        },
        idle_claude(),
        t,
    );
    assert!(matches!(q.phase_of("t1"), Phase::Saving(_)));
    assert!(effs
        .iter()
        .any(|e| matches!(e, StepEffect::SaveForHandover(_))));
}

struct SplitSnapshotTransport {
    cached: Arc<Snapshot>,
    fresh: Option<Arc<Snapshot>>,
    fresh_calls: AtomicUsize,
}

impl SessionTransport for SplitSnapshotTransport {
    fn write_user(&self, _: &[u8]) -> std::io::Result<()> {
        Ok(())
    }
    fn send_control_input(&self, _: &str, _: bool) -> std::io::Result<()> {
        Ok(())
    }
    fn resize(&self, _: u16, _: u16, _: u16, _: u16) -> std::io::Result<()> {
        Ok(())
    }
    fn scroll(&self, _: i32) {}
    fn scroll_to_bottom(&self) {}
    fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.cached)
    }
    fn fresh_snapshot(&self) -> std::io::Result<Arc<Snapshot>> {
        self.fresh_calls.fetch_add(1, Ordering::AcqRel);
        self.fresh
            .clone()
            .ok_or_else(|| std::io::Error::new(ErrorKind::BrokenPipe, "daemon unavailable"))
    }
    fn tail_lines(&self, _: usize) -> Vec<String> {
        Vec::new()
    }
    fn text_between(&self, _: crate::terminal::Position, _: crate::terminal::Position) -> String {
        String::new()
    }
    fn copy_between(
        &self,
        _: crate::terminal::Position,
        _: crate::terminal::Position,
        done: CopyDone,
    ) {
        done(Some(String::new()));
    }
    fn program_status(&self) -> (Option<ExitStatus>, Option<ProgramStatus>) {
        (None, None)
    }
    fn acknowledge_status(&self) {}
    fn prompt(&self) -> Prompt {
        Prompt::Busy
    }
    fn type_at_prompt(&self, _: &str) -> std::io::Result<Prompt> {
        Ok(Prompt::Busy)
    }
    fn pid(&self) -> Option<u32> {
        None
    }
    fn terminate(&self) {}
    fn wait(&self) {}
    fn user_input_seq(&self) -> u64 {
        0
    }
    fn user_keys(&self) -> u64 {
        0
    }
    fn turn_marks(&self) -> crate::turn_over::TurnMarks {
        crate::turn_over::TurnMarks::default()
    }
    fn note_user_key(&self) {}
    fn search(&self, _: &str, done: SearchDone) {
        done(Some(Vec::new()));
    }
    fn scroll_to_match(&self, _: &str, _: SearchMatch) -> Option<SearchMatch> {
        None
    }
    fn clear_scrollback(&self) -> bool {
        false
    }
    fn follow_match(&self, _: &str, _: SearchMatch, done: FollowDone) {
        done(None);
    }
    fn clear_later(&self, done: ClearDone) {
        done(false);
    }
    fn write_checked(&self, _: usize, _: MakeSteps, done: SentDone) -> std::io::Result<()> {
        done(false);
        Ok(())
    }
    fn deliver(&self, _: Message) -> deliver::Answer {
        deliver::Answer::Not {
            stage: deliver::Stage::Untouched,
            why: deliver::Why::NoBox,
            stashed: false,
        }
    }
    fn hold_input(&self, _: Hold) {}
    fn drop_input(&self) {}
    fn flush(&self, _: Instant) -> bool {
        true
    }
    fn logical_line(&self, _: usize) -> Option<LogicalLine> {
        None
    }
    fn set_shown(&self, _: bool) {}
    fn sync_state(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn is_current(&self) -> bool {
        true
    }
    fn last_keys(&self) -> LastKeys {
        LastKeys::default()
    }
}

#[test]
fn review5_1_box_check_uses_fresh_snapshot_not_cached_snapshot() {
    let line = "─".repeat(80);
    let empty_box = Arc::new(crate::terminal::snapshot_from_vt(
        80,
        24,
        format!("\x1b[?2004h{line}\r\n> \r\n{line}\r\n? for shortcuts\x1b[2;3H").as_bytes(),
    ));
    let draft_box = Arc::new(crate::terminal::snapshot_from_vt(
        80,
        24,
        format!("\x1b[?2004h{line}\r\n> draft\r\n{line}\r\n? for shortcuts\x1b[2;8H").as_bytes(),
    ));

    // Stale draft cached in window, live box empty -> Empty (unblocks Retry).
    let cleared = SplitSnapshotTransport {
        cached: Arc::clone(&draft_box),
        fresh: Some(Arc::clone(&empty_box)),
        fresh_calls: AtomicUsize::new(0),
    };
    assert_eq!(
        check_box_from_transport(Program::Agy, &cleared).0,
        BoxCheck::Empty
    );
    assert_eq!(cleared.fresh_calls.load(Ordering::Acquire), 1);

    // Stale empty cached in window, live box has draft -> HasDraft (keeps Hold).
    let dirty = SplitSnapshotTransport {
        cached: Arc::clone(&empty_box),
        fresh: Some(Arc::clone(&draft_box)),
        fresh_calls: AtomicUsize::new(0),
    };
    assert_eq!(
        check_box_from_transport(Program::Agy, &dirty).0,
        BoxCheck::HasDraft
    );
    assert_eq!(dirty.fresh_calls.load(Ordering::Acquire), 1);

    // Transport error -> Unreadable.
    let failed = SplitSnapshotTransport {
        cached: Arc::clone(&empty_box),
        fresh: None,
        fresh_calls: AtomicUsize::new(0),
    };
    assert_eq!(
        check_box_from_transport(Program::Agy, &failed).0,
        BoxCheck::Unreadable
    );
    assert_eq!(failed.fresh_calls.load(Ordering::Acquire), 1);
}

#[test]
fn review6_1_two_windows_share_folder_only_first_owns_file() {
    let dir = temp_dir("rusterm-mq-r6-lock");
    let now = Instant::now();
    let mut seed = MsgQueue::default();
    seed.enqueue(sample(1, "tab-a", Some(1), "only-once"))
        .unwrap();
    seed.save_for_restart(&dir).unwrap();

    // First window owns the lock and loads the queued message.
    let mut win1 =
        crate::resume_guard::tests::rusterm(vec![crate::resume_guard::tests::tab(None, None)]);
    let loaded1 = win1.start_msg_queue_from_disk(&dir, now);
    assert_eq!(loaded1.queued.len(), 1);
    assert_eq!(loaded1.queued[0].id, 1);

    // Second window against the SAME folder must NOT load or overwrite win1's file.
    let mut win2 =
        crate::resume_guard::tests::rusterm(vec![crate::resume_guard::tests::tab(None, None)]);
    let loaded2 = win2.start_msg_queue_from_disk(&dir, now);
    assert!(
        loaded2.queued.is_empty(),
        "second window must not load the first window's saved queue"
    );
    assert!(loaded2.failed_unknown.is_empty());
    win2.msg_queue
        .enqueue(sample(2, "tab-b", Some(2), "in-memory-only"))
        .unwrap();
    // win2's in-memory message must not overwrite win1's file on disk.
    let bytes = std::fs::read(dir.join(RESTART_FILE)).unwrap();
    let disk: PersistedSnapshot = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(disk.queued.len(), 1);
    assert_eq!(disk.queued[0].id, 1);

    // After the first window ends (drops its lock), a new window gets the queue.
    drop(win1);
    let mut win3 =
        crate::resume_guard::tests::rusterm(vec![crate::resume_guard::tests::tab(None, None)]);
    let loaded3 = win3.start_msg_queue_from_disk(&dir, now);
    assert_eq!(loaded3.queued.len(), 1);
    assert_eq!(loaded3.queued[0].id, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

struct ScrolledTransport {
    scrolled: AtomicBool,
    scroll_calls: AtomicUsize,
    deliver_calls: AtomicUsize,
    empty_box: Arc<Snapshot>,
    history_view: Arc<Snapshot>,
}

impl SessionTransport for ScrolledTransport {
    fn write_user(&self, _: &[u8]) -> std::io::Result<()> {
        Ok(())
    }
    fn send_control_input(&self, _: &str, _: bool) -> std::io::Result<()> {
        Ok(())
    }
    fn resize(&self, _: u16, _: u16, _: u16, _: u16) -> std::io::Result<()> {
        Ok(())
    }
    fn scroll(&self, _: i32) {}
    fn scroll_to_bottom(&self) {
        self.scroll_calls.fetch_add(1, Ordering::AcqRel);
        self.scrolled.store(false, Ordering::Release);
    }
    fn snapshot(&self) -> Arc<Snapshot> {
        if self.scrolled.load(Ordering::Acquire) {
            Arc::clone(&self.history_view)
        } else {
            Arc::clone(&self.empty_box)
        }
    }
    fn fresh_snapshot(&self) -> std::io::Result<Arc<Snapshot>> {
        if self.scrolled.load(Ordering::Acquire) {
            Ok(Arc::clone(&self.history_view))
        } else {
            Ok(Arc::clone(&self.empty_box))
        }
    }
    fn tail_lines(&self, _: usize) -> Vec<String> {
        Vec::new()
    }
    fn text_between(&self, _: crate::terminal::Position, _: crate::terminal::Position) -> String {
        String::new()
    }
    fn copy_between(
        &self,
        _: crate::terminal::Position,
        _: crate::terminal::Position,
        done: CopyDone,
    ) {
        done(Some(String::new()));
    }
    fn program_status(&self) -> (Option<ExitStatus>, Option<ProgramStatus>) {
        (None, None)
    }
    fn acknowledge_status(&self) {}
    fn prompt(&self) -> Prompt {
        Prompt::Busy
    }
    fn type_at_prompt(&self, _: &str) -> std::io::Result<Prompt> {
        Ok(Prompt::Busy)
    }
    fn pid(&self) -> Option<u32> {
        None
    }
    fn terminate(&self) {}
    fn wait(&self) {}
    fn user_input_seq(&self) -> u64 {
        0
    }
    fn user_keys(&self) -> u64 {
        0
    }
    fn turn_marks(&self) -> crate::turn_over::TurnMarks {
        crate::turn_over::TurnMarks::default()
    }
    fn note_user_key(&self) {}
    fn search(&self, _: &str, done: SearchDone) {
        done(Some(Vec::new()));
    }
    fn scroll_to_match(&self, _: &str, _: SearchMatch) -> Option<SearchMatch> {
        None
    }
    fn clear_scrollback(&self) -> bool {
        false
    }
    fn follow_match(&self, _: &str, _: SearchMatch, done: FollowDone) {
        done(None);
    }
    fn clear_later(&self, done: ClearDone) {
        done(false);
    }
    fn write_checked(&self, _: usize, _: MakeSteps, done: SentDone) -> std::io::Result<()> {
        done(false);
        Ok(())
    }
    fn deliver(&self, _: Message) -> deliver::Answer {
        self.deliver_calls.fetch_add(1, Ordering::AcqRel);
        if self.scrolled.load(Ordering::Acquire) {
            deliver::Answer::Not {
                stage: deliver::Stage::Untouched,
                why: deliver::Why::NoBox,
                stashed: false,
            }
        } else {
            deliver::Answer::Sent(deliver::Draft::None)
        }
    }
    fn hold_input(&self, _: Hold) {}
    fn drop_input(&self) {}
    fn flush(&self, _: Instant) -> bool {
        true
    }
    fn logical_line(&self, _: usize) -> Option<LogicalLine> {
        None
    }
    fn set_shown(&self, _: bool) {}
    fn sync_state(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn is_current(&self) -> bool {
        true
    }
    fn last_keys(&self) -> LastKeys {
        LastKeys::default()
    }
}

#[test]
fn review7_1_box_check_never_scrolls_and_reports_scrolled_up() {
    let line = "─".repeat(80);
    let empty_box = Arc::new(crate::terminal::snapshot_from_vt(
        80,
        24,
        format!("\x1b[?2004h{line}\r\n> \r\n{line}\r\n? for shortcuts\x1b[2;3H").as_bytes(),
    ));
    let mut scrolled_snap = crate::terminal::snapshot_from_vt(80, 24, b"older scrollback");
    scrolled_snap.scroll_offset = 12;
    let transport = Arc::new(ScrolledTransport {
        scrolled: AtomicBool::new(true),
        scroll_calls: AtomicUsize::new(0),
        deliver_calls: AtomicUsize::new(0),
        empty_box,
        history_view: Arc::new(scrolled_snap),
    });

    // Direct checks never scroll the user's view back to the bottom.
    for _ in 0..3 {
        assert_eq!(
            check_box_from_transport(Program::Agy, &*transport).0,
            BoxCheck::ScrolledUp
        );
        assert_eq!(
            transport.scroll_calls.load(Ordering::Acquire),
            0,
            "box check must never scroll the user's view"
        );
        assert!(transport.scrolled.load(Ordering::Acquire));
    }
    assert!(HoldReason::ScrolledUp
        .label(true)
        .to_lowercase()
        .contains("the tab is scrolled up"));
    assert!(HoldReason::ScrolledUp.label(true).contains("30 s"));
    assert!(!HoldReason::ScrolledUp.label(false).contains("30 s"));

    // Queue flow: several checks while scrolled up leave the offset untouched
    // and report "the tab is scrolled up" for both Inspector and sender.
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-scroll".to_owned();
    session.live = Some(10);
    session.program = Program::Agy;
    session.reported = true;
    session.status = Status::Idle;
    let mut msg = sample(1, "tab-scroll", Some(1), "wait-for-bottom");
    msg.expected_program = ProgramKind::Agy;
    let mut rusterm = crate::resume_guard::tests::rusterm(vec![session]);
    rusterm.msg_queue.enqueue(msg).unwrap();
    rusterm.msg_queue.tabs.get_mut("tab-scroll").unwrap().phase = Phase::Retry {
        at: Instant::now() - Duration::from_secs(1),
        reason: RetryReason::Blocked,
        delay: RETRY_DELAY,
    };

    let woke = Arc::new(AtomicUsize::new(0));
    let woke_tx = Arc::clone(&woke);
    let (mut harness, state, sessions) =
        crate::resume_guard::tests::open_with(rusterm, None, move |cx, state| {
            let (tx, rx) = cx.channel();
            cx.receive(rx, move |told| {
                if matches!(told, Told::TextsAreLate) {
                    woke_tx.fetch_add(1, Ordering::AcqRel);
                }
            });
            state.1.update(|r| r.starts.tx = Some(tx));
        });
    sessions.insert_test_transport(
        10,
        "tab-scroll",
        Arc::clone(&transport) as Arc<dyn SessionTransport>,
    );

    for round in 1..=2 {
        state.1.update(|r| {
            if let Some(tab) = r.msg_queue.tabs.get_mut("tab-scroll") {
                if let Phase::Retry { at, .. } = &mut tab.phase {
                    *at = Instant::now() - Duration::from_secs(1);
                }
            }
            r.move_queued_messages(&sessions);
        });
        let limit = Instant::now() + Duration::from_secs(2);
        while woke.load(Ordering::Acquire) < round && Instant::now() < limit {
            harness.take_wake(Duration::from_millis(10));
        }
        assert!(
            woke.load(Ordering::Acquire) >= round,
            "box check did not wake"
        );
        state.1.update(|r| r.move_queued_messages(&sessions));
        assert_eq!(
            transport.scroll_calls.load(Ordering::Acquire),
            0,
            "queue check must never scroll the user's view"
        );
        assert!(transport.scrolled.load(Ordering::Acquire));
        assert_eq!(state.0.with(|r| r.msg_queue.count_for_tab("tab-scroll")), 1);
        assert_eq!(transport.deliver_calls.load(Ordering::Acquire), 0);
        let block = state
            .0
            .with(|r| r.msg_queue.block_reason("tab-scroll"))
            .expect("scrolled-up block reason");
        assert!(
            block.to_lowercase().contains("the tab is scrolled up"),
            "unexpected Inspector reason: {block}"
        );
        let sender_reason = state
            .0
            .with(|r| r.msg_queue.queued_reason("tab-scroll", Status::Idle));
        assert!(
            sender_reason
                .to_lowercase()
                .contains("the tab is scrolled up"),
            "unexpected sender reason: {sender_reason}"
        );
    }

    // Back at the bottom with an empty box: message is handed over once.
    transport.scrolled.store(false, Ordering::Release);
    state.1.update(|r| {
        if let Some(tab) = r.msg_queue.tabs.get_mut("tab-scroll") {
            if let Phase::Retry { at, .. } = &mut tab.phase {
                *at = Instant::now() - Duration::from_secs(1);
            }
        }
        r.move_queued_messages(&sessions);
    });
    let limit = Instant::now() + Duration::from_secs(2);
    while transport.deliver_calls.load(Ordering::Acquire) < 1 && Instant::now() < limit {
        state.1.update(|r| r.move_queued_messages(&sessions));
        harness.take_wake(Duration::from_millis(10));
    }
    state.1.update(|r| r.move_queued_messages(&sessions));
    assert_eq!(transport.deliver_calls.load(Ordering::Acquire), 1);
    assert_eq!(state.0.with(|r| r.msg_queue.count_for_tab("tab-scroll")), 0);

    // Pure transition: scrolling back to a draft clears ScrolledUp back to Blocked,
    // and Hold records HoldReason::ScrolledUp without moving the view.
    let now = Instant::now();
    let (next_retry, _) = step(
        Phase::Retry {
            at: now,
            reason: RetryReason::ScrolledUp,
            delay: RETRY_DELAY,
        },
        StepEvent::BoxChecked {
            result: BoxCheck::HasDraft,
        },
        None,
        idle_claude(),
        now,
    );
    assert!(matches!(
        next_retry,
        Phase::Retry {
            reason: RetryReason::Blocked,
            ..
        }
    ));
    let (next_hold, _) = step(
        Phase::Hold {
            deadline: Some(now),
            reason: HoldReason::Unknown,
        },
        StepEvent::BoxChecked {
            result: BoxCheck::ScrolledUp,
        },
        None,
        idle_claude(),
        now,
    );
    assert!(matches!(
        next_hold,
        Phase::Hold {
            deadline: None,
            reason: HoldReason::ScrolledUp,
        }
    ));
}

#[test]
fn review7_2_expired_hold_uses_fresh_snapshot_not_cached() {
    let line = "─".repeat(80);
    let empty_box = Arc::new(crate::terminal::snapshot_from_vt(
        80,
        24,
        format!("\x1b[?2004h{line}\r\n> \r\n{line}\r\n? for shortcuts\x1b[2;3H").as_bytes(),
    ));
    let draft_box = Arc::new(crate::terminal::snapshot_from_vt(
        80,
        24,
        format!("\x1b[?2004h{line}\r\n> first\r\n{line}\r\n? for shortcuts\x1b[2;8H").as_bytes(),
    ));

    let run_case = |cached: Arc<Snapshot>, fresh: Arc<Snapshot>| -> (Phase, usize, usize) {
        let transport = Arc::new(SplitSnapshotTransport {
            cached,
            fresh: Some(fresh),
            fresh_calls: AtomicUsize::new(0),
        });
        let mut session = crate::resume_guard::tests::tab(None, None);
        session.tab_id = "tab-hold".to_owned();
        session.live = Some(10);
        session.program = Program::Agy;
        session.reported = true;
        session.status = Status::Idle;
        let mut msg = sample(1, "tab-hold", Some(1), "second");
        msg.expected_program = ProgramKind::Agy;
        let mut rusterm = crate::resume_guard::tests::rusterm(vec![session]);
        rusterm.msg_queue.enqueue(msg).unwrap();
        rusterm.msg_queue.tabs.get_mut("tab-hold").unwrap().phase = Phase::Hold {
            deadline: Some(Instant::now() - Duration::from_secs(1)),
            reason: HoldReason::Unknown,
        };

        let woke = Arc::new(AtomicUsize::new(0));
        let woke_tx = Arc::clone(&woke);
        let (mut harness, state, sessions) =
            crate::resume_guard::tests::open_with(rusterm, None, move |cx, state| {
                let (tx, rx) = cx.channel();
                cx.receive(rx, move |told| {
                    if matches!(told, Told::TextsAreLate) {
                        woke_tx.fetch_add(1, Ordering::AcqRel);
                    }
                });
                state.1.update(|r| r.starts.tx = Some(tx));
            });
        sessions.insert_test_transport(
            10,
            "tab-hold",
            Arc::clone(&transport) as Arc<dyn SessionTransport>,
        );

        state.1.update(|r| r.move_queued_messages(&sessions));
        let limit = Instant::now() + Duration::from_secs(2);
        while woke.load(Ordering::Acquire) < 1 && Instant::now() < limit {
            harness.take_wake(Duration::from_millis(10));
        }
        assert!(woke.load(Ordering::Acquire) >= 1, "box check did not wake");
        state.1.update(|r| r.move_queued_messages(&sessions));
        (
            state.0.with(|r| r.msg_queue.phase_of("tab-hold")),
            state.0.with(|r| r.msg_queue.count_for_tab("tab-hold")),
            transport.fresh_calls.load(Ordering::Acquire),
        )
    };

    // Old empty + fresh full -> MUST stay in Hold (keeps "second" queued).
    let (phase_a, count_a, fresh_a) = run_case(Arc::clone(&empty_box), Arc::clone(&draft_box));
    assert!(fresh_a >= 1, "must read fresh snapshot");
    assert!(
        matches!(
            phase_a,
            Phase::Hold {
                reason: HoldReason::HasDraft,
                ..
            }
        ),
        "expected Hold(HasDraft), got {phase_a:?}"
    );
    assert_eq!(count_a, 1);

    // Old full + fresh empty -> MUST leave Hold and advance to handover.
    let (phase_b, _count_b, fresh_b) = run_case(draft_box, empty_box);
    assert!(fresh_b >= 1, "must read fresh snapshot");
    assert!(
        !matches!(phase_b, Phase::Hold { .. }),
        "expected to leave Hold when fresh box is empty, got {phase_b:?}"
    );
    assert!(
        matches!(phase_b, Phase::Saving(_) | Phase::HandingOver(_)),
        "expected handover to start, got {phase_b:?}"
    );
}

#[test]
fn review6_1_restart_waits_for_lock_off_window_thread() {
    let dir = temp_dir("rusterm-mq-r6-wait");
    let mut seed = MsgQueue::default();
    seed.enqueue(sample(7, "tab-r", Some(1), "after-restart"))
        .unwrap();
    seed.save_for_restart(&dir).unwrap();

    // Window 1 holds the exclusive lock while shutting down.
    let mut win1 =
        crate::resume_guard::tests::rusterm(vec![crate::resume_guard::tests::tab(None, None)]);
    let _ = win1.start_msg_queue_from_disk(&dir, Instant::now());
    assert!(win1.msg_queue.store_dir().is_some());

    let woke = Arc::new(AtomicBool::new(false));
    let woke_rx = Arc::clone(&woke);
    let dir_setup = dir.clone();
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-r".to_owned();
    session.live = Some(10);
    session.program = Program::Claude;
    session.reported = true;
    session.status = Status::Running;
    let win2 = crate::resume_guard::tests::rusterm(vec![session]);
    let started = Instant::now();
    let (mut harness, state, sessions) =
        crate::resume_guard::tests::open_with(win2, None, move |cx, state| {
            let (tx, rx) = cx.channel();
            cx.receive(rx, move |told| {
                if matches!(told, Told::TextsAreLate) {
                    woke_rx.store(true, Ordering::Release);
                }
            });
            state.1.update(|r| {
                r.starts.tx = Some(tx);
                let immediate = r.start_msg_queue_from_disk_wait(&dir_setup, true, Instant::now());
                assert!(immediate.queued.is_empty());
                assert!(r.msg_queue.store_dir().is_none());
            });
        });
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "restart lock wait must not block the window thread"
    );

    // Release win1's lock after a brief delay.
    let win1_store = std::mem::take(&mut win1.msg_queue.store);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        drop(win1_store);
    });
    let limit = Instant::now() + Duration::from_secs(2);
    while !woke.load(Ordering::Acquire) && Instant::now() < limit {
        harness.take_wake(Duration::from_millis(20));
    }
    assert!(
        woke.load(Ordering::Acquire),
        "lock handoff must wake window"
    );
    assert!(state.0.with(|r| r.msg_queue_is_due(&sessions)));
    state.1.update(|r| r.move_queued_messages(&sessions));
    assert_eq!(state.0.with(|r| r.msg_queue.store_dir()), Some(dir.clone()));
    assert_eq!(state.0.with(|r| r.msg_queue.count_for_tab("tab-r")), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn review6_1_window_without_saved_file_stays_in_memory() {
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-mem".to_owned();
    session.live = Some(10);
    session.program = Program::Claude;
    session.reported = true;
    session.status = Status::Idle;
    let mut rusterm = crate::resume_guard::tests::rusterm(vec![session]);
    assert!(rusterm.msg_queue.store_dir().is_none());
    rusterm
        .msg_queue
        .enqueue(sample(1, "tab-mem", Some(1), "in-memory"))
        .unwrap();
    let (_window, state, sessions) = crate::resume_guard::tests::open(rusterm, None);
    // Without a saved file, Saving completes immediately in memory (never Retry/SaveFailed).
    state.1.update(|r| r.move_queued_messages(&sessions));
    assert!(!matches!(
        state.0.with(|r| r.msg_queue.phase_of("tab-mem")),
        Phase::Retry {
            reason: RetryReason::SaveFailed,
            ..
        }
    ));
}

struct GatedDeliveryTransport {
    calls: AtomicUsize,
    entered: Arc<(Mutex<bool>, Condvar)>,
    release: Arc<(Mutex<bool>, Condvar)>,
}

impl SessionTransport for GatedDeliveryTransport {
    fn write_user(&self, _: &[u8]) -> std::io::Result<()> {
        Ok(())
    }
    fn send_control_input(&self, _: &str, _: bool) -> std::io::Result<()> {
        Ok(())
    }
    fn resize(&self, _: u16, _: u16, _: u16, _: u16) -> std::io::Result<()> {
        Ok(())
    }
    fn scroll(&self, _: i32) {}
    fn scroll_to_bottom(&self) {}
    fn snapshot(&self) -> Arc<Snapshot> {
        Arc::new(crate::terminal::snapshot_from_vt(80, 24, b""))
    }
    fn fresh_snapshot(&self) -> std::io::Result<Arc<Snapshot>> {
        Ok(self.snapshot())
    }
    fn tail_lines(&self, _: usize) -> Vec<String> {
        Vec::new()
    }
    fn text_between(&self, _: crate::terminal::Position, _: crate::terminal::Position) -> String {
        String::new()
    }
    fn copy_between(
        &self,
        _: crate::terminal::Position,
        _: crate::terminal::Position,
        done: CopyDone,
    ) {
        done(Some(String::new()));
    }
    fn program_status(&self) -> (Option<ExitStatus>, Option<ProgramStatus>) {
        (None, None)
    }
    fn acknowledge_status(&self) {}
    fn prompt(&self) -> Prompt {
        Prompt::Busy
    }
    fn type_at_prompt(&self, _: &str) -> std::io::Result<Prompt> {
        Ok(Prompt::Busy)
    }
    fn pid(&self) -> Option<u32> {
        None
    }
    fn terminate(&self) {}
    fn wait(&self) {}
    fn user_input_seq(&self) -> u64 {
        0
    }
    fn user_keys(&self) -> u64 {
        0
    }
    fn turn_marks(&self) -> crate::turn_over::TurnMarks {
        crate::turn_over::TurnMarks::default()
    }
    fn note_user_key(&self) {}
    fn search(&self, _: &str, done: SearchDone) {
        done(Some(Vec::new()));
    }
    fn scroll_to_match(&self, _: &str, _: SearchMatch) -> Option<SearchMatch> {
        None
    }
    fn clear_scrollback(&self) -> bool {
        false
    }
    fn follow_match(&self, _: &str, _: SearchMatch, done: FollowDone) {
        done(None);
    }
    fn clear_later(&self, done: ClearDone) {
        done(false);
    }
    fn write_checked(&self, _: usize, _: MakeSteps, done: SentDone) -> std::io::Result<()> {
        done(false);
        Ok(())
    }
    fn deliver(&self, _: Message) -> deliver::Answer {
        self.calls.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut e) = self.entered.0.lock() {
            *e = true;
            self.entered.1.notify_all();
        }
        if let Ok(guard) = self.release.0.lock() {
            drop(self.release.1.wait_while(guard, |released| !*released));
        }
        deliver::Answer::Sent(deliver::Draft::None)
    }
    fn hold_input(&self, _: Hold) {}
    fn drop_input(&self) {}
    fn flush(&self, _: Instant) -> bool {
        true
    }
    fn logical_line(&self, _: usize) -> Option<LogicalLine> {
        None
    }
    fn set_shown(&self, _: bool) {}
    fn sync_state(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn is_current(&self) -> bool {
        true
    }
    fn last_keys(&self) -> LastKeys {
        LastKeys::default()
    }
}

#[test]
fn review8_1_no_lock_file_when_empty_and_two_windows_lazy_lock() {
    let dir = temp_dir("rusterm-mq-r8-lazy");
    let now = Instant::now();

    let make_window = |tab_id: &str, live: SessionId, dir: &Path| {
        let mut session = crate::resume_guard::tests::tab(None, None);
        session.tab_id = tab_id.to_owned();
        session.live = Some(live);
        session.program = Program::Claude;
        session.reported = true;
        session.status = Status::Idle;
        let mut r = crate::resume_guard::tests::rusterm(vec![session]);
        let loaded = r.start_msg_queue_from_disk(dir, now);
        assert!(loaded.queued.is_empty());
        r
    };

    // Both windows open with no saved queue: the folder must stay untouched.
    let win1 = make_window("tab-1", 10, &dir);
    let win2 = make_window("tab-2", 20, &dir);
    assert!(
        !dir.join(LOCK_FILE).exists(),
        "empty window must not create {LOCK_FILE}"
    );
    assert!(!dir.join(RESTART_FILE).exists());
    assert!(win1.msg_queue.store_dir().is_none());
    assert!(win2.msg_queue.store_dir().is_none());

    let entered1 = Arc::new((Mutex::new(false), Condvar::new()));
    let release1 = Arc::new((Mutex::new(false), Condvar::new()));
    let t1 = Arc::new(GatedDeliveryTransport {
        calls: AtomicUsize::new(0),
        entered: Arc::clone(&entered1),
        release: Arc::clone(&release1),
    });
    let entered2 = Arc::new((Mutex::new(false), Condvar::new()));
    let release2 = Arc::new((Mutex::new(true), Condvar::new()));
    let t2 = Arc::new(GatedDeliveryTransport {
        calls: AtomicUsize::new(0),
        entered: Arc::clone(&entered2),
        release: Arc::clone(&release2),
    });

    let woke1 = Arc::new(AtomicUsize::new(0));
    let woke1_tx = Arc::clone(&woke1);
    let (mut h1, s1, sessions1) =
        crate::resume_guard::tests::open_with(win1, None, move |cx, state| {
            let (tx, rx) = cx.channel();
            cx.receive(rx, move |told| {
                if matches!(told, Told::TextsAreLate) {
                    woke1_tx.fetch_add(1, Ordering::AcqRel);
                }
            });
            state.1.update(|r| r.starts.tx = Some(tx));
        });
    sessions1.insert_test_transport(10, "tab-1", Arc::clone(&t1) as Arc<dyn SessionTransport>);

    let woke2 = Arc::new(AtomicUsize::new(0));
    let woke2_tx = Arc::clone(&woke2);
    let (mut h2, s2, sessions2) =
        crate::resume_guard::tests::open_with(win2, None, move |cx, state| {
            let (tx, rx) = cx.channel();
            cx.receive(rx, move |told| {
                if matches!(told, Told::TextsAreLate) {
                    woke2_tx.fetch_add(1, Ordering::AcqRel);
                }
            });
            state.1.update(|r| r.starts.tx = Some(tx));
        });
    sessions2.insert_test_transport(20, "tab-2", Arc::clone(&t2) as Arc<dyn SessionTransport>);

    // Window 1 gets message 1: acquires the lock, writes RESTART_FILE, starts delivery.
    s1.1.update(|r| {
        r.msg_queue
            .enqueue(sample(1, "tab-1", Some(1), "from-win1"))
            .unwrap();
        r.move_queued_messages(&sessions1);
    });
    let limit = Instant::now() + Duration::from_secs(2);
    while !*entered1.0.lock().unwrap() && Instant::now() < limit {
        h1.take_wake(Duration::from_millis(10));
        s1.1.update(|r| r.move_queued_messages(&sessions1));
    }
    assert!(*entered1.0.lock().unwrap(), "win1 should enter delivery");
    assert_eq!(s1.0.with(|r| r.msg_queue.store_dir()), Some(dir.clone()));
    assert!(dir.join(LOCK_FILE).exists());
    let disk1: PersistedSnapshot =
        serde_json::from_slice(&std::fs::read(dir.join(RESTART_FILE)).unwrap()).unwrap();
    assert_eq!(disk1.in_flight.len(), 1);
    assert_eq!(disk1.in_flight[0].id, 1);

    // Window 2 gets message 2: lock is taken, so win2 stays in memory without touching disk.
    let mut msg2 = sample(2, "tab-2", Some(2), "from-win2");
    msg2.expected_live = Some(20);
    s2.1.update(|r| {
        r.msg_queue.enqueue(msg2).unwrap();
        r.move_queued_messages(&sessions2);
    });
    let limit = Instant::now() + Duration::from_secs(2);
    while !*entered2.0.lock().unwrap() && Instant::now() < limit {
        h2.take_wake(Duration::from_millis(10));
        s2.1.update(|r| r.move_queued_messages(&sessions2));
    }
    assert!(*entered2.0.lock().unwrap(), "win2 should enter delivery");
    assert!(s2.0.with(|r| r.msg_queue.store_dir()).is_none());
    let disk2: PersistedSnapshot =
        serde_json::from_slice(&std::fs::read(dir.join(RESTART_FILE)).unwrap()).unwrap();
    assert_eq!(disk2.in_flight.len(), 1);
    assert_eq!(disk2.in_flight[0].id, 1);

    // Release win1 and confirm each message is delivered exactly once.
    if let Ok(mut rel) = release1.0.lock() {
        *rel = true;
        release1.1.notify_all();
    }
    let limit = Instant::now() + Duration::from_secs(2);
    while (s1
        .0
        .with(|r| matches!(r.msg_queue.phase_of("tab-1"), Phase::HandingOver(_)))
        || s2
            .0
            .with(|r| matches!(r.msg_queue.phase_of("tab-2"), Phase::HandingOver(_))))
        && Instant::now() < limit
    {
        h1.take_wake(Duration::from_millis(10));
        h2.take_wake(Duration::from_millis(10));
        s1.1.update(|r| r.move_queued_messages(&sessions1));
        s2.1.update(|r| r.move_queued_messages(&sessions2));
    }
    assert_eq!(t1.calls.load(Ordering::Acquire), 1);
    assert_eq!(t2.calls.load(Ordering::Acquire), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn review9_1_late_lock_backs_off_when_saved_queue_exists() {
    let dir = temp_dir("rusterm-mq-r9-late-lock");
    let now = Instant::now();

    // Window B starts first with no saved queue (no lock file created yet).
    let mut session_b = crate::resume_guard::tests::tab(None, None);
    session_b.tab_id = "tab-b".to_owned();
    session_b.live = Some(20);
    session_b.program = Program::Claude;
    session_b.reported = true;
    session_b.status = Status::Idle;
    let mut win_b = crate::resume_guard::tests::rusterm(vec![session_b]);
    let loaded_b = win_b.start_msg_queue_from_disk(&dir, now);
    assert!(loaded_b.queued.is_empty());
    assert!(!dir.join(LOCK_FILE).exists());
    assert!(win_b.msg_queue.store_dir().is_none());

    // Window A opens on the same folder, saves a queued message, and exits.
    let mut win_a =
        crate::resume_guard::tests::rusterm(vec![crate::resume_guard::tests::tab(None, None)]);
    let _ = win_a.start_msg_queue_from_disk(&dir, now);
    win_a
        .msg_queue
        .enqueue(sample(101, "tab-a", Some(1), "from-a"))
        .unwrap();
    let dir_a = win_a.msg_queue.ensure_store_dir().expect("win_a owns lock");
    assert_eq!(dir_a, dir);
    win_a.msg_queue.save_for_restart(&dir_a).unwrap();
    let before_bytes = std::fs::read(dir.join(RESTART_FILE)).unwrap();
    drop(win_a);

    // Window B now gets its first message, sends and delivers it, and ends.
    let entered_b = Arc::new((Mutex::new(false), Condvar::new()));
    let release_b = Arc::new((Mutex::new(true), Condvar::new()));
    let transport_b = Arc::new(GatedDeliveryTransport {
        calls: AtomicUsize::new(0),
        entered: Arc::clone(&entered_b),
        release: Arc::clone(&release_b),
    });
    let woke_b = Arc::new(AtomicUsize::new(0));
    let woke_b_tx = Arc::clone(&woke_b);
    let (mut h_b, s_b, sessions_b) =
        crate::resume_guard::tests::open_with(win_b, None, move |cx, state| {
            let (tx, rx) = cx.channel();
            cx.receive(rx, move |told| {
                if matches!(told, Told::TextsAreLate) {
                    woke_b_tx.fetch_add(1, Ordering::AcqRel);
                }
            });
            state.1.update(|r| r.starts.tx = Some(tx));
        });
    sessions_b.insert_test_transport(
        20,
        "tab-b",
        Arc::clone(&transport_b) as Arc<dyn SessionTransport>,
    );
    let mut msg_b = sample(202, "tab-b", Some(2), "from-b");
    msg_b.expected_live = Some(20);
    s_b.1.update(|r| {
        r.msg_queue.enqueue(msg_b).unwrap();
        r.move_queued_messages(&sessions_b);
    });
    let limit = Instant::now() + Duration::from_secs(2);
    while s_b.0.with(|r| {
        matches!(
            r.msg_queue.phase_of("tab-b"),
            Phase::Saving(_) | Phase::HandingOver(_)
        )
    }) && Instant::now() < limit
    {
        h_b.take_wake(Duration::from_millis(10));
        s_b.1.update(|r| r.move_queued_messages(&sessions_b));
    }
    assert_eq!(transport_b.calls.load(Ordering::Acquire), 1);
    assert!(
        s_b.0.with(|r| r.msg_queue.store_dir()).is_none(),
        "window B must give up the lock and stay in memory when A's file exists"
    );
    drop((h_b, s_b, sessions_b));

    // Window A's saved queue file must be unchanged byte for byte.
    let after_bytes = std::fs::read(dir.join(RESTART_FILE)).unwrap();
    assert_eq!(after_bytes, before_bytes);

    // Window C starts and gets window A's message once.
    let mut win_c =
        crate::resume_guard::tests::rusterm(vec![crate::resume_guard::tests::tab(None, None)]);
    let loaded_c = win_c.start_msg_queue_from_disk(&dir, now);
    assert_eq!(loaded_c.queued.len(), 1);
    assert_eq!(loaded_c.queued[0].id, 101);
    assert_eq!(loaded_c.queued[0].raw_message, "from-a");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agy_queue_reads_box_with_tasks_and_tall_draft() {
    use crate::deliver::fake_agy::FakeAgy;
    use crate::terminal::snapshot_from_vt;

    // 0, 1, and multiple tasks on empty box -> Empty.
    for tasks in [
        vec![],
        vec!["  ● [19:33:52] cargoq test --lib … running".to_owned()],
        vec![
            "  ● [19:33:52] cargoq test --lib … running".to_owned(),
            "  ● [19:34:05] cargoq clippy … running".to_owned(),
        ],
    ] {
        let mut agy = FakeAgy::default();
        agy.columns = 80;
        agy.tasks = tasks;
        let snap = snapshot_from_vt(80, 30, agy.screen().as_bytes());
        assert_eq!(read_box_state(Program::Agy, &snap), BoxCheck::Empty);
    }

    // Tall draft with `↑ 1 more lines` -> HasDraft (never Empty).
    let mut agy = FakeAgy::default();
    agy.columns = 80;
    agy.max_box_rows = Some(13);
    agy.paste(
        &(1..=14)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    let snap = snapshot_from_vt(80, 30, agy.screen().as_bytes());
    assert_eq!(read_box_state(Program::Agy, &snap), BoxCheck::HasDraft);

    // Unrecognized task list -> Unreadable.
    let mut agy = FakeAgy::default();
    agy.columns = 80;
    agy.tasks = vec!["  not a task row".to_owned()];
    let snap = snapshot_from_vt(80, 30, agy.screen().as_bytes());
    assert_eq!(read_box_state(Program::Agy, &snap), BoxCheck::Unreadable);
}

#[test]
fn agy_queue_delivers_with_tasks_and_tall_message_without_stalling() {
    use crate::deliver::fake_agy::FakeAgy;
    use crate::terminal::{program_status_from_vt, snapshot_from_vt};

    struct AgyQueueTransport {
        agy: Mutex<FakeAgy>,
        typed: std::sync::atomic::AtomicU64,
    }

    impl SessionTransport for AgyQueueTransport {
        fn write_user(&self, bytes: &[u8]) -> std::io::Result<()> {
            self.typed.fetch_add(1, Ordering::AcqRel);
            self.agy.lock().unwrap().key(bytes);
            Ok(())
        }
        fn send_control_input(&self, _: &str, _: bool) -> std::io::Result<()> {
            Ok(())
        }
        fn resize(&self, _: u16, _: u16, _: u16, _: u16) -> std::io::Result<()> {
            Ok(())
        }
        fn scroll(&self, _: i32) {}
        fn scroll_to_bottom(&self) {}
        fn snapshot(&self) -> Arc<Snapshot> {
            let agy = self.agy.lock().unwrap();
            Arc::new(snapshot_from_vt(
                agy.columns as u16,
                30,
                agy.screen().as_bytes(),
            ))
        }
        fn fresh_snapshot(&self) -> std::io::Result<Arc<Snapshot>> {
            Ok(self.snapshot())
        }
        fn tail_lines(&self, _: usize) -> Vec<String> {
            Vec::new()
        }
        fn text_between(
            &self,
            _: crate::terminal::Position,
            _: crate::terminal::Position,
        ) -> String {
            String::new()
        }
        fn copy_between(
            &self,
            _: crate::terminal::Position,
            _: crate::terminal::Position,
            done: CopyDone,
        ) {
            done(Some(String::new()));
        }
        fn program_status(&self) -> (Option<ExitStatus>, Option<ProgramStatus>) {
            let agy = self.agy.lock().unwrap();
            (None, program_status_from_vt(agy.screen().as_bytes()))
        }
        fn acknowledge_status(&self) {}
        fn prompt(&self) -> Prompt {
            Prompt::Busy
        }
        fn type_at_prompt(&self, _: &str) -> std::io::Result<Prompt> {
            Ok(Prompt::Busy)
        }
        fn pid(&self) -> Option<u32> {
            None
        }
        fn terminate(&self) {}
        fn wait(&self) {}
        fn user_input_seq(&self) -> u64 {
            self.typed.load(Ordering::Acquire)
        }
        fn user_keys(&self) -> u64 {
            0
        }
        fn turn_marks(&self) -> crate::turn_over::TurnMarks {
            crate::turn_over::TurnMarks::default()
        }
        fn note_user_key(&self) {}
        fn search(&self, _: &str, done: SearchDone) {
            done(Some(Vec::new()));
        }
        fn scroll_to_match(&self, _: &str, _: SearchMatch) -> Option<SearchMatch> {
            None
        }
        fn clear_scrollback(&self) -> bool {
            false
        }
        fn follow_match(&self, _: &str, _: SearchMatch, done: FollowDone) {
            done(None);
        }
        fn clear_later(&self, done: ClearDone) {
            done(false);
        }
        fn write_checked(&self, _: usize, _: MakeSteps, done: SentDone) -> std::io::Result<()> {
            done(false);
            Ok(())
        }
        fn deliver(&self, message: deliver::Message) -> deliver::Answer {
            struct Handle<'a>(&'a AgyQueueTransport);
            impl deliver::Tab for Handle<'_> {
                fn look(&mut self) -> std::io::Result<crate::transport::Now> {
                    let (exit, status) = self.0.program_status();
                    Ok(crate::transport::Now {
                        screen: self.0.snapshot(),
                        exit,
                        status,
                        typed: self.0.user_input_seq(),
                    })
                }
                fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
                    self.0.write_user(bytes)
                }
                fn pause(&mut self, d: Duration) -> std::io::Result<()> {
                    std::thread::sleep(d);
                    Ok(())
                }
                fn now(&self) -> Instant {
                    Instant::now()
                }
                fn half_written(&self) -> bool {
                    false
                }
                fn at_prompt(&mut self) -> bool {
                    false
                }
                fn front_job(&mut self) -> Option<u32> {
                    Some(0)
                }
                fn front(&mut self) -> deliver::agent::Front {
                    deliver::agent::Front::Other
                }
                fn to_bottom(&mut self) {}
            }
            deliver::try_now(&mut Handle(self), &message)
        }
        fn hold_input(&self, _: Hold) {}
        fn drop_input(&self) {}
        fn flush(&self, _: Instant) -> bool {
            true
        }
        fn logical_line(&self, _: usize) -> Option<LogicalLine> {
            None
        }
        fn set_shown(&self, _: bool) {}
        fn sync_state(&self) -> std::io::Result<()> {
            Ok(())
        }
        fn is_current(&self) -> bool {
            true
        }
        fn last_keys(&self) -> LastKeys {
            LastKeys::default()
        }
    }

    let idle_agy = TabState {
        exists: true,
        program: Program::Agy,
        reported: true,
        status: Status::Idle,
        exited: false,
        live: Some(42),
        turn_over: false,
    };
    let working_agy = TabState {
        status: Status::Running,
        ..idle_agy
    };

    let mut agy = FakeAgy::default();
    agy.columns = 80;
    agy.max_box_rows = Some(13);
    agy.tasks = vec!["  ● [19:33:52] cargoq test --lib … running".to_owned()];
    let transport = AgyQueueTransport {
        agy: Mutex::new(agy),
        typed: std::sync::atomic::AtomicU64::new(0),
    };

    let tall_text = (1..=14)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut m1 = sample(1, "agy-tab", Some(1), &tall_text);
    m1.formatted = tall_text.clone();
    m1.expected_program = ProgramKind::Agy;
    m1.expected_live = Some(42);
    let mut m2 = sample(2, "agy-tab", Some(1), "follow up");
    m2.formatted = "follow up".to_owned();
    m2.expected_program = ProgramKind::Agy;
    m2.expected_live = Some(42);

    let mut q = MsgQueue::default();
    q.enqueue(m1.clone()).unwrap();
    q.enqueue(m2.clone()).unwrap();
    let now = Instant::now();

    // Deliver #1 (tall message while a background task is running).
    let d1 = start_next(&mut q, "agy-tab", idle_agy, now).expect("m1 handed over");
    let msg1 = deliver::Message {
        text: d1.formatted.clone(),
        paste: false,
        call: crate::control::Call::default(),
        came: now,
        whom: For::Anyone,
        met: deliver::Met::default(),
        guard: deliver::TurnGuard::default(),
    };
    let ans1 = deliver::deliver_until_if(&transport, &msg1, now + Duration::from_secs(5), || false);
    assert_eq!(
        ans1,
        DeliverOr::Answer(deliver::Answer::Sent(deliver::Draft::None))
    );
    finish_delivered(&mut q, "agy-tab", &d1, now);
    // Simulate agy reporting working then returning to idle.
    q.apply_event(
        "agy-tab",
        StepEvent::Tick,
        working_agy,
        now + Duration::from_secs(1),
    );
    q.apply_event(
        "agy-tab",
        StepEvent::Tick,
        idle_agy,
        now + Duration::from_secs(2),
    );

    // Deliver #2 right behind #1 — must not stall!
    let d2 = start_next(&mut q, "agy-tab", idle_agy, now + Duration::from_secs(2))
        .expect("m2 handed over");
    let msg2 = deliver::Message {
        text: d2.formatted.clone(),
        paste: false,
        call: crate::control::Call::default(),
        came: now + Duration::from_secs(2),
        whom: For::Anyone,
        met: deliver::Met::default(),
        guard: deliver::TurnGuard::default(),
    };
    let ans2 = deliver::deliver_until_if(&transport, &msg2, now + Duration::from_secs(7), || false);
    assert_eq!(
        ans2,
        DeliverOr::Answer(deliver::Answer::Sent(deliver::Draft::None))
    );
    finish_delivered(&mut q, "agy-tab", &d2, now + Duration::from_secs(3));

    let sent = transport.agy.lock().unwrap().sent.clone();
    assert_eq!(sent, vec![tall_text, "follow up".to_owned()]);
    assert!(q.list_for_tab("agy-tab").is_empty());
}

#[test]
fn issue_540_not_shown_holds_queue_so_next_message_is_not_sent_behind_it() {
    let answer = deliver::Answer::Not {
        stage: deliver::Stage::InBox,
        why: deliver::Why::NotShown,
        stashed: false,
    };
    assert!(is_unclear_delivery(answer));
    assert!(!is_retryable_delivery(answer));

    let now = Instant::now();
    let idle_agy = TabState {
        exists: true,
        program: Program::Agy,
        reported: true,
        status: Status::Idle,
        exited: false,
        live: Some(9),
        turn_over: false,
    };
    let mut q = MsgQueue::default();
    let mut m1 = sample(1, "agy-tab", Some(9), "first long msg");
    m1.expected_program = ProgramKind::Agy;
    m1.expected_live = Some(9);
    let mut m2 = sample(2, "agy-tab", Some(9), "second msg");
    m2.expected_program = ProgramKind::Agy;
    m2.expected_live = Some(9);
    q.enqueue(m1).unwrap();
    q.enqueue(m2).unwrap();

    let d1 = start_next(&mut q, "agy-tab", idle_agy, now).expect("m1 handed over");
    let reply_json = delivery_reply_json(answer, &d1);
    assert_eq!(reply_json["outcome"], serde_json::json!(Outcome::Unknown));
    let reason = answer.reason().expect("reason");
    assert!(
        reason.contains("still be in the input box"),
        "expected reason to say text can remain in input box, got: {reason}"
    );

    let effects = q.apply_event(
        "agy-tab",
        StepEvent::Delivered {
            msg_id: d1.id,
            delivered: false,
            retryable: false,
            unclear: true,
            reason: Some(reason),
            to_session_id: Some(9),
            reply_json,
        },
        idle_agy,
        now,
    );
    assert!(effects
        .iter()
        .any(|e| matches!(e, StepEffect::SettleUnknown { .. })));
    assert!(matches!(
        q.phase_of("agy-tab"),
        Phase::Hold {
            reason: HoldReason::Unknown,
            ..
        }
    ));

    // Message #2 must remain queued and must NOT start delivery while Hold is active.
    assert!(start_next(&mut q, "agy-tab", idle_agy, now + Duration::from_secs(1)).is_none());
    assert_eq!(q.list_for_tab("agy-tab").len(), 1);
    assert_eq!(q.list_for_tab("agy-tab")[0].id, 2);

    // Even after HOLD_LIMIT, when the box still contains the leftover message,
    // the queue checks the box and stays in Hold instead of sending message #2.
    let tick_effects = q.apply_event(
        "agy-tab",
        StepEvent::Tick,
        idle_agy,
        now + HOLD_LIMIT + Duration::from_secs(1),
    );
    assert!(tick_effects
        .iter()
        .any(|e| matches!(e, StepEffect::CheckBox)));
    let checked_effects = q.apply_event(
        "agy-tab",
        StepEvent::BoxChecked {
            result: BoxCheck::HasDraft,
        },
        idle_agy,
        now + HOLD_LIMIT + Duration::from_secs(1),
    );
    assert!(checked_effects.is_empty());
    assert!(matches!(
        q.phase_of("agy-tab"),
        Phase::Hold {
            reason: HoldReason::HasDraft,
            ..
        }
    ));
    assert!(start_next(
        &mut q,
        "agy-tab",
        idle_agy,
        now + HOLD_LIMIT + Duration::from_secs(2)
    )
    .is_none());
}

#[test]
fn queue_560_retry_backoff_grows_even_when_box_check_says_empty_and_resets() {
    let now = Instant::now();
    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "t1", Some(1), "first")).unwrap();
    let msg = start_next(&mut q, "t1", idle_claude(), now).unwrap();

    // First refusal -> 2 s.
    q.apply_event(
        "t1",
        StepEvent::Delivered {
            msg_id: msg.id,
            delivered: false,
            retryable: true,
            unclear: false,
            reason: Some("blocked".to_owned()),
            to_session_id: Some(10),
            reply_json: serde_json::json!({}),
        },
        idle_claude(),
        now,
    );
    let mut t = now;
    let mut observed = Vec::new();
    for expected in [4u64, 8, 16, 30, 30] {
        t = q.next_wake_at().unwrap();
        let effs = q.apply_event("t1", StepEvent::Tick, idle_claude(), t);
        assert_eq!(effs, vec![StepEffect::CheckBox]);
        // Box check disagrees and says Empty -> Saving -> HandingOver -> delivery refuses again.
        q.apply_event(
            "t1",
            StepEvent::BoxChecked {
                result: BoxCheck::Empty,
            },
            idle_claude(),
            t,
        );
        q.apply_event(
            "t1",
            StepEvent::Saved {
                msg_id: msg.id,
                result: Ok(()),
            },
            idle_claude(),
            t,
        );
        q.apply_event(
            "t1",
            StepEvent::Delivered {
                msg_id: msg.id,
                delivered: false,
                retryable: true,
                unclear: false,
                reason: Some("blocked".to_owned()),
                to_session_id: Some(10),
                reply_json: serde_json::json!({}),
            },
            idle_claude(),
            t,
        );
        let Phase::Retry { delay, .. } = q.phase_of("t1") else {
            panic!("expected Retry");
        };
        observed.push(delay.as_secs());
        assert_eq!(delay.as_secs(), expected);
    }
    assert_eq!(observed, vec![4, 8, 16, 30, 30]);

    // Reset 1: agent works in between -> starts again at 2 s.
    let busy = TabState {
        status: Status::Running,
        ..idle_claude()
    };
    q.apply_event("t1", StepEvent::Tick, busy, t + Duration::from_secs(1));
    assert_eq!(q.phase_of("t1"), Phase::Ready);
    let msg = start_next(&mut q, "t1", idle_claude(), t + Duration::from_secs(2)).unwrap();
    q.apply_event(
        "t1",
        StepEvent::Delivered {
            msg_id: msg.id,
            delivered: false,
            retryable: true,
            unclear: false,
            reason: Some("blocked".to_owned()),
            to_session_id: Some(10),
            reply_json: serde_json::json!({}),
        },
        idle_claude(),
        t + Duration::from_secs(2),
    );
    let Phase::Retry { delay, .. } = q.phase_of("t1") else {
        panic!("expected Retry");
    };
    assert_eq!(delay, RETRY_DELAY);

    // Grow to 4 s, then Reset 2: another message becomes first in line (withdraw #1).
    let t2 = q.next_wake_at().unwrap();
    q.apply_event("t1", StepEvent::Tick, idle_claude(), t2);
    q.enqueue(sample(2, "t1", Some(1), "second")).unwrap();
    q.withdraw(1, Some(1)).unwrap();
    let msg2 = start_next(&mut q, "t1", idle_claude(), t2).unwrap();
    assert_eq!(msg2.id, 2);
    q.apply_event(
        "t1",
        StepEvent::Delivered {
            msg_id: msg2.id,
            delivered: false,
            retryable: true,
            unclear: false,
            reason: Some("blocked".to_owned()),
            to_session_id: Some(10),
            reply_json: serde_json::json!({}),
        },
        idle_claude(),
        t2,
    );
    let Phase::Retry { delay, .. } = q.phase_of("t1") else {
        panic!("expected Retry");
    };
    assert_eq!(delay, RETRY_DELAY);

    // Grow to 4 s, then Reset 3: message #2 is handed over -> #3 starts at 2 s.
    let t3 = q.next_wake_at().unwrap();
    q.apply_event("t1", StepEvent::Tick, idle_claude(), t3);
    q.enqueue(sample(3, "t1", Some(1), "third")).unwrap();
    q.apply_event(
        "t1",
        StepEvent::BoxChecked {
            result: BoxCheck::Empty,
        },
        idle_claude(),
        t3,
    );
    q.apply_event(
        "t1",
        StepEvent::Saved {
            msg_id: 2,
            result: Ok(()),
        },
        idle_claude(),
        t3,
    );
    q.apply_event(
        "t1",
        StepEvent::Delivered {
            msg_id: 2,
            delivered: true,
            retryable: false,
            unclear: false,
            reason: None,
            to_session_id: Some(10),
            reply_json: serde_json::json!({}),
        },
        idle_claude(),
        t3,
    );
    q.apply_event("t1", StepEvent::Tick, busy, t3);
    q.apply_event("t1", StepEvent::Tick, idle_claude(), t3);
    let msg3 = start_next(&mut q, "t1", idle_claude(), t3).unwrap();
    assert_eq!(msg3.id, 3);
    q.apply_event(
        "t1",
        StepEvent::Delivered {
            msg_id: 3,
            delivered: false,
            retryable: true,
            unclear: false,
            reason: Some("blocked".to_owned()),
            to_session_id: Some(10),
            reply_json: serde_json::json!({}),
        },
        idle_claude(),
        t3,
    );
    let Phase::Retry { delay, .. } = q.phase_of("t1") else {
        panic!("expected Retry");
    };
    assert_eq!(delay, RETRY_DELAY);
}

#[test]
fn queue_560_read_box_state_matches_delivery_table_for_codex_and_agy() {
    use crate::deliver::fake_agy::FakeAgy;
    use crate::deliver::fake_codex::FakeCodex;
    use crate::terminal::snapshot_from_vt;

    let mut codex_empty = FakeCodex::default();
    let mut codex_draft = FakeCodex::default();
    codex_draft.key(b"mine");
    let mut codex_shell = FakeCodex::default();
    codex_shell.key(b"!");
    let codex_page = FakeCodex {
        page: true,
        ..FakeCodex::default()
    };
    let codex_menu = FakeCodex {
        menu_stays: true,
        ..FakeCodex::default()
    };
    let codex_no_paste = format!("{}\x1b[?2004l", codex_empty.screen());

    for (name, screen, expected) in [
        ("codex empty", codex_empty.screen(), BoxCheck::Empty),
        ("codex draft", codex_draft.screen(), BoxCheck::HasDraft),
        ("codex shell", codex_shell.screen(), BoxCheck::HasDraft),
        ("codex page", codex_page.screen(), BoxCheck::Unreadable),
        ("codex menu", codex_menu.screen(), BoxCheck::HasDraft),
        ("codex no paste", codex_no_paste, BoxCheck::Unreadable),
    ] {
        let snap = snapshot_from_vt(100, 40, screen.as_bytes());
        assert_eq!(read_box_state(Program::Codex, &snap), expected, "{name}");
    }

    let mut agy_empty = FakeAgy::default();
    let mut agy_draft = FakeAgy::default();
    agy_draft.key(b"mine");
    let mut agy_shell = FakeAgy::default();
    agy_shell.key(b"!");
    let mut agy_survey = FakeAgy::default();
    agy_survey.survey = true;
    let agy_no_paste = format!("{}\x1b[?2004l", agy_empty.screen());

    for (name, screen, expected) in [
        ("agy empty", agy_empty.screen(), BoxCheck::Empty),
        ("agy draft", agy_draft.screen(), BoxCheck::HasDraft),
        ("agy shell", agy_shell.screen(), BoxCheck::HasDraft),
        ("agy survey", agy_survey.screen(), BoxCheck::Unreadable),
        ("agy no paste", agy_no_paste, BoxCheck::Unreadable),
    ] {
        let snap = snapshot_from_vt(100, 40, screen.as_bytes());
        assert_eq!(read_box_state(Program::Agy, &snap), expected, "{name}");
    }
    // Check that queue and delivery agree on the table including `last_keys`
    // (a key typed right before now -> NotDrawn, after 10 s -> Empty).
    let now = Instant::now();
    let mut recent_key = LastKeys::default();
    recent_key.note(b"0", now);
    let codex_empty_snap = snapshot_from_vt(100, 40, codex_empty.screen().as_bytes());
    let agy_empty_snap = snapshot_from_vt(100, 40, agy_empty.screen().as_bytes());
    for (program, snap) in [
        (Program::Codex, &codex_empty_snap),
        (Program::Agy, &agy_empty_snap),
    ] {
        let (check, reason) = check_box_state(program, snap, &recent_key, now, now);
        assert_eq!(check, BoxCheck::HasDraft, "{program:?}");
        assert_eq!(
            reason,
            Some(deliver::Why::NotDrawn.queued_text()),
            "{program:?}"
        );
        let (check, reason) = check_box_state(
            program,
            snap,
            &recent_key,
            now + Duration::from_secs(10),
            now + Duration::from_secs(10),
        );
        assert_eq!(check, BoxCheck::Empty, "{program:?}");
        assert_eq!(reason, None, "{program:?}");
    }
    codex_empty.page = false;
    agy_empty.survey = false;
}

#[test]
fn queue_560_msg_history_records_and_clears_queued_reason() {
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-hist-560".to_owned();
    session.live = Some(10);
    session.program = Program::Agy;
    session.reported = true;
    session.status = Status::Idle;
    let rusterm = crate::resume_guard::tests::rusterm(vec![session]);
    let (_harness, state, sessions) = crate::resume_guard::tests::open(rusterm, None);

    let msg_id = crate::keep_message(crate::MsgRecord {
        profile_id: "default".to_owned(),
        id: 0,
        from_session_id: Some(1),
        from_tab_id: None,
        from_label: "sender".to_owned(),
        tab_id: "tab-hist-560".to_owned(),
        to_session_id: Some(10),
        to_name: None,
        workspace: "ws".to_owned(),
        message: "hello".to_owned(),
        status: "queued".to_owned(),
        reason: None,
        outcome_unknown: false,
        sent_at_ms: 0,
    });
    let mut msg = sample(msg_id, "tab-hist-560", Some(1), "hello");
    msg.expected_program = ProgramKind::Agy;
    let now = Instant::now();
    let blocked_reason = deliver::Answer::Not {
        stage: deliver::Stage::Untouched,
        why: deliver::Why::NotDrawn,
        stashed: false,
    }
    .queued_reason()
    .unwrap();
    let tab_state = TabState {
        exists: true,
        program: Program::Agy,
        reported: true,
        status: Status::Idle,
        exited: false,
        live: Some(10),
        turn_over: false,
    };
    state.1.update(|r| {
        r.msg_queue.enqueue(msg.clone()).unwrap();
        let effs = r
            .msg_queue
            .apply_event("tab-hist-560", StepEvent::Tick, tab_state, now);
        assert!(effs
            .iter()
            .any(|e| matches!(e, StepEffect::SaveForHandover(_))));
        let effs = r.msg_queue.apply_event(
            "tab-hist-560",
            StepEvent::Saved {
                msg_id,
                result: Ok(()),
            },
            tab_state,
            now,
        );
        assert!(effs
            .iter()
            .any(|e| matches!(e, StepEffect::StartDelivery(_))));
        let effs = r.msg_queue.apply_event(
            "tab-hist-560",
            StepEvent::Delivered {
                msg_id,
                delivered: false,
                retryable: true,
                unclear: false,
                reason: Some(blocked_reason.clone()),
                to_session_id: Some(10),
                reply_json: serde_json::json!({}),
            },
            tab_state,
            now,
        );
        r.execute_queue_effects("tab-hist-560", effs, tab_state, &sessions, now);
    });
    let entry = || {
        crate::msg_hub()
            .lock()
            .unwrap()
            .history
            .iter()
            .find(|r| r.id == msg_id)
            .map(|r| (r.status.clone(), r.reason.clone()))
            .unwrap()
    };
    assert_eq!(entry(), ("queued".to_owned(), Some(blocked_reason)));

    // When a later BoxChecked finds another obstacle, msg history updates to it.
    let no_box_reason = deliver::Why::NoBox.text().to_owned();
    state.1.update(|r| {
        r.msg_queue
            .pending_events
            .lock()
            .unwrap()
            .push(PendingEvent {
                tab_id: "tab-hist-560".to_owned(),
                event: StepEvent::BoxChecked {
                    result: BoxCheck::Unreadable,
                },
                reason: Some(no_box_reason.clone()),
            });
        r.move_queued_messages(&sessions);
    });
    assert_eq!(entry(), ("queued".to_owned(), Some(no_box_reason)));

    // When the agent starts working, Retry transitions to Ready and clears the obstacle reason.
    state.1.update(|r| {
        let (_, ws, idx) = r.place_of("tab-hist-560").unwrap();
        r.workspaces[ws].sessions[idx].status = Status::Running;
        r.move_queued_messages(&sessions);
    });
    assert_eq!(entry(), ("queued".to_owned(), None));
}

#[test]
fn queue_560_two_messages_behind_draft_arrive_in_order_once() {
    use crate::deliver::fake_agy::FakeAgy;
    use crate::terminal::{program_status_from_vt, snapshot_from_vt};

    struct DraftAgyTransport {
        agy: Mutex<FakeAgy>,
        typed: std::sync::atomic::AtomicU64,
    }

    impl SessionTransport for DraftAgyTransport {
        fn write_user(&self, bytes: &[u8]) -> std::io::Result<()> {
            self.typed.fetch_add(1, Ordering::AcqRel);
            self.agy.lock().unwrap().key(bytes);
            Ok(())
        }
        fn send_control_input(&self, _: &str, _: bool) -> std::io::Result<()> {
            Ok(())
        }
        fn resize(&self, _: u16, _: u16, _: u16, _: u16) -> std::io::Result<()> {
            Ok(())
        }
        fn scroll(&self, _: i32) {}
        fn scroll_to_bottom(&self) {}
        fn snapshot(&self) -> Arc<Snapshot> {
            let agy = self.agy.lock().unwrap();
            Arc::new(snapshot_from_vt(
                agy.columns as u16,
                30,
                agy.screen().as_bytes(),
            ))
        }
        fn fresh_snapshot(&self) -> std::io::Result<Arc<Snapshot>> {
            Ok(self.snapshot())
        }
        fn tail_lines(&self, _: usize) -> Vec<String> {
            Vec::new()
        }
        fn text_between(
            &self,
            _: crate::terminal::Position,
            _: crate::terminal::Position,
        ) -> String {
            String::new()
        }
        fn copy_between(
            &self,
            _: crate::terminal::Position,
            _: crate::terminal::Position,
            done: CopyDone,
        ) {
            done(Some(String::new()));
        }
        fn program_status(&self) -> (Option<ExitStatus>, Option<ProgramStatus>) {
            let agy = self.agy.lock().unwrap();
            (None, program_status_from_vt(agy.screen().as_bytes()))
        }
        fn acknowledge_status(&self) {}
        fn prompt(&self) -> Prompt {
            Prompt::Busy
        }
        fn type_at_prompt(&self, _: &str) -> std::io::Result<Prompt> {
            Ok(Prompt::Busy)
        }
        fn pid(&self) -> Option<u32> {
            None
        }
        fn terminate(&self) {}
        fn wait(&self) {}
        fn user_input_seq(&self) -> u64 {
            self.typed.load(Ordering::Acquire)
        }
        fn user_keys(&self) -> u64 {
            0
        }
        fn turn_marks(&self) -> crate::turn_over::TurnMarks {
            crate::turn_over::TurnMarks::default()
        }
        fn note_user_key(&self) {}
        fn search(&self, _: &str, done: SearchDone) {
            done(Some(Vec::new()));
        }
        fn scroll_to_match(&self, _: &str, _: SearchMatch) -> Option<SearchMatch> {
            None
        }
        fn clear_scrollback(&self) -> bool {
            false
        }
        fn follow_match(&self, _: &str, _: SearchMatch, done: FollowDone) {
            done(None);
        }
        fn clear_later(&self, done: ClearDone) {
            done(false);
        }
        fn write_checked(&self, _: usize, _: MakeSteps, done: SentDone) -> std::io::Result<()> {
            done(false);
            Ok(())
        }
        fn deliver(&self, message: deliver::Message) -> deliver::Answer {
            struct Handle<'a>(&'a DraftAgyTransport);
            impl deliver::Tab for Handle<'_> {
                fn look(&mut self) -> std::io::Result<crate::transport::Now> {
                    let (exit, status) = self.0.program_status();
                    Ok(crate::transport::Now {
                        screen: self.0.snapshot(),
                        exit,
                        status,
                        typed: self.0.user_input_seq(),
                    })
                }
                fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
                    self.0.write_user(bytes)
                }
                fn pause(&mut self, d: Duration) -> std::io::Result<()> {
                    std::thread::sleep(d);
                    Ok(())
                }
                fn now(&self) -> Instant {
                    Instant::now()
                }
                fn half_written(&self) -> bool {
                    false
                }
                fn at_prompt(&mut self) -> bool {
                    false
                }
                fn to_bottom(&mut self) {}
                fn front_job(&mut self) -> Option<u32> {
                    Some(0)
                }
                fn front(&mut self) -> deliver::agent::Front {
                    deliver::agent::Front::Other
                }
            }
            deliver::try_now(&mut Handle(self), &message)
        }
        fn hold_input(&self, _: Hold) {}
        fn drop_input(&self) {}
        fn flush(&self, _: Instant) -> bool {
            true
        }
        fn logical_line(&self, _: usize) -> Option<LogicalLine> {
            None
        }
        fn set_shown(&self, _: bool) {}
        fn sync_state(&self) -> std::io::Result<()> {
            Ok(())
        }
        fn is_current(&self) -> bool {
            true
        }
        fn last_keys(&self) -> LastKeys {
            LastKeys::default()
        }
    }

    let mut agy = FakeAgy::default();
    agy.key(b"draft");
    let transport = Arc::new(DraftAgyTransport {
        agy: Mutex::new(agy),
        typed: std::sync::atomic::AtomicU64::new(0),
    });

    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-two-560".to_owned();
    session.live = Some(10);
    session.program = Program::Agy;
    session.reported = true;
    session.status = Status::Idle;
    let rusterm = crate::resume_guard::tests::rusterm(vec![session]);
    let woke = Arc::new(AtomicUsize::new(0));
    let woke_tx = Arc::clone(&woke);
    let (mut harness, state, sessions) =
        crate::resume_guard::tests::open_with(rusterm, None, move |cx, state| {
            let (tx, rx) = cx.channel();
            cx.receive(rx, move |told| {
                if matches!(told, Told::TextsAreLate) {
                    woke_tx.fetch_add(1, Ordering::AcqRel);
                }
            });
            state.1.update(|r| r.starts.tx = Some(tx));
        });
    sessions.insert_test_transport(
        10,
        "tab-two-560",
        Arc::clone(&transport) as Arc<dyn SessionTransport>,
    );

    let mut m1 = sample(1, "tab-two-560", Some(1), "one");
    m1.expected_program = ProgramKind::Agy;
    let mut m2 = sample(2, "tab-two-560", Some(1), "two");
    m2.expected_program = ProgramKind::Agy;
    state.1.update(|r| {
        r.msg_queue.enqueue(m1).unwrap();
        r.msg_queue.enqueue(m2).unwrap();
        r.msg_queue.tabs.get_mut("tab-two-560").unwrap().phase = Phase::Retry {
            at: Instant::now() - Duration::from_secs(1),
            reason: RetryReason::Blocked,
            delay: RETRY_DELAY,
        };
        r.move_queued_messages(&sessions);
    });
    harness.take_wake(Duration::from_millis(50));
    state.1.update(|r| r.move_queued_messages(&sessions));
    assert!(transport.agy.lock().unwrap().sent.is_empty());

    // Delete the draft and let the queue retry.
    transport.agy.lock().unwrap().key(b"\x7f\x7f\x7f\x7f\x7f");
    state.1.update(|r| {
        if let Phase::Retry { at, .. } = &mut r.msg_queue.tabs.get_mut("tab-two-560").unwrap().phase
        {
            *at = Instant::now() - Duration::from_secs(1);
        }
        r.move_queued_messages(&sessions);
    });

    let wait_until = Instant::now() + Duration::from_secs(10);
    while transport.agy.lock().unwrap().sent.is_empty() && Instant::now() < wait_until {
        harness.take_wake(Duration::from_millis(20));
        state.1.update(|r| r.move_queued_messages(&sessions));
    }
    assert_eq!(transport.agy.lock().unwrap().sent.len(), 1);
    // Simulate turn completion -> idle for the second message.
    transport.agy.lock().unwrap().working = false;
    state.1.update(|r| {
        let (_, ws, idx) = r.place_of("tab-two-560").unwrap();
        r.workspaces[ws].sessions[idx].status = Status::Running;
        r.move_queued_messages(&sessions);
        r.workspaces[ws].sessions[idx].status = Status::Idle;
        r.move_queued_messages(&sessions);
    });
    let wait_until = Instant::now() + Duration::from_secs(10);
    while transport.agy.lock().unwrap().sent.len() < 2 && Instant::now() < wait_until {
        harness.take_wake(Duration::from_millis(20));
        state.1.update(|r| r.move_queued_messages(&sessions));
    }
    let sent = transport.agy.lock().unwrap().sent.clone();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent[0].ends_with("one"), "{sent:?}");
    assert!(sent[1].ends_with("two"), "{sent:?}");
}

#[test]
fn queue_560_agy_survey_dismissed_by_0_delivers_after_10s_from_retry() {
    use crate::deliver::fake_agy::FakeAgy;
    use crate::terminal::snapshot_from_vt;

    let mut agy = FakeAgy::default();
    agy.survey = true;
    // While survey is shown, check_box_state returns Unreadable / NoBox.
    let survey_snap = snapshot_from_vt(100, 40, agy.screen().as_bytes());
    let now = Instant::now();
    assert_eq!(
        check_box_state(Program::Agy, &survey_snap, &LastKeys::default(), now, now),
        (BoxCheck::Unreadable, Some(deliver::Why::NoBox.text()))
    );

    // Dismiss with `0` (never enters box).
    agy.key(b"0");
    assert!(!agy.survey && agy.text.is_empty());
    let mut keys = LastKeys::default();
    keys.note(b"0", now);
    let empty_snap = snapshot_from_vt(100, 40, agy.screen().as_bytes());

    // First try (t = 1 s) counts from its own `came` -> NotDrawn.
    assert_eq!(
        check_box_state(
            Program::Agy,
            &empty_snap,
            &keys,
            now + Duration::from_secs(1),
            now + Duration::from_secs(1),
        ),
        (
            BoxCheck::HasDraft,
            Some(deliver::Why::NotDrawn.queued_text())
        )
    );
    // Later retry (t = 10 s) counts from its own `came` -> Empty (gets through!).
    assert_eq!(
        check_box_state(
            Program::Agy,
            &empty_snap,
            &keys,
            now + Duration::from_secs(10),
            now + Duration::from_secs(10),
        ),
        (BoxCheck::Empty, None)
    );
}

#[test]
fn review_564_1_queued_reasons_name_only_the_obstacle() {
    use crate::deliver::fake_codex::FakeCodex;
    use crate::terminal::snapshot_from_vt;

    // 1. Codex with open menu: queued reason must not mention a stashed draft.
    let menu = FakeCodex {
        menu_stays: true,
        ..FakeCodex::default()
    };
    let menu_snap = snapshot_from_vt(100, 40, menu.screen().as_bytes());
    let now = Instant::now();
    let (check, reason) =
        check_box_state(Program::Codex, &menu_snap, &LastKeys::default(), now, now);
    assert_eq!(check, BoxCheck::HasDraft);
    let reason = reason.expect("menu reason");
    assert_eq!(reason, "a menu is open at the input box");
    assert!(!reason.contains("stashed"), "{reason}");

    // 2. Empty Codex box with recent `0` key: queued reason must not ask to send again.
    let empty = FakeCodex::default();
    let empty_snap = snapshot_from_vt(100, 40, empty.screen().as_bytes());
    let mut keys = LastKeys::default();
    keys.note(b"0", now);
    let (check, reason) = check_box_state(Program::Codex, &empty_snap, &keys, now, now);
    assert_eq!(check, BoxCheck::HasDraft);
    let reason = reason.expect("not drawn reason");
    assert_eq!(
        reason,
        "what the user typed last is not to be seen in the input box yet"
    );
    assert!(!reason.contains("send it again"), "{reason}");
    assert!(!reason.contains("wait 10 s"), "{reason}");

    // 3. Real queued delivery path (`spawn_queued_delivery`) replies and records
    // the obstacle-only sentence for `NotDrawn`, while `Answer::reason()` for
    // non-queued callers (`tab send`) keeps the original sentence.
    let tab_send_not_drawn = deliver::Answer::Not {
        stage: deliver::Stage::Untouched,
        why: deliver::Why::NotDrawn,
        stashed: false,
    }
    .reason()
    .expect("tab send reason");
    assert!(
        tab_send_not_drawn.contains("wait 10 s and send it again"),
        "{tab_send_not_drawn}"
    );
    let tab_send_menu = deliver::Answer::Not {
        stage: deliver::Stage::Untouched,
        why: deliver::Why::Menu,
        stashed: false,
    }
    .reason()
    .expect("tab send menu reason");
    assert!(tab_send_menu.contains("stashed"), "{tab_send_menu}");

    // Every retryable `Why` variant's queued reason names only the obstacle.
    // (`QuestionFirst` and `OtherFirst` occur in `Prepared { clean: false }`
    // and therefore hold instead of retrying.)
    for why in [
        deliver::Why::Question,
        deliver::Why::TwoDrafts,
        deliver::Why::ShellMode,
        deliver::Why::NoBox,
        deliver::Why::HalfWritten,
        deliver::Why::Menu,
        deliver::Why::Typing,
        deliver::Why::NotDrawn,
        deliver::Why::Full,
        deliver::Why::HasDraft,
        deliver::Why::DraftThere,
        deliver::Why::Slow,
    ] {
        let answer = deliver::Answer::Not {
            stage: deliver::Stage::Untouched,
            why,
            stashed: false,
        };
        assert!(is_retryable_delivery(answer), "{why:?}");
        let text = answer.queued_reason().expect("queued reason");
        assert!(!text.contains("send it again"), "{why:?}: {text}");
        assert!(!text.contains("send again"), "{why:?}: {text}");
        assert!(!text.contains("wait 10 s"), "{why:?}: {text}");
        assert!(!text.contains("Ctrl+S"), "{why:?}: {text}");
        if why != deliver::Why::TwoDrafts {
            assert!(!text.contains("stashed"), "{why:?}: {text}");
        }
    }

    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-r564-1".to_owned();
    session.live = Some(10);
    session.program = Program::Codex;
    session.reported = true;
    session.status = Status::Idle;
    let rusterm = crate::resume_guard::tests::rusterm(vec![session]);
    let woke = Arc::new(AtomicUsize::new(0));
    let woke_tx = Arc::clone(&woke);
    let (mut harness, state, sessions) =
        crate::resume_guard::tests::open_with(rusterm, None, move |cx, state| {
            let (tx, rx) = cx.channel();
            cx.receive(rx, move |told| {
                if matches!(told, Told::TextsAreLate) {
                    woke_tx.fetch_add(1, Ordering::AcqRel);
                }
            });
            state.1.update(|r| r.starts.tx = Some(tx));
        });
    let transport = Arc::new(FakeTransport {
        calls: AtomicUsize::new(0),
        working: AtomicBool::new(false),
        flip_working_after_first: false,
        answer: deliver::Answer::Not {
            stage: deliver::Stage::Untouched,
            why: deliver::Why::NotDrawn,
            stashed: false,
        },
    });
    sessions.insert_test_transport(
        10,
        "tab-r564-1",
        Arc::clone(&transport) as Arc<dyn SessionTransport>,
    );
    let msg_id = crate::keep_message(crate::MsgRecord {
        profile_id: "default".to_owned(),
        id: 0,
        from_session_id: Some(1),
        from_tab_id: None,
        from_label: "sender".to_owned(),
        tab_id: "tab-r564-1".to_owned(),
        to_session_id: Some(10),
        to_name: None,
        workspace: "ws".to_owned(),
        message: "hi".to_owned(),
        status: "queued".to_owned(),
        reason: None,
        outcome_unknown: false,
        sent_at_ms: 0,
    });
    let (reply_tx, reply_rx) = DirectReplyHandle::channel();
    let mut msg = sample(msg_id, "tab-r564-1", Some(1), "hi");
    msg.expected_program = ProgramKind::Codex;
    msg.direct_reply = Some(reply_tx);
    let idle_codex = TabState {
        exists: true,
        program: Program::Codex,
        reported: true,
        status: Status::Idle,
        exited: false,
        live: Some(10),
        turn_over: false,
    };
    state.1.update(|r| {
        r.msg_queue.enqueue(msg.clone()).unwrap();
        let effs = r
            .msg_queue
            .apply_event("tab-r564-1", StepEvent::Tick, idle_codex, now);
        assert!(effs
            .iter()
            .any(|e| matches!(e, StepEffect::SaveForHandover(_))));
        let effs = r.msg_queue.apply_event(
            "tab-r564-1",
            StepEvent::Saved {
                msg_id,
                result: Ok(()),
            },
            idle_codex,
            now,
        );
        r.execute_queue_effects("tab-r564-1", effs, idle_codex, &sessions, now);
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while woke.load(Ordering::Acquire) < 1 && Instant::now() < deadline {
        harness.take_wake(Duration::from_millis(20));
    }
    state.1.update(|r| r.move_queued_messages(&sessions));
    let reply = reply_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    let reply_reason = reply["reason"].as_str().expect("reply reason");
    assert_eq!(reply["status"], "queued");
    assert_eq!(
        reply_reason,
        "what the user typed last is not to be seen in the input box yet"
    );
    let hist = crate::msg_hub()
        .lock()
        .unwrap()
        .history
        .iter()
        .find(|r| r.id == msg_id)
        .map(|r| (r.status.clone(), r.reason.clone()))
        .unwrap();
    assert_eq!(
        hist,
        (
            "queued".to_owned(),
            Some("what the user typed last is not to be seen in the input box yet".to_owned())
        )
    );
}

#[test]
fn review_564_2_busy_during_save_replies_busy_but_clears_history_reason() {
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-r564-2".to_owned();
    session.live = Some(10);
    session.program = Program::Agy;
    session.reported = true;
    session.status = Status::Idle;
    let rusterm = crate::resume_guard::tests::rusterm(vec![session]);
    let (_harness, state, sessions) = crate::resume_guard::tests::open(rusterm, None);

    let msg_id = crate::keep_message(crate::MsgRecord {
        profile_id: "default".to_owned(),
        id: 0,
        from_session_id: Some(1),
        from_tab_id: None,
        from_label: "sender".to_owned(),
        tab_id: "tab-r564-2".to_owned(),
        to_session_id: Some(10),
        to_name: None,
        workspace: "ws".to_owned(),
        message: "hello".to_owned(),
        status: "queued".to_owned(),
        reason: Some("the input box cannot be read".to_owned()),
        outcome_unknown: false,
        sent_at_ms: 0,
    });
    let (reply_tx, reply_rx) = DirectReplyHandle::channel();
    let mut msg = sample(msg_id, "tab-r564-2", Some(1), "hello");
    msg.expected_program = ProgramKind::Agy;
    msg.direct_reply = Some(reply_tx);
    let now = Instant::now();
    let idle_agy = TabState {
        exists: true,
        program: Program::Agy,
        reported: true,
        status: Status::Idle,
        exited: false,
        live: Some(10),
        turn_over: false,
    };
    let busy_agy = TabState {
        status: Status::Running,
        ..idle_agy
    };
    state.1.update(|r| {
        r.msg_queue.enqueue(msg).unwrap();
        let _ = r
            .msg_queue
            .apply_event("tab-r564-2", StepEvent::Tick, idle_agy, now);
        // Agent starts working before Save completes.
        let effs = r.msg_queue.apply_event(
            "tab-r564-2",
            StepEvent::Saved {
                msg_id,
                result: Ok(()),
            },
            busy_agy,
            now,
        );
        r.execute_queue_effects("tab-r564-2", effs, busy_agy, &sessions, now);
        assert_eq!(r.msg_queue.phase_of("tab-r564-2"), Phase::Ready);
    });
    let reply = reply_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(reply["status"], "queued");
    assert_eq!(reply["reason"], "the agent is working");
    let hist = crate::msg_hub()
        .lock()
        .unwrap()
        .history
        .iter()
        .find(|r| r.id == msg_id)
        .map(|r| (r.status.clone(), r.reason.clone()))
        .unwrap();
    assert_eq!(hist, ("queued".to_owned(), None));
}

#[test]
fn review_564_3_retry_switching_between_draft_and_scrolled_up_does_not_write_disk() {
    let dir = temp_dir("rusterm-mq-r564-3");
    let writes = Arc::new(AtomicUsize::new(0));
    let writes_cb = Arc::clone(&writes);
    let writer = QueueWriter::with_hooks(
        Arc::new(move |_, _, _| {
            writes_cb.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }),
        Arc::new(|job| {
            std::thread::Builder::new()
                .name("mq-test-r564-3".into())
                .spawn(job)
                .map(|_| ())
        }),
    );

    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-r564-3".to_owned();
    session.live = Some(10);
    session.program = Program::Agy;
    session.reported = true;
    session.status = Status::Idle;
    let rusterm = crate::resume_guard::tests::rusterm(vec![session]);
    let (_harness, state, sessions) = crate::resume_guard::tests::open(rusterm, None);

    state.1.update(|r| {
        r.msg_queue.set_writer(writer);
        r.msg_queue.store = StoreOwner {
            candidate_dir: Some(dir.clone()),
            dir: Some(dir.clone()),
            _lock: None,
        };
        let mut msg = sample(1, "tab-r564-3", Some(1), "wait");
        msg.expected_program = ProgramKind::Agy;
        r.msg_queue.enqueue(msg).unwrap();
        r.msg_queue.tabs.get_mut("tab-r564-3").unwrap().phase = Phase::Retry {
            at: Instant::now() + Duration::from_secs(30),
            reason: RetryReason::Blocked,
            delay: RETRY_DELAY,
        };
        for (result, reason) in [
            (BoxCheck::ScrolledUp, "the tab is scrolled up"),
            (BoxCheck::HasDraft, "the input box has a draft"),
            (BoxCheck::ScrolledUp, "the tab is scrolled up"),
        ] {
            r.msg_queue
                .pending_events
                .lock()
                .unwrap()
                .push(PendingEvent {
                    tab_id: "tab-r564-3".to_owned(),
                    event: StepEvent::BoxChecked { result },
                    reason: Some(reason.to_owned()),
                });
            r.move_queued_messages(&sessions);
        }
        let _ = r.msg_queue.flush_persist();
    });
    assert_eq!(
        writes.load(Ordering::Acquire),
        0,
        "switching retry reason between draft and scrolled up must not write disk"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn turn_over_allows_claude_and_agy_handover_while_running() {
    let now = Instant::now();
    for (program, kind) in [
        (Program::Claude, ProgramKind::Claude),
        (Program::Agy, ProgramKind::Agy),
    ] {
        let state = TabState {
            exists: true,
            program,
            reported: true,
            status: Status::Running,
            exited: false,
            live: Some(10),
            turn_over: true,
        };
        let mut msg = sample(1, "tab-to", Some(1), "hi");
        msg.expected_program = kind;
        assert!(phase_is_due(&Phase::Ready, Some(&msg), state, now));
        let (next, effs) = step(Phase::Ready, StepEvent::Tick, Some(&msg), state, now);
        assert!(
            matches!(next, Phase::Saving(_)),
            "{program:?} with turn_over must transition Ready -> Saving, got {next:?}"
        );
        assert!(effs
            .iter()
            .any(|e| matches!(e, StepEffect::SaveForHandover(_))));

        // Without turn_over, Running waits as today.
        let busy = TabState {
            turn_over: false,
            ..state
        };
        assert!(!phase_is_due(&Phase::Ready, Some(&msg), busy, now));
        let (still_ready, effs) = step(Phase::Ready, StepEvent::Tick, Some(&msg), busy, now);
        assert_eq!(still_ready, Phase::Ready);
        assert!(effs.is_empty());
    }
}

#[test]
fn turn_over_saving_proceeds_when_still_turn_over_and_waits_when_lost() {
    let now = Instant::now();
    let msg = sample(1, "tab-to-save", Some(1), "hi");
    let over = TabState {
        exists: true,
        program: Program::Claude,
        reported: true,
        status: Status::Running,
        exited: false,
        live: Some(10),
        turn_over: true,
    };
    let (next, effs) = step(
        Phase::Saving(msg.clone()),
        StepEvent::Saved {
            msg_id: 1,
            result: Ok(()),
        },
        None,
        over,
        now,
    );
    assert!(
        matches!(next, Phase::HandingOver(_)),
        "Saving with turn_over=true must proceed to HandingOver, got {next:?}"
    );
    assert!(effs
        .iter()
        .any(|e| matches!(e, StepEffect::StartDelivery(_))));

    let lost = TabState {
        turn_over: false,
        ..over
    };
    let (back, effs) = step(
        Phase::Saving(msg),
        StepEvent::Saved {
            msg_id: 1,
            result: Ok(()),
        },
        None,
        lost,
        now,
    );
    assert_eq!(back, Phase::Ready);
    assert!(effs
        .iter()
        .any(|e| matches!(e, StepEffect::ReplyQueued { .. })));
}

#[test]
fn turn_over_delivers_two_messages_in_order_waiting_for_new_over() {
    let now = Instant::now();
    let m1 = sample(1, "tab-to-2", Some(1), "first");
    let mut m2 = sample(2, "tab-to-2", Some(1), "second");
    m2.expected_program = ProgramKind::Agy;
    let running_busy = TabState {
        exists: true,
        program: Program::Agy,
        reported: true,
        status: Status::Running,
        exited: false,
        live: Some(10),
        turn_over: false,
    };
    let running_over = TabState {
        turn_over: true,
        ..running_busy
    };

    // After first message is delivered, Enter cleared turn_over; AwaitStart -> Working.
    let (phase, _) = step(
        Phase::AwaitStart {
            deadline: now + START_GAP_LIMIT,
        },
        StepEvent::Tick,
        Some(&m2),
        running_busy,
        now,
    );
    assert_eq!(phase, Phase::Working);

    // While still in m1's turn (Running, turn_over=false), m2 stays waiting.
    assert!(!phase_is_due(&phase, Some(&m2), running_busy, now));
    let (phase, _) = step(phase, StepEvent::Tick, Some(&m2), running_busy, now);
    assert_eq!(phase, Phase::Working);

    // When a NEW `over` arrives (still Running!), Working -> Ready -> Saving m2.
    assert!(phase_is_due(&phase, Some(&m2), running_over, now));
    let (phase, _) = step(phase, StepEvent::Tick, Some(&m2), running_over, now);
    assert_eq!(phase, Phase::Ready);
    let (phase, effs) = step(phase, StepEvent::Tick, Some(&m2), running_over, now);
    assert!(matches!(phase, Phase::Saving(ref m) if m.id == m2.id));
    assert!(effs
        .iter()
        .any(|e| matches!(e, StepEffect::SaveForHandover(m) if m.id == m2.id)));
    let _ = m1;
}

#[test]
fn turn_over_retry_and_hold_back_off_to_30s_without_resetting_to_ready() {
    let now = Instant::now();
    let msg = sample(1, "tab-to-retry", Some(1), "hi");
    let over = TabState {
        exists: true,
        program: Program::Claude,
        reported: true,
        status: Status::Running,
        exited: false,
        live: Some(10),
        turn_over: true,
    };

    // Retry with turn_over=true must NOT reset to Ready; delay grows to 30s.
    let mut phase = Phase::Retry {
        at: now,
        reason: RetryReason::Blocked,
        delay: RETRY_DELAY,
    };
    let mut seen_delays = Vec::new();
    for step_idx in 0..5 {
        let t = now + Duration::from_secs(step_idx * 40);
        let (next, effs) = step(phase, StepEvent::Tick, Some(&msg), over, t);
        assert!(
            effs.contains(&StepEffect::CheckBox),
            "step {step_idx}: must check box, not reset to Ready; got {next:?} {effs:?}"
        );
        if let Phase::Retry { delay, .. } = next {
            seen_delays.push(delay);
        } else {
            panic!("expected Phase::Retry, got {next:?}");
        }
        let (after_box, _) = step(
            next,
            StepEvent::BoxChecked {
                result: BoxCheck::HasDraft,
            },
            Some(&msg),
            over,
            t,
        );
        phase = after_box;
    }
    assert_eq!(
        seen_delays,
        vec![
            Duration::from_secs(4),
            Duration::from_secs(8),
            Duration::from_secs(16),
            Duration::from_secs(30),
            Duration::from_secs(30),
        ]
    );

    // Hold with turn_over=true stays in Hold (checks box) instead of jumping to Working.
    let (hold_next, effs) = step(
        Phase::Hold {
            deadline: Some(now),
            reason: HoldReason::HasDraft,
        },
        StepEvent::Tick,
        Some(&msg),
        over,
        now,
    );
    assert!(
        matches!(hold_next, Phase::Hold { .. }),
        "Hold with turn_over=true must not jump to Working, got {hold_next:?}"
    );
    assert!(effs.contains(&StepEffect::CheckBox));
}

#[test]
fn codex_with_background_terminal_reports_done_and_delivers_immediately() {
    let now = Instant::now();
    let mut msg = sample(1, "tab-codex-bg", Some(1), "ping");
    msg.expected_program = ProgramKind::Codex;
    let codex_done = TabState {
        exists: true,
        program: Program::Codex,
        reported: true,
        status: Status::Done,
        exited: false,
        live: Some(10),
        turn_over: false,
    };
    assert!(phase_is_due(&Phase::Ready, Some(&msg), codex_done, now));
    let (next, effs) = step(Phase::Ready, StepEvent::Tick, Some(&msg), codex_done, now);
    assert!(matches!(next, Phase::Saving(_)));
    assert!(effs
        .iter()
        .any(|e| matches!(e, StepEffect::SaveForHandover(_))));
}

#[test]
fn single_saved_message_keeps_turn_over_through_saving() {
    let mut tab = crate::Session::new("/tmp", None, Program::Claude, Status::Running);
    tab.tab_id = "tab-single-bg".to_owned();
    tab.reported = true;
    tab.live = Some(10);
    let rusterm = Rusterm {
        profiles: vec![crate::profiles::ProfileState {
            workspaces: vec![crate::Workspace::new("demo", vec![tab])],
            ..crate::profiles::ProfileState::default()
        }],
        ..Rusterm::default()
    };
    let transport = Arc::new(FakeTransport {
        calls: AtomicUsize::new(0),
        working: AtomicBool::new(true),
        flip_working_after_first: false,
        answer: deliver::Answer::Not {
            stage: deliver::Stage::Untouched,
            why: deliver::Why::NoBox,
            stashed: false,
        },
    });
    let (_harness, state, sessions) =
        crate::resume_guard::tests::open_with(rusterm, None, move |_, _| {});
    sessions.insert_test_transport(
        10,
        "tab-single-bg",
        Arc::clone(&transport) as Arc<dyn SessionTransport>,
    );

    let msg = sample(1, "tab-single-bg", Some(1), "hello bg");
    let confirmed = crate::turn_over::Confirmed {
        over: crate::turn_over::OverSign {
            t: crate::turn_over::now_ns() + 1_000_000_000,
            pid: 999,
            agent: "claude".to_owned(),
            kinds: vec!["shell".to_owned()],
        },
        start_ns: 1,
        second: crate::turn_over::SecondSign::ClaudeShell,
    };
    state.1.update(|r| {
        r.msg_queue.enqueue(msg).unwrap();
        r.msg_queue
            .turn_over_cache
            .insert("tab-single-bg".to_owned(), confirmed);
        // Move Ready -> Saving (pops the single message out of q.messages).
        let tab_state = r.queue_tab_state("tab-single-bg", &sessions);
        let effs =
            r.msg_queue
                .apply_event("tab-single-bg", StepEvent::Tick, tab_state, Instant::now());
        assert!(effs
            .iter()
            .any(|e| matches!(e, StepEffect::SaveForHandover(_))));
        assert!(r
            .msg_queue
            .tabs
            .get("tab-single-bg")
            .unwrap()
            .messages
            .is_empty());
        assert!(matches!(
            r.msg_queue.tabs.get("tab-single-bg").unwrap().phase,
            Phase::Saving(_)
        ));
        r.sync_turn_over_watcher(&sessions);
    });

    assert!(
        state
            .0
            .with(|r| r.msg_queue.turn_over_cache.contains_key("tab-single-bg")),
        "turn_over_cache must stay while the single message is in Phase::Saving"
    );
    // Clean up watcher thread.
    state.1.update(|r| {
        r.msg_queue.tabs.clear();
        r.sync_turn_over_watcher(&sessions);
    });
}

#[test]
fn withdrawing_last_message_marks_watcher_out_of_sync_and_stops_it() {
    let mut tab = crate::Session::new("/tmp", None, Program::Claude, Status::Running);
    tab.tab_id = "tab-wd-watch".to_owned();
    tab.reported = true;
    tab.live = Some(10);
    let rusterm = Rusterm {
        profiles: vec![crate::profiles::ProfileState {
            workspaces: vec![crate::Workspace::new("demo", vec![tab])],
            ..crate::profiles::ProfileState::default()
        }],
        ..Rusterm::default()
    };
    let transport = Arc::new(FakeTransport {
        calls: AtomicUsize::new(0),
        working: AtomicBool::new(true),
        flip_working_after_first: false,
        answer: deliver::Answer::Not {
            stage: deliver::Stage::Untouched,
            why: deliver::Why::NoBox,
            stashed: false,
        },
    });
    let (_harness, state, sessions) =
        crate::resume_guard::tests::open_with(rusterm, None, move |_, _| {});
    sessions.insert_test_transport(
        10,
        "tab-wd-watch",
        Arc::clone(&transport) as Arc<dyn SessionTransport>,
    );

    let msg = sample(1, "tab-wd-watch", Some(1), "cancel me");
    state.1.update(|r| {
        r.msg_queue.enqueue(msg).unwrap();
        r.sync_turn_over_watcher(&sessions);
    });
    assert!(
        !state
            .0
            .with(|r| r.msg_queue.watch_state.lock().unwrap().targets.is_empty()),
        "watcher must be tracking tab-wd-watch"
    );
    state.1.update(|r| {
        r.msg_queue.withdraw(1, Some(1)).unwrap();
        // Clear any coincidental watcher result so we test withdrawal itself.
        r.msg_queue.watch_results.lock().unwrap().clear();
    });
    assert!(
        state.0.with(|r| r.msg_queue_is_due(&sessions)),
        "after withdrawing the last message, msg_queue_is_due must trigger watcher sync"
    );
    state.1.update(|r| r.move_queued_messages(&sessions));
    assert!(
        state
            .0
            .with(|r| r.msg_queue.watch_state.lock().unwrap().targets.is_empty()),
        "watcher targets must be cleared after withdraw"
    );
}

#[test]
fn restored_ready_queue_on_running_tab_starts_watcher() {
    let dir = std::env::temp_dir().join(format!("rt-mq-restore-watch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let msg = sample(1, "tab-restored-bg", Some(1), "after restart");
    let snap = PersistedSnapshot {
        queued: vec![msg],
        in_flight: Vec::new(),
        gaps: Vec::new(),
        holds: Vec::new(),
    };
    write_snapshot_atomic(&dir, &snap, 1).unwrap();

    let mut tab = crate::Session::new("/tmp", None, Program::Claude, Status::Running);
    tab.tab_id = "tab-restored-bg".to_owned();
    tab.reported = true;
    tab.live = Some(10);
    let rusterm = Rusterm {
        profiles: vec![crate::profiles::ProfileState {
            workspaces: vec![crate::Workspace::new("demo", vec![tab])],
            ..crate::profiles::ProfileState::default()
        }],
        ..Rusterm::default()
    };
    let transport = Arc::new(FakeTransport {
        calls: AtomicUsize::new(0),
        working: AtomicBool::new(true),
        flip_working_after_first: false,
        answer: deliver::Answer::Not {
            stage: deliver::Stage::Untouched,
            why: deliver::Why::NoBox,
            stashed: false,
        },
    });
    let (_harness, state, sessions) =
        crate::resume_guard::tests::open_with(rusterm, None, move |_, _| {});
    sessions.insert_test_transport(
        10,
        "tab-restored-bg",
        Arc::clone(&transport) as Arc<dyn SessionTransport>,
    );

    state.1.update(|r| {
        let loaded = r.start_msg_queue_from_disk(&dir, Instant::now());
        assert_eq!(loaded.queued.len(), 1);
    });
    assert!(
        state.0.with(|r| r.msg_queue_is_due(&sessions)),
        "restored Ready queue on a Running tab must trigger watcher start"
    );
    state.1.update(|r| r.move_queued_messages(&sessions));
    assert!(
        !state
            .0
            .with(|r| r.msg_queue.watch_state.lock().unwrap().targets.is_empty()),
        "watcher must be tracking restored Ready tab"
    );
    // Clean up watcher thread and temp dir.
    state.1.update(|r| {
        r.msg_queue.tabs.clear();
        r.sync_turn_over_watcher(&sessions);
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tab_claude_sessions_dir_uses_profile_config_dir() {
    let profile_id = "0123456789abcdef0123456789abcdef";
    let mut tab = crate::Session::new("/tmp", None, Program::Claude, Status::Running);
    tab.tab_id = "tab-other-profile".to_owned();
    let rusterm = Rusterm {
        profiles: vec![crate::profiles::ProfileState {
            profile: crate::profiles::Profile {
                id: profile_id.to_owned(),
                name: "Work".to_owned(),
                source: crate::profiles::AuthSource::OAuth,
                ..crate::profiles::Profile::default()
            },
            workspaces: vec![crate::Workspace::new("demo", vec![tab])],
            ..crate::profiles::ProfileState::default()
        }],
        ..Rusterm::default()
    };
    let expected = crate::profiles::Binding {
        profile_id: profile_id.to_owned(),
        auth_source: crate::profiles::AuthSource::OAuth,
    }
    .directory()
    .map(|d| d.join("sessions"));
    assert_eq!(
        rusterm.tab_claude_sessions_dir("tab-other-profile"),
        expected
    );
    if let Some(dir) = expected {
        assert!(
            dir.to_string_lossy().contains(profile_id),
            "expected profile-specific sessions dir, got {dir:?}"
        );
    }
}

/// Re-executed by the shell wrapper passed as `RUSTERM_ASK_HOOK` in
/// `background_handover_end_to_end_single_saved_msg_for_claude_and_agy` so the
/// real `plugin/hooks/turn` script calls the real `crate::turn_over::run_cli`.
#[test]
#[ignore = "helper process invoked by background_handover_end_to_end tests"]
fn turn_hook_cli_helper() {
    let raw = std::env::var("RT_HOOK_ARGS").unwrap_or_default();
    let args: Vec<String> = raw.split('\n').map(str::to_owned).collect();
    if args.first().map(String::as_str) != Some("turn-hook") {
        std::process::exit(1);
    }
    let code = crate::turn_over::run_cli(&args[1..], &mut std::io::stdin().lock());
    std::process::exit(code);
}

fn run_end_to_end_single_saved_msg(agent: Program) {
    use crate::home::Alone;
    use std::os::unix::fs::PermissionsExt;

    let label = match agent {
        Program::Claude => "claude",
        Program::Agy => "agy",
        _ => unreachable!(),
    };
    let root = std::env::temp_dir().join(format!("rt-bg-e2e-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store_dir = root.join("store");
    let turn_dir = root.join("turn-over");
    let sessions_dir = root.join("sessions");
    let hook_dir = match agent {
        Program::Claude => root.join("claude-plugin/hooks"),
        Program::Agy => root.join("agent-start"),
        _ => unreachable!(),
    };
    std::fs::create_dir_all(&store_dir).unwrap();
    std::fs::create_dir_all(&turn_dir).unwrap();
    std::fs::set_permissions(&turn_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir_all(&sessions_dir).unwrap();
    std::fs::create_dir_all(&hook_dir).unwrap();

    // Install the real plugin/hooks/turn script and a wrapper invoking the real run_cli.
    let turn_script = hook_dir.join("turn");
    std::fs::write(&turn_script, crate::start_hook::TURN_SCRIPT).unwrap();
    std::fs::set_permissions(&turn_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let exe = std::env::current_exe().unwrap();
    let wrapper = root.join("ask-hook-wrapper");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nRT_HOOK_ARGS=\"$(printf '%s\\n' \"$@\")\" exec \"{}\" --exact msg_queue::tests::turn_hook_cli_helper --ignored --nocapture\n",
            exe.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Spawn a real PTY running a stand-in agent that stays in Working with a
    // background program (never emits done/idle) and invokes the real turn script.
    let edge = "─".repeat(80);
    let session_id: u64 = 10;
    let received_path = root.join("received.txt");
    let script = match agent {
        Program::Claude => format!(
            "stty raw -echo; \
             printf '\\033[?2004h\\033[2J\\033[H  effort\\r\\n{edge}\\r\\n❯ \\0337\\r\\n{edge}\\r\\n  status\\0338'; \
             printf '\\033]7501;state=working:app=claude-code\\007'; \
             printf '{{\"pid\":%s,\"status\":\"shell\",\"startedAt\":%s}}' \"$$\" \"$(date +%s)000\" > \"$SESSIONS_DIR/$$.json\"; \
             /bin/sh \"$TURN_SCRIPT\" start claude </dev/null >/dev/null 2>&1; \
             sleep 0.05; \
             printf '{{\"background_tasks\":[{{\"type\":\"shell\"}}]}}' | /bin/sh \"$TURN_SCRIPT\" stop claude >/dev/null 2>&1; \
             exec /usr/bin/tee \"$RECEIVED\""
        ),
        Program::Agy => format!(
            "stty raw -echo; \
             printf '\\033[?2004h\\033[2J\\033[Hhint\\r\\n{edge}\\r\\n>\\r\\n{edge}\\r\\n● [00:00:01] sleep running\\r\\n{edge}\\r\\n? for shortcuts  auto · 1 task(s) · /tasks\\033[3;3H'; \
             printf '\\033]7501;state=working:app=antigravity\\007'; \
             /bin/sh \"$TURN_SCRIPT\" start agy </dev/null >/dev/null 2>&1; \
             sleep 0.05; \
             printf '{{\"conversationId\":\"c1\",\"rootConversationId\":\"c1\",\"fullyIdle\":false}}' | /bin/sh \"$TURN_SCRIPT\" stop agy >/dev/null 2>&1; \
             exec /usr/bin/tee \"$RECEIVED\""
        ),
        _ => unreachable!(),
    };
    let mut opts = crate::terminal::SpawnOptions::new("/bin/sh", &root)
        .args(["-c", &script])
        .env("PATH", "/usr/bin:/bin")
        .env("RUSTERM_SESSION_ID", session_id.to_string())
        .env("RUSTERM_SOCKET", "/tmp/fake-e2e.sock")
        .env("RUSTERM_ASK_HOOK", &wrapper)
        .env("TURN_SCRIPT", &turn_script)
        .env("SESSIONS_DIR", &sessions_dir)
        .env("RECEIVED", &received_path);
    opts.alone();
    let term = crate::terminal::Terminal::spawn(opts, || {}).unwrap();
    let transport = Arc::new(crate::transport::InProcessTransport::new(term));

    // Wait for OSC 7501 Working + .over file written by the real turn script.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (_, status) = transport.program_status();
        let has_over = std::fs::read_dir(&turn_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".over"));
        if status.as_ref().is_some_and(|s| s.state == State::Working) && has_over {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{label}: timed out waiting for Working + .over; status={status:?}, has_over={has_over}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let mut tab = crate::Session::new(root.to_str().unwrap(), None, agent, Status::Running);
    tab.tab_id = format!("tab-e2e-{label}");
    tab.reported = true;
    tab.live = Some(session_id);
    let mut rusterm = Rusterm {
        profiles: vec![crate::profiles::ProfileState {
            workspaces: vec![crate::Workspace::new("demo", vec![tab])],
            ..crate::profiles::ProfileState::default()
        }],
        ..Rusterm::default()
    };
    rusterm.msg_queue.turn_over_dir_override = Some(turn_dir.clone());
    rusterm.msg_queue.sessions_dir_override = Some(sessions_dir.clone());
    // Enable REAL asynchronous save to disk by giving store_dir a valid owner.
    let _ = rusterm.start_msg_queue_from_disk(&store_dir, Instant::now());
    rusterm.msg_queue.store.candidate_dir = Some(store_dir.clone());

    let woke = Arc::new(AtomicUsize::new(0));
    let woke_tx = Arc::clone(&woke);
    let (mut harness, state, sessions) =
        crate::resume_guard::tests::open_with(rusterm, None, move |cx, state| {
            let (tx, rx) = cx.channel();
            cx.receive(rx, move |told| {
                if matches!(told, Told::TextsAreLate) {
                    woke_tx.fetch_add(1, Ordering::AcqRel);
                }
            });
            state.1.update(|r| r.starts.tx = Some(tx));
        });
    sessions.insert_test_transport(
        session_id,
        &format!("tab-e2e-{label}"),
        Arc::clone(&transport) as Arc<dyn SessionTransport>,
    );

    let mut msg = sample(1, &format!("tab-e2e-{label}"), Some(99), "BG_MSG_UNIQUE");
    msg.expected_program = match agent {
        Program::Claude => ProgramKind::Claude,
        Program::Agy => ProgramKind::Agy,
        _ => unreachable!(),
    };
    state.1.update(|r| {
        r.msg_queue.enqueue(msg).unwrap();
    });

    // Drive the real window loop: watcher wakes -> real async save -> delivery -> settle.
    let delivery_deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < delivery_deadline {
        let _ = harness.take_wake(Duration::from_millis(25));
        if state.0.with(|r| r.msg_queue_is_due(&sessions)) {
            state.1.update(|r| r.move_queued_messages(&sessions));
        }
        let received = std::fs::read_to_string(&received_path).unwrap_or_default();
        let count = received.matches("BG_MSG_UNIQUE").count();
        let settled = state.0.with(|r| {
            r.msg_queue
                .tabs
                .get(&format!("tab-e2e-{label}"))
                .is_some_and(|q| {
                    q.messages.is_empty()
                        && matches!(
                            q.phase,
                            Phase::AwaitStart { .. } | Phase::Working | Phase::Ready
                        )
                })
        });
        if count >= 1 && settled {
            assert_eq!(
                count, 1,
                "{label}: message must arrive exactly once: {received:?}"
            );
            // Agent never sent done/idle; it must still report Working.
            assert_eq!(
                transport.program_status().1.map(|s| s.state),
                Some(State::Working),
                "{label}: tab must remain Working"
            );
            // Verify real async save ran with a locked store dir.
            assert!(
                state.0.with(|r| r.msg_queue.store_dir().is_some()),
                "{label}: test must use real async save with store dir"
            );
            transport.terminate();
            transport.wait();
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
    }
    let received = std::fs::read_to_string(&received_path).unwrap_or_default();
    let text = transport.tail_lines(40).join("");
    let queue_dbg = state.0.with(|r| {
        r.msg_queue
            .tabs
            .get(&format!("tab-e2e-{label}"))
            .map(|q| format!("phase={:?} len={}", q.phase, q.messages.len()))
            .unwrap_or_else(|| "none".to_owned())
    });
    transport.terminate();
    transport.wait();
    let _ = std::fs::remove_dir_all(&root);
    panic!("{label}: single saved message never arrived while Running; received={received:?}; tail={text:?}; queue={queue_dbg}");
}

#[test]
fn background_handover_end_to_end_single_saved_msg_claude() {
    run_end_to_end_single_saved_msg(Program::Claude);
}

#[test]
fn background_handover_end_to_end_single_saved_msg_agy() {
    run_end_to_end_single_saved_msg(Program::Agy);
}

/// Point 2 (whole-way through `spawn_queued_delivery`): two messages queued
/// with real hook scripts; the first message's Enter reply is held at a named
/// point while the old `.over` is still on disk and then a new `start` + `stop`
/// runs before the reply returns. The second message must arrive exactly once
/// after the first, and the tab must never leave `Working`.
#[test]
#[ignore = "helper process invoked by background_handover_two_msgs_delayed_enter_reply tests"]
fn bg_stand_in_helper() {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};

    let agent = std::env::var("BG_AGENT").unwrap();
    let turn_script = std::env::var("TURN_SCRIPT").unwrap();
    let sessions_dir = std::env::var("SESSIONS_DIR").unwrap();
    let received_path = std::env::var("RECEIVED").unwrap();
    let next_turn_flag = std::env::var("NEXT_TURN").unwrap();
    let second_turn_done = std::env::var("SECOND_DONE").unwrap();

    // Put stdin in raw mode without echo.
    unsafe {
        let mut tty: libc::termios = std::mem::zeroed();
        libc::tcgetattr(0, &mut tty);
        libc::cfmakeraw(&mut tty);
        libc::tcsetattr(0, libc::TCSANOW, &tty);
    }

    let edge = "─".repeat(80);
    let redraw = |out: &mut std::io::Stdout| {
        if agent == "claude" {
            let _ = write!(
                out,
                "\x1b[?2004h\x1b[2J\x1b[H  effort\r\n{edge}\r\n❯ \x1b7\r\n{edge}\r\n  status\x1b8"
            );
        } else {
            let _ = write!(
                out,
                "\x1b[?2004h\x1b[2J\x1b[Hhint\r\n{edge}\r\n>\r\n{edge}\r\n● [00:00:01] sleep running\r\n{edge}\r\n? for shortcuts  auto · 1 task(s) · /tasks\x1b[3;3H"
            );
        }
        let _ = out.flush();
    };
    let run_turn = |phase: &str, body: &str| {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg(&turn_script)
            .arg(phase)
            .arg(&agent)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(mut child) = cmd.spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(body.as_bytes());
            }
            let _ = child.wait();
        }
    };
    let stop_body = if agent == "claude" {
        r#"{"background_tasks":[{"type":"shell"}]}"#
    } else {
        r#"{"conversationId":"c1","rootConversationId":"c1","fullyIdle":false}"#
    };

    let mut out = std::io::stdout();
    redraw(&mut out);
    if agent == "claude" {
        let _ = write!(out, "\x1b]7501;state=working:app=claude-code\x07");
        let pid = std::process::id();
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let json = format!(r#"{{"pid":{pid},"status":"shell","startedAt":{ms}}}"#);
        std::fs::write(format!("{sessions_dir}/{pid}.json"), json).unwrap();
    } else {
        let _ = write!(out, "\x1b]7501;state=working:app=antigravity\x07");
    }
    let _ = out.flush();

    // Initial turn start -> stop (leaves .over on disk).
    run_turn("start", "");
    std::thread::sleep(Duration::from_millis(50));
    run_turn("stop", stop_body);

    // Trigger thread: runs a second real start + stop from THIS same PID once
    // NEXT_TURN appears (while m1's Enter reply is held).
    let flag = std::path::PathBuf::from(next_turn_flag);
    let done = std::path::PathBuf::from(second_turn_done);
    let ts_clone = turn_script.clone();
    let agent_clone = agent.clone();
    let stop_body_owned = stop_body.to_owned();
    std::thread::spawn(move || {
        while !flag.exists() {
            std::thread::sleep(Duration::from_millis(15));
        }
        let run = |phase: &str, body: &str| {
            let mut cmd = Command::new("/bin/sh");
            cmd.arg(&ts_clone)
                .arg(phase)
                .arg(&agent_clone)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if let Ok(mut child) = cmd.spawn() {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(body.as_bytes());
                }
                let _ = child.wait();
            }
        };
        run("start", "");
        std::thread::sleep(Duration::from_millis(50));
        run("stop", &stop_body_owned);
        let _ = std::fs::write(done, b"1");
    });

    // Read stdin bytes, append to RECEIVED, echo text into the box, and clear
    // the box whenever '\r' arrives (just like real Claude Code / agy).
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&received_path)
        .unwrap();
    let mut stdin = std::io::stdin();
    let mut buf = [0u8; 4096];
    while let Ok(n) = stdin.read(&mut buf) {
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        let _ = file.write_all(chunk);
        let _ = file.flush();
        if chunk.contains(&b'\r') {
            redraw(&mut out);
        } else {
            let _ = out.write_all(chunk);
            let _ = out.flush();
        }
    }
}

fn run_end_to_end_two_msgs_delayed_enter_reply(agent: Program) {
    use crate::home::Alone;
    use std::os::unix::fs::PermissionsExt;

    struct EnterGateTab<'a> {
        inner: deliver::Direct<'a>,
        gate_text: String,
        entered_once: Arc<std::sync::atomic::AtomicBool>,
        enter_reached: mpsc::SyncSender<()>,
        enter_release: Arc<Mutex<Option<mpsc::Receiver<()>>>>,
    }
    impl deliver::Tab for EnterGateTab<'_> {
        fn look(&mut self) -> std::io::Result<crate::transport::Now> {
            self.inner.look()
        }
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
            let res = self.inner.write(bytes);
            if res.is_ok()
                && bytes == b"\r"
                && !self.entered_once.swap(true, Ordering::AcqRel)
                && !self.gate_text.is_empty()
            {
                let _ = self.enter_reached.send(());
                if let Some(rx) = self.enter_release.lock().unwrap().take() {
                    let _ = rx.recv();
                }
            }
            res
        }
        fn pause(&mut self, pause: Duration) -> std::io::Result<()> {
            self.inner.pause(pause)
        }
        fn now(&self) -> Instant {
            self.inner.now()
        }
        fn half_written(&self) -> bool {
            self.inner.half_written()
        }
        fn last_keys(&self) -> LastKeys {
            self.inner.last_keys()
        }
        fn keys_are_drawn(&mut self) {
            self.inner.keys_are_drawn();
        }
        fn at_prompt(&mut self) -> bool {
            self.inner.at_prompt()
        }
        fn to_bottom(&mut self) {
            self.inner.to_bottom();
        }
        fn in_front(&mut self) -> Option<&'static deliver::agent::Agent> {
            self.inner.in_front()
        }
        fn wrapped(&mut self) -> bool {
            self.inner.wrapped()
        }
        fn front_job(&mut self) -> Option<u32> {
            self.inner.front_job()
        }
        fn front(&mut self) -> deliver::agent::Front {
            self.inner.front()
        }
    }

    struct EnterGateTransport {
        inner: Arc<crate::transport::InProcessTransport>,
        entered_once: Arc<std::sync::atomic::AtomicBool>,
        enter_reached: mpsc::SyncSender<()>,
        enter_release: Arc<Mutex<Option<mpsc::Receiver<()>>>>,
    }
    impl SessionTransport for EnterGateTransport {
        fn write_user(&self, bytes: &[u8]) -> std::io::Result<()> {
            self.inner.write_user(bytes)
        }
        fn send_control_input(&self, text: &str, submit: bool) -> std::io::Result<()> {
            self.inner.send_control_input(text, submit)
        }
        fn resize(&self, c: u16, r: u16, cw: u16, ch: u16) -> std::io::Result<()> {
            self.inner.resize(c, r, cw, ch)
        }
        fn scroll(&self, d: i32) {
            self.inner.scroll(d);
        }
        fn scroll_to_bottom(&self) {
            self.inner.scroll_to_bottom();
        }
        fn snapshot(&self) -> Arc<crate::terminal::Snapshot> {
            self.inner.snapshot()
        }
        fn fresh_snapshot(&self) -> std::io::Result<Arc<crate::terminal::Snapshot>> {
            self.inner.fresh_snapshot()
        }
        fn tail_lines(&self, max_lines: usize) -> Vec<String> {
            self.inner.tail_lines(max_lines)
        }
        fn text_between(
            &self,
            start: crate::terminal::Position,
            end: crate::terminal::Position,
        ) -> String {
            self.inner.text_between(start, end)
        }
        fn copy_between(
            &self,
            start: crate::terminal::Position,
            end: crate::terminal::Position,
            done: crate::transport::CopyDone,
        ) {
            self.inner.copy_between(start, end, done);
        }
        fn program_status(&self) -> (Option<crate::terminal::ExitStatus>, Option<ProgramStatus>) {
            self.inner.program_status()
        }
        fn acknowledge_status(&self) {
            self.inner.acknowledge_status();
        }
        fn prompt(&self) -> crate::terminal::Prompt {
            self.inner.prompt()
        }
        fn type_at_prompt(&self, line: &str) -> std::io::Result<crate::terminal::Prompt> {
            self.inner.type_at_prompt(line)
        }
        fn pid(&self) -> Option<u32> {
            self.inner.pid()
        }
        fn terminate(&self) {
            self.inner.terminate();
        }
        fn wait(&self) {
            self.inner.wait();
        }
        fn user_input_seq(&self) -> u64 {
            self.inner.user_input_seq()
        }
        fn user_keys(&self) -> u64 {
            self.inner.user_keys()
        }
        fn turn_marks(&self) -> crate::turn_over::TurnMarks {
            self.inner.turn_marks()
        }
        fn note_user_key(&self) {
            self.inner.note_user_key();
        }
        fn search(&self, query: &str, done: crate::transport::SearchDone) {
            self.inner.search(query, done);
        }
        fn scroll_to_match(
            &self,
            query: &str,
            found: crate::terminal::SearchMatch,
        ) -> Option<crate::terminal::SearchMatch> {
            self.inner.scroll_to_match(query, found)
        }
        fn clear_scrollback(&self) -> bool {
            self.inner.clear_scrollback()
        }
        fn follow_match(
            &self,
            query: &str,
            found: crate::terminal::SearchMatch,
            done: crate::transport::FollowDone,
        ) {
            self.inner.follow_match(query, found, done);
        }
        fn clear_later(&self, done: crate::transport::ClearDone) {
            self.inner.clear_later(done);
        }
        fn write_checked(
            &self,
            s: usize,
            m: crate::transport::MakeSteps,
            d: crate::transport::SentDone,
        ) -> std::io::Result<()> {
            self.inner.write_checked(s, m, d)
        }
        fn deliver(&self, message: deliver::Message) -> deliver::Answer {
            if !message.text.contains("BG_TWO_FIRST") {
                return self.inner.deliver(message);
            }
            let inner = Arc::clone(&self.inner);
            let write = |bytes: &[u8]| inner.write_user(bytes);
            let mut tab = EnterGateTab {
                inner: deliver::Direct {
                    to: &*inner,
                    half_written: false,
                    last_keys: LastKeys::default(),
                    keys_are_drawn: None,
                    write: &write,
                },
                gate_text: message.text.clone(),
                entered_once: Arc::clone(&self.entered_once),
                enter_reached: self.enter_reached.clone(),
                enter_release: Arc::clone(&self.enter_release),
            };
            if message.guard.has_check() {
                let (exit, status) = inner.program_status();
                let now = crate::transport::Now {
                    screen: inner.snapshot(),
                    exit,
                    status,
                    typed: inner.user_input_seq(),
                };
                if let Some(why) = message.guard.may_write(&now) {
                    return deliver::Answer::Not {
                        stage: deliver::Stage::Untouched,
                        why,
                        stashed: false,
                    };
                }
            }
            deliver::try_now(&mut tab, &message)
        }
        fn hold_input(&self, u: crate::transport::Hold) {
            self.inner.hold_input(u);
        }
        fn drop_input(&self) {
            self.inner.drop_input();
        }
        fn flush(&self, end: Instant) -> bool {
            self.inner.flush(end)
        }
        fn logical_line(&self, line: usize) -> Option<crate::terminal::LogicalLine> {
            self.inner.logical_line(line)
        }
        fn set_shown(&self, shown: bool) {
            self.inner.set_shown(shown);
        }
        fn sync_state(&self) -> std::io::Result<()> {
            self.inner.sync_state()
        }
        fn is_current(&self) -> bool {
            self.inner.is_current()
        }
        fn last_keys(&self) -> LastKeys {
            self.inner.last_keys()
        }
    }

    let label = match agent {
        Program::Claude => "claude",
        Program::Agy => "agy",
        _ => unreachable!(),
    };
    let root = std::env::temp_dir().join(format!("rt-bg-two-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store_dir = root.join("store");
    let turn_dir = root.join("turn-over");
    let sessions_dir = root.join("sessions");
    let hook_dir = match agent {
        Program::Claude => root.join("claude-plugin/hooks"),
        Program::Agy => root.join("agent-start"),
        _ => unreachable!(),
    };
    std::fs::create_dir_all(&store_dir).unwrap();
    std::fs::create_dir_all(&turn_dir).unwrap();
    std::fs::set_permissions(&turn_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir_all(&sessions_dir).unwrap();
    std::fs::create_dir_all(&hook_dir).unwrap();

    let turn_script = hook_dir.join("turn");
    std::fs::write(&turn_script, crate::start_hook::TURN_SCRIPT).unwrap();
    std::fs::set_permissions(&turn_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let exe = std::env::current_exe().unwrap();
    let wrapper = root.join("ask-hook-wrapper");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nRT_HOOK_ARGS=\"$(printf '%s\\n' \"$@\")\" exec \"{}\" --exact msg_queue::tests::turn_hook_cli_helper --ignored --nocapture\n",
            exe.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let session_id: u64 = 10;
    let received_path = root.join("received.txt");
    let next_turn_flag = root.join("run-next-turn");
    let second_turn_done = root.join("second-turn-done");
    let mut opts = crate::terminal::SpawnOptions::new(exe.to_str().unwrap(), &root)
        .args([
            "--exact",
            "msg_queue::tests::bg_stand_in_helper",
            "--ignored",
            "--nocapture",
        ])
        .env("PATH", "/usr/bin:/bin")
        .env("BG_AGENT", label)
        .env("RUSTERM_SESSION_ID", session_id.to_string())
        .env("RUSTERM_SOCKET", "/tmp/fake-two.sock")
        .env("RUSTERM_ASK_HOOK", &wrapper)
        .env("TURN_SCRIPT", &turn_script)
        .env("SESSIONS_DIR", &sessions_dir)
        .env("RECEIVED", &received_path)
        .env("NEXT_TURN", &next_turn_flag)
        .env("SECOND_DONE", &second_turn_done);
    opts.alone();
    let term = crate::terminal::Terminal::spawn(opts, || {}).unwrap();
    let inner_transport = Arc::new(crate::transport::InProcessTransport::new(term));

    // Wait for OSC 7501 Working + initial .over written by the real turn script.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (_, status) = inner_transport.program_status();
        let has_over = std::fs::read_dir(&turn_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".over"));
        if status.as_ref().is_some_and(|s| s.state == State::Working) && has_over {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{label}: no initial Working+.over; status={status:?} has_over={has_over} tail={:?}",
            inner_transport.tail_lines(20)
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let (enter_reached_tx, enter_reached_rx) = mpsc::sync_channel(1);
    let (enter_release_tx, enter_release_rx) = mpsc::sync_channel(1);
    let transport = Arc::new(EnterGateTransport {
        inner: Arc::clone(&inner_transport),
        entered_once: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        enter_reached: enter_reached_tx,
        enter_release: Arc::new(Mutex::new(Some(enter_release_rx))),
    });

    let tab_id = format!("tab-two-{label}");
    let mut tab = crate::Session::new(root.to_str().unwrap(), None, agent, Status::Running);
    tab.tab_id = tab_id.clone();
    tab.reported = true;
    tab.live = Some(session_id);
    let mut rusterm = Rusterm {
        profiles: vec![crate::profiles::ProfileState {
            workspaces: vec![crate::Workspace::new("demo", vec![tab])],
            ..crate::profiles::ProfileState::default()
        }],
        ..Rusterm::default()
    };
    rusterm.msg_queue.turn_over_dir_override = Some(turn_dir.clone());
    rusterm.msg_queue.sessions_dir_override = Some(sessions_dir.clone());
    let _ = rusterm.start_msg_queue_from_disk(&store_dir, Instant::now());
    rusterm.msg_queue.store.candidate_dir = Some(store_dir.clone());

    let (mut harness, state, sessions) =
        crate::resume_guard::tests::open_with(rusterm, None, move |cx, state| {
            let (tx, rx) = cx.channel();
            cx.receive(rx, move |_| {});
            state.1.update(|r| r.starts.tx = Some(tx));
        });
    sessions.insert_test_transport(
        session_id,
        &tab_id,
        Arc::clone(&transport) as Arc<dyn SessionTransport>,
    );

    let kind = match agent {
        Program::Claude => ProgramKind::Claude,
        Program::Agy => ProgramKind::Agy,
        _ => unreachable!(),
    };
    let mut m1 = sample(1, &tab_id, Some(99), "BG_TWO_FIRST");
    m1.expected_program = kind;
    let mut m2 = sample(2, &tab_id, Some(99), "BG_TWO_SECOND");
    m2.expected_program = kind;
    state.1.update(|r| {
        r.msg_queue.enqueue(m1).unwrap();
        r.msg_queue.enqueue(m2).unwrap();
        assert!(
            r.msg_queue.tabs.contains_key(&tab_id),
            "{label}: tabs missing right after enqueue"
        );
    });

    // Step 1: wait until message 1's Enter is written and its reply is held.
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if enter_reached_rx.try_recv().is_ok() {
            break;
        }
        let _ = harness.take_wake(Duration::from_millis(20));
        if state.0.with(|r| r.msg_queue_is_due(&sessions)) {
            state.1.update(|r| r.move_queued_messages(&sessions));
        }
        assert!(
            Instant::now() < deadline,
            "{label}: m1 Enter never reached gate; received={:?} tail={:?} queue={:?} status={:?} tab_state={:?} over={:?}",
            std::fs::read_to_string(&received_path).unwrap_or_default(),
            inner_transport.tail_lines(20),
            state.0.with(|r| r
                .msg_queue
                .tabs
                .get(&tab_id)
                .map(|q| format!("phase={:?} len={}", q.phase, q.messages.len()))),
            inner_transport.program_status().1,
            state.0.with(|r| r.queue_tab_state(&tab_id, &sessions)),
            std::fs::read_dir(&turn_dir).ok().map(|d| d.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
        );
    }

    // Step 2: while Enter reply is held and only the OLD .over is on disk,
    // pump the queue and verify m2 has zero bytes typed and stays queued.
    state.1.update(|r| r.move_queued_messages(&sessions));
    let received_mid = std::fs::read_to_string(&received_path).unwrap_or_default();
    assert_eq!(
        received_mid.matches("BG_TWO_SECOND").count(),
        0,
        "{label}: old Stop must not send m2"
    );
    assert!(
        state.0.with(|r| r
            .msg_queue
            .tabs
            .get(&tab_id)
            .is_some_and(|q| q.messages.len() == 1)),
        "{label}: m2 must stay queued while m1 Enter reply is held"
    );
    // Step 2b: verify the OLD Stop still on disk does NOT satisfy turn_over::evaluate
    // once m1's Enter has been stamped.
    {
        let (_, status) = inner_transport.program_status();
        let status = status.expect("status");
        let screen = inner_transport.fresh_snapshot().unwrap();
        let env = crate::turn_over::LiveProcEnv::snapshot(
            inner_transport.pid(),
            Some(sessions_dir.clone()),
        );
        let marks = inner_transport.turn_marks();
        let old_eval = crate::turn_over::evaluate(
            &turn_dir,
            session_id,
            agent,
            &status,
            &marks,
            &screen,
            &env,
            crate::turn_over::now_ns() + 2_000_000_000,
        );
        assert!(
            old_eval.is_none(),
            "{label}: old Stop must not count after m1 Enter; got {old_eval:?}"
        );
    }

    // Step 3: trigger a REAL new start + stop while m1's Enter reply is still held.
    std::fs::write(&next_turn_flag, b"1").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !second_turn_done.exists() {
        assert!(
            Instant::now() < deadline,
            "{label}: second hook turn did not finish"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Step 4: now release m1's delayed Enter reply.
    drop(enter_release_tx);

    // Step 5: m2 must arrive exactly once, after m1, with the tab never leaving Working.
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let _ = harness.take_wake(Duration::from_millis(25));
        if state.0.with(|r| r.msg_queue_is_due(&sessions)) {
            state.1.update(|r| r.move_queued_messages(&sessions));
        }
        assert_eq!(
            inner_transport.program_status().1.map(|s| s.state),
            Some(State::Working),
            "{label}: tab must never leave Working"
        );
        let received = std::fs::read_to_string(&received_path).unwrap_or_default();
        let c1 = received.matches("BG_TWO_FIRST").count();
        let c2 = received.matches("BG_TWO_SECOND").count();
        if c1 >= 1 && c2 >= 1 {
            assert_eq!(c1, 1, "{label}: m1 must arrive once: {received:?}");
            assert_eq!(c2, 1, "{label}: m2 must arrive once: {received:?}");
            assert!(
                received.find("BG_TWO_FIRST").unwrap() < received.find("BG_TWO_SECOND").unwrap(),
                "{label}: m2 must follow m1: {received:?}"
            );
            inner_transport.terminate();
            inner_transport.wait();
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{label}: m2 never arrived after delayed Enter reply; received={received:?}; queue={:?}; tab={:?}; marks={}; over={:?}",
            state.0.with(|r| r.msg_queue.tabs.get(&tab_id).map(|q| format!("phase={:?} len={}", q.phase, q.messages.len()))),
            state.0.with(|r| r.queue_tab_state(&tab_id, &sessions)),
            inner_transport.turn_marks().last_enter_ns(),
            std::fs::read_dir(&turn_dir).ok().map(|d| d.flatten().map(|e| (e.file_name(), std::fs::read_to_string(e.path()).unwrap_or_default())).collect::<Vec<_>>())
        );
    }
}

#[test]
fn background_handover_two_msgs_delayed_enter_reply_claude() {
    run_end_to_end_two_msgs_delayed_enter_reply(Program::Claude);
}

#[test]
fn background_handover_two_msgs_delayed_enter_reply_agy() {
    run_end_to_end_two_msgs_delayed_enter_reply(Program::Agy);
}

#[test]
#[ignore = "helper process invoked by background_handover_waits_after_writer_change tests"]
fn bg_writer_child_helper() {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};

    let agent = std::env::var("BG_AGENT").unwrap();
    let role = std::env::var("BG_ROLE").unwrap();
    let state_tag = std::env::var("BG_STATE").unwrap_or_else(|_| "working".to_owned());
    let turn_script = std::env::var("TURN_SCRIPT").unwrap();
    let sessions_dir = std::env::var("SESSIONS_DIR").unwrap();
    let received_path = std::env::var("RECEIVED").unwrap();
    let ready_flag = std::env::var("BG_READY").unwrap();

    unsafe {
        let mut tty: libc::termios = std::mem::zeroed();
        libc::tcgetattr(0, &mut tty);
        libc::cfmakeraw(&mut tty);
        libc::tcsetattr(0, libc::TCSANOW, &tty);
    }

    let edge = "─".repeat(80);
    let mut out = std::io::stdout();
    let app = if agent == "claude" {
        "claude-code"
    } else {
        "antigravity"
    };
    if agent == "claude" {
        let _ = write!(
            out,
            "\x1b[?2004h\x1b[2J\x1b[H  effort\r\n{edge}\r\n❯ \x1b7\r\n{edge}\r\n  status\x1b8"
        );
        let pid = std::process::id();
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let json = format!(r#"{{"pid":{pid},"status":"shell","startedAt":{ms}}}"#);
        std::fs::write(format!("{sessions_dir}/{pid}.json"), json).unwrap();
    } else {
        let _ = write!(
            out,
            "\x1b[?2004h\x1b[2J\x1b[Hhint\r\n{edge}\r\n>\r\n{edge}\r\n● [00:00:01] sleep running\r\n{edge}\r\n? for shortcuts  auto · 1 task(s) · /tasks\x1b[3;3H"
        );
    }
    let _ = write!(out, "\x1b]7501;state={state_tag}:app={app}\x07");
    let _ = out.flush();

    if role == "first" {
        let stop_body = if agent == "claude" {
            r#"{"background_tasks":[{"type":"shell"}]}"#
        } else {
            r#"{"conversationId":"c1","rootConversationId":"c1","fullyIdle":false}"#
        };
        let run = |phase: &str, body: &str| {
            let mut cmd = Command::new("/bin/sh");
            cmd.arg(&turn_script)
                .arg(phase)
                .arg(&agent)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if let Ok(mut child) = cmd.spawn() {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(body.as_bytes());
                }
                let _ = child.wait();
            }
        };
        run("start", "");
        std::thread::sleep(Duration::from_millis(50));
        run("stop", stop_body);
        let _ = std::fs::write(&ready_flag, std::process::id().to_string());
        // Wait until told to exit so the parent can spawn role="second".
        let stop_file = std::env::var("BG_STOP").unwrap();
        while !std::path::Path::new(&stop_file).exists() {
            std::thread::sleep(Duration::from_millis(15));
        }
        return;
    }

    let _ = std::fs::write(&ready_flag, std::process::id().to_string());
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&received_path)
        .unwrap();
    let mut stdin = std::io::stdin();
    let mut buf = [0u8; 4096];
    while let Ok(n) = stdin.read(&mut buf) {
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        let _ = file.write_all(chunk);
        let _ = file.flush();
    }
}

/// Constructs `Handover` directly and calls `transport.deliver` with a real
/// terminal to verify that when the confirmed writer process is replaced under
/// a staying parent process, the second process receives zero bytes in
/// `Working`, `Idle`, and `Done` states and the refusal is retryable
/// `Why::Working`. For full `enqueue` + `move_queued_messages` coverage, see
/// `run_queue_writer_replacement_test` and `run_queue_unreadable_once_test`.
fn run_writer_replacement_test(agent: Program) {
    use crate::home::Alone;
    use std::os::unix::fs::PermissionsExt;

    let label = match agent {
        Program::Claude => "claude",
        Program::Agy => "agy",
        _ => unreachable!(),
    };
    let kind = match agent {
        Program::Claude => ProgramKind::Claude,
        Program::Agy => ProgramKind::Agy,
        _ => unreachable!(),
    };
    let exe = std::env::current_exe().unwrap();

    for state_tag in ["working", "idle", "done"] {
        let root = std::env::temp_dir().join(format!(
            "rt-bg-rep-{label}-{state_tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store_dir = root.join("store");
        let turn_dir = root.join("turn-over");
        let sessions_dir = root.join("sessions");
        let hook_dir = match agent {
            Program::Claude => root.join("claude-plugin/hooks"),
            Program::Agy => root.join("agent-start"),
            _ => unreachable!(),
        };
        std::fs::create_dir_all(&store_dir).unwrap();
        std::fs::create_dir_all(&turn_dir).unwrap();
        std::fs::set_permissions(&turn_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::create_dir_all(&hook_dir).unwrap();

        let turn_script = hook_dir.join("turn");
        std::fs::write(&turn_script, crate::start_hook::TURN_SCRIPT).unwrap();
        std::fs::set_permissions(&turn_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let wrapper = root.join("ask-hook-wrapper");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nRT_HOOK_ARGS=\"$(printf '%s\\n' \"$@\")\" exec \"{}\" --exact msg_queue::tests::turn_hook_cli_helper --ignored --nocapture\n",
                exe.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

        let session_id: u64 = 10;
        let received_path = root.join("received.txt");
        let ready1 = root.join("ready1");
        let ready2 = root.join("ready2");
        let stop1 = root.join("stop1");
        let script = format!(
            "BG_ROLE=first BG_STATE=working BG_READY=\"$READY1\" BG_STOP=\"$STOP1\" \"$EXE\" --exact msg_queue::tests::bg_writer_child_helper --ignored --nocapture; \
             BG_ROLE=second BG_STATE=\"{state_tag}\" BG_READY=\"$READY2\" exec \"$EXE\" --exact msg_queue::tests::bg_writer_child_helper --ignored --nocapture"
        );
        let mut opts = crate::terminal::SpawnOptions::new("/bin/sh", &root)
            .args(["-c", &script])
            .env("PATH", "/usr/bin:/bin")
            .env("EXE", &exe)
            .env("BG_AGENT", label)
            .env("RUSTERM_SESSION_ID", session_id.to_string())
            .env("RUSTERM_SOCKET", "/tmp/fake-rep.sock")
            .env("RUSTERM_ASK_HOOK", &wrapper)
            .env("TURN_SCRIPT", &turn_script)
            .env("SESSIONS_DIR", &sessions_dir)
            .env("RECEIVED", &received_path)
            .env("READY1", &ready1)
            .env("READY2", &ready2)
            .env("STOP1", &stop1);
        opts.alone();
        let term = crate::terminal::Terminal::spawn(opts, || {}).unwrap();
        let transport = Arc::new(crate::transport::InProcessTransport::new(term));

        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready1.exists() {
            assert!(
                Instant::now() < deadline,
                "{label}/{state_tag}: first child not ready"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        // Confirm the first child's background proof directly against LiveProcEnv.
        let (_, status) = transport.program_status();
        let status = status.expect("status");
        let screen = transport.fresh_snapshot().unwrap();
        let env =
            crate::turn_over::LiveProcEnv::snapshot(transport.pid(), Some(sessions_dir.clone()));
        let marks = transport.turn_marks();
        let confirmed = crate::turn_over::evaluate(
            &turn_dir,
            session_id,
            agent,
            &status,
            &marks,
            &screen,
            &env,
            crate::turn_over::now_ns() + 2_000_000_000,
        )
        .expect("first child proof confirmed");

        // Now exit the first child and let the second child start under the
        // exact same parent process in the exact same terminal.
        std::fs::write(&stop1, b"1").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready2.exists() {
            assert!(
                Instant::now() < deadline,
                "{label}/{state_tag}: second child not ready"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let expected_state = match state_tag {
            "working" => State::Working,
            "idle" => State::Idle,
            "done" => State::Done,
            _ => unreachable!(),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while transport.program_status().1.map(|s| s.state) != Some(expected_state) {
            assert!(
                Instant::now() < deadline,
                "{label}/{state_tag}: second state not seen"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        // Build a background Handover holding the FIRST child's confirmed proof
        // and attempt delivery against the SECOND child in the same terminal.
        let handover = deliver::Handover::new_background(
            session_id,
            agent,
            confirmed,
            Some(turn_dir.clone()),
            Some(sessions_dir.clone()),
            transport.pid(),
            transport.turn_marks(),
        );
        let message = deliver::Message {
            text: "FOR_FIRST_ONLY".to_owned(),
            paste: false,
            call: control::Call::default(),
            came: Instant::now(),
            whom: match agent {
                Program::Claude => deliver::For::Claude,
                Program::Agy => deliver::For::Agent(Program::Agy),
                _ => unreachable!(),
            },
            met: deliver::Met::default(),
            guard: deliver::TurnGuard::from_handover(handover),
        };
        let answer = transport.deliver(message);
        let received = std::fs::read_to_string(&received_path).unwrap_or_default();
        transport.terminate();
        transport.wait();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(
            answer,
            deliver::Answer::Not {
                stage: deliver::Stage::Untouched,
                why: deliver::Why::Working,
                stashed: false,
            },
            "{label}/{state_tag}: replaced writer must return retryable Why::Working, got {answer:?}"
        );
        assert!(
            received.is_empty(),
            "{label}/{state_tag}: second writer received bytes: {received:?}"
        );
    }
    let _ = kind;
}

#[test]
fn background_handover_waits_after_writer_change_claude() {
    run_writer_replacement_test(Program::Claude);
}

#[test]
fn background_handover_waits_after_writer_change_agy() {
    run_writer_replacement_test(Program::Agy);
}

/// Echoing stand-in for full queue tests: draws the Claude Code or `agy` box,
/// optionally runs `start`+`stop` turn hooks, logs every received byte to
/// `RECEIVED`, shows pasted text in the box, and clears the box on Enter.
#[test]
#[ignore = "helper process invoked by queue_replacement_after_confirm / queue_unreadable_proc_once tests"]
fn bg_queue_echo_helper() {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};

    let agent = std::env::var("BG_AGENT").unwrap();
    let role = std::env::var("BG_ROLE").unwrap();
    let state_tag = std::env::var("BG_STATE").unwrap_or_else(|_| "working".to_owned());
    let turn_script = std::env::var("TURN_SCRIPT").unwrap();
    let sessions_dir = std::env::var("SESSIONS_DIR").unwrap();
    let received_path = std::env::var("RECEIVED").unwrap();
    let ready_flag = std::env::var("BG_READY").unwrap();
    let stop_file = std::env::var("BG_STOP").ok();

    unsafe {
        let mut tty: libc::termios = std::mem::zeroed();
        libc::tcgetattr(0, &mut tty);
        libc::cfmakeraw(&mut tty);
        libc::tcsetattr(0, libc::TCSANOW, &tty);
    }

    let edge = "─".repeat(80);
    let app = if agent == "claude" {
        "claude-code"
    } else {
        "antigravity"
    };
    let redraw = |out: &mut std::io::Stdout, text: &str| {
        if agent == "claude" {
            let _ = write!(
                out,
                "\x1b[?2004h\x1b[2J\x1b[H  effort\r\n{edge}\r\n❯ {text}\x1b7\r\n{edge}\r\n  status\x1b8"
            );
        } else {
            let _ = write!(
                out,
                "\x1b[?2004h\x1b[2J\x1b[Hhint\r\n{edge}\r\n> {text}\x1b7\r\n{edge}\r\n● [00:00:01] sleep running\r\n{edge}\r\n? for shortcuts  auto · 1 task(s) · /tasks\x1b8"
            );
        }
        let _ = write!(out, "\x1b]7501;state={state_tag}:app={app}\x07");
        let _ = out.flush();
    };

    let mut out = std::io::stdout();
    if agent == "claude" {
        let pid = std::process::id();
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let json = format!(r#"{{"pid":{pid},"status":"shell","startedAt":{ms}}}"#);
        std::fs::write(format!("{sessions_dir}/{pid}.json"), json).unwrap();
    }
    redraw(&mut out, "");

    if role == "first" {
        let stop_body = if agent == "claude" {
            r#"{"background_tasks":[{"type":"shell"}]}"#
        } else {
            r#"{"conversationId":"c1","rootConversationId":"c1","fullyIdle":false}"#
        };
        let run = |phase: &str, body: &str| {
            let mut cmd = Command::new("/bin/sh");
            cmd.arg(&turn_script)
                .arg(phase)
                .arg(&agent)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if let Ok(mut child) = cmd.spawn() {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(body.as_bytes());
                }
                let _ = child.wait();
            }
        };
        run("start", "");
        std::thread::sleep(Duration::from_millis(50));
        run("stop", stop_body);
    }

    let _ = std::fs::write(&ready_flag, std::process::id().to_string());

    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = stdin.read(&mut buf) {
            if tx.send(buf[..n].to_vec()).is_err() {
                return;
            }
        }
    });

    let mut box_text = String::new();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&received_path)
        .unwrap();
    loop {
        if stop_file
            .as_deref()
            .is_some_and(|p| std::path::Path::new(p).exists())
        {
            return;
        }
        match rx.recv_timeout(Duration::from_millis(15)) {
            Ok(chunk) => {
                let _ = file.write_all(&chunk);
                let _ = file.flush();
                let s = String::from_utf8_lossy(&chunk);
                if s.contains('\r') {
                    box_text.clear();
                } else {
                    let cleaned = s.replace("\x1b[200~", "").replace("\x1b[201~", "");
                    box_text.push_str(&cleaned);
                }
                redraw(&mut out, &box_text);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Full queue test: enqueues a message, starts delivery with
/// `move_queued_messages`, stops right after `confirm_twice` returns yes via
/// `after_confirm_hook`, replaces the agent under the same staying `/bin/sh`
/// launcher with a new process reporting `Working`, `Idle`, or `Done`, and
/// checks that the first try writes zero bytes and keeps the message queued
/// with its place and reason. When the new process is at rest (`Idle`/`Done`),
/// a subsequent try delivers it exactly once.
fn run_queue_writer_replacement_test(agent: Program) {
    use crate::home::Alone;
    use std::os::unix::fs::PermissionsExt;

    let label = match agent {
        Program::Claude => "claude",
        Program::Agy => "agy",
        _ => unreachable!(),
    };
    let kind = match agent {
        Program::Claude => ProgramKind::Claude,
        Program::Agy => ProgramKind::Agy,
        _ => unreachable!(),
    };
    let exe = std::env::current_exe().unwrap();

    for state_tag in ["working", "idle", "done"] {
        let root = std::env::temp_dir().join(format!(
            "rt-q-rep-{label}-{state_tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let turn_dir = root.join("turn-over");
        let sessions_dir = root.join("sessions");
        let hook_dir = match agent {
            Program::Claude => root.join("claude-plugin/hooks"),
            Program::Agy => root.join("agent-start"),
            _ => unreachable!(),
        };
        std::fs::create_dir_all(&turn_dir).unwrap();
        std::fs::set_permissions(&turn_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::create_dir_all(&hook_dir).unwrap();

        let turn_script = hook_dir.join("turn");
        std::fs::write(&turn_script, crate::start_hook::TURN_SCRIPT).unwrap();
        std::fs::set_permissions(&turn_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let wrapper = root.join("ask-hook-wrapper");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nRT_HOOK_ARGS=\"$(printf '%s\\n' \"$@\")\" exec \"{}\" --exact msg_queue::tests::turn_hook_cli_helper --ignored --nocapture\n",
                exe.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

        let session_id: u64 = 10;
        let received_path = root.join("received.txt");
        let ready1 = root.join("ready1");
        let ready2 = root.join("ready2");
        let stop1 = root.join("stop1");
        let script = format!(
            "BG_ROLE=first BG_STATE=working BG_READY=\"$READY1\" BG_STOP=\"$STOP1\" \"$EXE\" --exact msg_queue::tests::bg_queue_echo_helper --ignored --nocapture; \
             BG_ROLE=second BG_STATE=\"{state_tag}\" BG_READY=\"$READY2\" exec \"$EXE\" --exact msg_queue::tests::bg_queue_echo_helper --ignored --nocapture"
        );
        let mut opts = crate::terminal::SpawnOptions::new("/bin/sh", &root)
            .args(["-c", &script])
            .env("PATH", "/usr/bin:/bin")
            .env("EXE", &exe)
            .env("BG_AGENT", label)
            .env("RUSTERM_SESSION_ID", session_id.to_string())
            .env("RUSTERM_SOCKET", "/tmp/fake-q-rep.sock")
            .env("RUSTERM_ASK_HOOK", &wrapper)
            .env("TURN_SCRIPT", &turn_script)
            .env("SESSIONS_DIR", &sessions_dir)
            .env("RECEIVED", &received_path)
            .env("READY1", &ready1)
            .env("READY2", &ready2)
            .env("STOP1", &stop1);
        opts.alone();
        let term = crate::terminal::Terminal::spawn(opts, || {}).unwrap();
        let transport = Arc::new(crate::transport::InProcessTransport::new(term));

        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready1.exists() {
            assert!(
                Instant::now() < deadline,
                "{label}/{state_tag}: first child not ready"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        let (_, status) = transport.program_status();
        let status = status.expect("status");
        let screen = transport.fresh_snapshot().unwrap();
        let env =
            crate::turn_over::LiveProcEnv::snapshot(transport.pid(), Some(sessions_dir.clone()));
        let marks = transport.turn_marks();
        let deadline = Instant::now() + Duration::from_secs(5);
        let confirmed = loop {
            if let Some(c) = crate::turn_over::evaluate(
                &turn_dir,
                session_id,
                agent,
                &status,
                &marks,
                &screen,
                &env,
                crate::turn_over::now_ns(),
            ) {
                break c;
            }
            assert!(
                Instant::now() < deadline,
                "{label}/{state_tag}: first proof never confirmed"
            );
            std::thread::sleep(Duration::from_millis(50));
        };

        let expected_state = match state_tag {
            "working" => State::Working,
            "idle" => State::Idle,
            "done" => State::Done,
            _ => unreachable!(),
        };
        let fired = Arc::new(AtomicBool::new(false));
        let fired_in = Arc::clone(&fired);
        let stop1_in = stop1.clone();
        let ready2_in = ready2.clone();
        let transport_in = Arc::clone(&transport);
        let after_confirm_hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if fired_in.swap(true, Ordering::AcqRel) {
                return;
            }
            std::fs::write(&stop1_in, b"1").unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready2_in.exists() {
                assert!(Instant::now() < deadline, "second child not ready");
                std::thread::sleep(Duration::from_millis(20));
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while transport_in.program_status().1.map(|s| s.state) != Some(expected_state) {
                assert!(Instant::now() < deadline, "second state not seen");
                std::thread::sleep(Duration::from_millis(20));
            }
        });

        let mut tab = crate::Session::new("/tmp", None, agent, Status::Running);
        let tab_id = format!("tab-q-rep-{label}-{state_tag}");
        tab.tab_id = tab_id.clone();
        tab.reported = true;
        tab.live = Some(session_id);
        let mut rusterm = Rusterm {
            profiles: vec![crate::profiles::ProfileState {
                workspaces: vec![crate::Workspace::new("demo", vec![tab])],
                ..crate::profiles::ProfileState::default()
            }],
            ..Rusterm::default()
        };
        rusterm.msg_queue.turn_over_dir_override = Some(turn_dir.clone());
        rusterm.msg_queue.sessions_dir_override = Some(sessions_dir.clone());
        rusterm.msg_queue.after_confirm_hook = Some(after_confirm_hook);
        rusterm
            .msg_queue
            .turn_over_cache
            .insert(tab_id.clone(), confirmed);
        let mut msg = sample(77, &tab_id, Some(1), "FOR_TAB_QUEUE");
        msg.expected_program = kind;
        msg.expected_live = Some(session_id);
        let msg_id = msg.id;
        rusterm.msg_queue.enqueue(msg).unwrap();

        let (_harness, state, sessions) =
            crate::resume_guard::tests::open_with(rusterm, None, |_, _| {});
        sessions.insert_test_transport(
            session_id,
            &tab_id,
            Arc::clone(&transport) as Arc<dyn SessionTransport>,
        );

        // Start delivery through move_queued_messages (Saving -> HandingOver).
        state.1.update(|r| r.move_queued_messages(&sessions));

        // Wait until the delivery worker completes its first try and returns
        // the message to the queue (Retry, or Ready after the watcher sees no
        // proof while the tab status has not yet flipped from Running).
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            state.1.update(|r| r.move_queued_messages(&sessions));
            let phase = state.0.with(|r| r.msg_queue.phase_of(&tab_id));
            if fired.load(Ordering::Acquire)
                && !matches!(phase, Phase::Saving(_) | Phase::HandingOver(_))
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{label}/{state_tag}: first try never returned; phase={phase:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        // First try typed zero bytes and kept the message at the front of the queue.
        let received = std::fs::read_to_string(&received_path).unwrap_or_default();
        assert!(
            received.is_empty(),
            "{label}/{state_tag}: first try must write zero bytes; got {received:?}"
        );
        state.0.with(|r| {
            let queued = r.msg_queue.list_for_tab(&tab_id);
            assert_eq!(
                queued.len(),
                1,
                "{label}/{state_tag}: message must remain queued"
            );
            assert_eq!(queued[0].id, msg_id, "{label}/{state_tag}: place preserved");
        });

        // If the new process is at rest (Idle/Done), a later try delivers exactly once.
        if matches!(expected_state, State::Idle | State::Done) {
            state.1.update(|r| {
                if let Phase::Retry { at, .. } =
                    &mut r.msg_queue.tabs.get_mut(&tab_id).unwrap().phase
                {
                    *at = Instant::now() - Duration::from_secs(1);
                }
                r.msg_queue.turn_over_cache.remove(&tab_id);
                r.workspaces[0].sessions[0].status = Status::Idle;
                r.msg_queue.after_confirm_hook = None;
                r.move_queued_messages(&sessions);
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                state.1.update(|r| r.move_queued_messages(&sessions));
                let received = std::fs::read_to_string(&received_path).unwrap_or_default();
                if received.contains("FOR_TAB_QUEUE") {
                    assert_eq!(
                        received.matches("FOR_TAB_QUEUE").count(),
                        1,
                        "{label}/{state_tag}: must arrive exactly once; got {received:?}"
                    );
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "{label}/{state_tag}: later try never delivered; received={received:?}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        transport.terminate();
        transport.wait();
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Full queue test: process cannot be read once right after `confirm_twice`
/// said yes -> that try writes zero bytes and waits; once readable again, the
/// message arrives exactly once.
fn run_queue_unreadable_once_test(agent: Program) {
    use crate::home::Alone;
    use std::os::unix::fs::PermissionsExt;

    struct UnreadableEnv;
    impl crate::turn_over::ProcEnv for UnreadableEnv {
        fn shell_pid(&self) -> Option<u32> {
            None
        }
        fn is_descendant(&self, _: u32, _: u32) -> bool {
            false
        }
        fn process_start_ns(&self, _: u32) -> Option<u64> {
            None
        }
        fn process_pgid(&self, _: u32) -> Option<u32> {
            None
        }
        fn front_job(&self, _: u32) -> Option<u32> {
            None
        }
        fn is_inner(&self, _: u32, _: u32) -> Option<bool> {
            None
        }
        fn claude_session_status(&self, _: u32) -> Option<String> {
            None
        }
    }

    let label = match agent {
        Program::Claude => "claude",
        Program::Agy => "agy",
        _ => unreachable!(),
    };
    let kind = match agent {
        Program::Claude => ProgramKind::Claude,
        Program::Agy => ProgramKind::Agy,
        _ => unreachable!(),
    };
    let exe = std::env::current_exe().unwrap();
    let root = std::env::temp_dir().join(format!("rt-q-unr-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let turn_dir = root.join("turn-over");
    let sessions_dir = root.join("sessions");
    let hook_dir = match agent {
        Program::Claude => root.join("claude-plugin/hooks"),
        Program::Agy => root.join("agent-start"),
        _ => unreachable!(),
    };
    std::fs::create_dir_all(&turn_dir).unwrap();
    std::fs::set_permissions(&turn_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir_all(&sessions_dir).unwrap();
    std::fs::create_dir_all(&hook_dir).unwrap();

    let turn_script = hook_dir.join("turn");
    std::fs::write(&turn_script, crate::start_hook::TURN_SCRIPT).unwrap();
    std::fs::set_permissions(&turn_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let wrapper = root.join("ask-hook-wrapper");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nRT_HOOK_ARGS=\"$(printf '%s\\n' \"$@\")\" exec \"{}\" --exact msg_queue::tests::turn_hook_cli_helper --ignored --nocapture\n",
            exe.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let session_id: u64 = 10;
    let received_path = root.join("received.txt");
    let ready1 = root.join("ready1");
    let stop1 = root.join("stop1");
    let script = "BG_ROLE=first BG_STATE=working BG_READY=\"$READY1\" BG_STOP=\"$STOP1\" exec \"$EXE\" --exact msg_queue::tests::bg_queue_echo_helper --ignored --nocapture";
    let mut opts = crate::terminal::SpawnOptions::new("/bin/sh", &root)
        .args(["-c", script])
        .env("PATH", "/usr/bin:/bin")
        .env("EXE", &exe)
        .env("BG_AGENT", label)
        .env("RUSTERM_SESSION_ID", session_id.to_string())
        .env("RUSTERM_SOCKET", "/tmp/fake-q-unr.sock")
        .env("RUSTERM_ASK_HOOK", &wrapper)
        .env("TURN_SCRIPT", &turn_script)
        .env("SESSIONS_DIR", &sessions_dir)
        .env("RECEIVED", &received_path)
        .env("READY1", &ready1)
        .env("STOP1", &stop1);
    opts.alone();
    let term = crate::terminal::Terminal::spawn(opts, || {}).unwrap();
    let transport = Arc::new(crate::transport::InProcessTransport::new(term));

    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready1.exists() {
        assert!(Instant::now() < deadline, "{label}: child not ready");
        std::thread::sleep(Duration::from_millis(20));
    }

    let (_, status) = transport.program_status();
    let status = status.expect("status");
    let screen = transport.fresh_snapshot().unwrap();
    let env = crate::turn_over::LiveProcEnv::snapshot(transport.pid(), Some(sessions_dir.clone()));
    let marks = transport.turn_marks();
    let deadline = Instant::now() + Duration::from_secs(5);
    let confirmed = loop {
        if let Some(c) = crate::turn_over::evaluate(
            &turn_dir,
            session_id,
            agent,
            &status,
            &marks,
            &screen,
            &env,
            crate::turn_over::now_ns(),
        ) {
            break c;
        }
        assert!(Instant::now() < deadline, "{label}: proof never confirmed");
        std::thread::sleep(Duration::from_millis(50));
    };

    let fail_once = Arc::new(AtomicBool::new(false));
    let unreadable_hits = Arc::new(AtomicUsize::new(0));
    let fail_flag_hook = Arc::clone(&fail_once);
    let fail_flag_env = Arc::clone(&fail_once);
    let hits_env = Arc::clone(&unreadable_hits);
    let shell_pid = transport.pid();
    let sessions_in = sessions_dir.clone();
    let proc_env_override: Arc<
        dyn Fn() -> Arc<dyn crate::turn_over::ProcEnv + Send + Sync> + Send + Sync,
    > = Arc::new(move || {
        if fail_flag_env.swap(false, Ordering::AcqRel) {
            hits_env.fetch_add(1, Ordering::AcqRel);
            Arc::new(UnreadableEnv)
        } else {
            Arc::new(crate::turn_over::LiveProcEnv::snapshot(
                shell_pid,
                Some(sessions_in.clone()),
            ))
        }
    });
    let fired_once = Arc::new(AtomicBool::new(false));
    let after_confirm_hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if !fired_once.swap(true, Ordering::AcqRel) {
            fail_flag_hook.store(true, Ordering::Release);
        }
    });

    let mut tab = crate::Session::new("/tmp", None, agent, Status::Running);
    let tab_id = format!("tab-q-unr-{label}");
    tab.tab_id = tab_id.clone();
    tab.reported = true;
    tab.live = Some(session_id);
    let mut rusterm = Rusterm {
        profiles: vec![crate::profiles::ProfileState {
            workspaces: vec![crate::Workspace::new("demo", vec![tab])],
            ..crate::profiles::ProfileState::default()
        }],
        ..Rusterm::default()
    };
    rusterm.msg_queue.turn_over_dir_override = Some(turn_dir.clone());
    rusterm.msg_queue.sessions_dir_override = Some(sessions_dir.clone());
    rusterm.msg_queue.proc_env_override = Some(proc_env_override);
    rusterm.msg_queue.after_confirm_hook = Some(after_confirm_hook);
    rusterm
        .msg_queue
        .turn_over_cache
        .insert(tab_id.clone(), confirmed);
    let mut msg = sample(88, &tab_id, Some(1), "ONCE_AFTER_UNREADABLE");
    msg.expected_program = kind;
    msg.expected_live = Some(session_id);
    rusterm.msg_queue.enqueue(msg).unwrap();

    let (_harness, state, sessions) =
        crate::resume_guard::tests::open_with(rusterm, None, |_, _| {});
    sessions.insert_test_transport(
        session_id,
        &tab_id,
        Arc::clone(&transport) as Arc<dyn SessionTransport>,
    );

    state.1.update(|r| r.move_queued_messages(&sessions));

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        state.1.update(|r| r.move_queued_messages(&sessions));
        let received = std::fs::read_to_string(&received_path).unwrap_or_default();
        if received.contains("ONCE_AFTER_UNREADABLE") {
            assert_eq!(
                unreadable_hits.load(Ordering::Acquire),
                1,
                "{label}: unreadable process check must have fired once"
            );
            assert_eq!(
                received.matches("ONCE_AFTER_UNREADABLE").count(),
                1,
                "{label}: must arrive exactly once; got {received:?}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{label}: unreadable-once message never arrived; hits={}; received={received:?}; phase={:?}",
            unreadable_hits.load(Ordering::Acquire),
            state.0.with(|r| r.msg_queue.phase_of(&tab_id)),
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    std::fs::write(&stop1, b"1").unwrap();
    transport.terminate();
    transport.wait();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn queue_replacement_after_confirm_waits_then_delivers_at_rest_claude() {
    run_queue_writer_replacement_test(Program::Claude);
}

#[test]
fn queue_replacement_after_confirm_waits_then_delivers_at_rest_agy() {
    run_queue_writer_replacement_test(Program::Agy);
}

#[test]
fn queue_unreadable_proc_once_waits_then_delivers_once_claude() {
    run_queue_unreadable_once_test(Program::Claude);
}

#[test]
fn queue_unreadable_proc_once_waits_then_delivers_once_agy() {
    run_queue_unreadable_once_test(Program::Agy);
}

#[test]
fn claude_empty_box_with_indented_row_is_empty_and_draft_with_menu_waits() {
    let edge = "─".repeat(80);
    let now = Instant::now();
    let keys = LastKeys::default();
    let check = |vt: &str| {
        let mut screen = crate::terminal::snapshot_from_vt(80, 12, vt.as_bytes());
        screen.bracketed_paste = true;
        check_box_state(Program::Claude, &screen, &keys, now, now)
    };

    // Empty box with 4-space indented row beside it must be Empty in both modes
    // (matching deliver.rs, which refuses a menu only beside a draft).
    let full_indented_above = format!(
        "\x1b[?1049h    indented row\r\n{edge}\r\n❯ \r\n{edge}\r\n  ⏵⏵ auto mode on\x1b[3;3H"
    );
    let inline_indented_below =
        format!("  effort\r\n{edge}\r\n❯ \r\n{edge}\r\n    indented row\x1b[3;3H");
    assert_eq!(
        check(&full_indented_above),
        (BoxCheck::Empty, None),
        "fullscreen empty box with 4-space indented row above"
    );
    assert_eq!(
        check(&inline_indented_below),
        (BoxCheck::Empty, None),
        "inline empty box with 4-space indented row below (no permission row)"
    );

    // Draft with an open menu still waits with the menu reason in both modes.
    let full_draft_menu =
        format!("\x1b[?1049h  ❯ /copy    Copy last\r\n{edge}\r\n❯ /co\r\n{edge}\r\n  on\x1b[3;6H");
    let inline_draft_menu =
        format!("  effort\r\n{edge}\r\n❯ /co\r\n{edge}\r\n  ❯ /copy    Copy last\x1b[3;6H");
    assert_eq!(
        check(&full_draft_menu),
        (BoxCheck::HasDraft, Some(deliver::Why::Menu.queued_text())),
        "fullscreen draft with menu"
    );
    assert_eq!(
        check(&inline_draft_menu),
        (BoxCheck::HasDraft, Some(deliver::Why::Menu.queued_text())),
        "inline draft with menu"
    );

    // Empty box with a stashed draft stays blocked (safe side).
    let full_empty_stashed = format!(
        "\x1b[?1049h  draft stashed\r\n{edge}\r\n❯ \r\n{edge}\r\n  ⏵⏵ auto mode on\x1b[3;3H"
    );
    assert_eq!(
        check(&full_empty_stashed),
        (
            BoxCheck::HasDraft,
            Some(deliver::Why::HasDraft.queued_text())
        ),
        "empty box with stashed draft"
    );
}

#[test]
fn watcher_exit_race_does_not_strand_new_message() {
    let mut tab = crate::Session::new("/tmp", None, Program::Claude, Status::Running);
    tab.tab_id = "tab-exit-race".to_owned();
    tab.reported = true;
    tab.live = Some(10);
    let rusterm = Rusterm {
        profiles: vec![crate::profiles::ProfileState {
            workspaces: vec![crate::Workspace::new("demo", vec![tab])],
            ..crate::profiles::ProfileState::default()
        }],
        ..Rusterm::default()
    };
    let transport = Arc::new(FakeTransport {
        calls: AtomicUsize::new(0),
        working: AtomicBool::new(true),
        flip_working_after_first: false,
        answer: deliver::Answer::Not {
            stage: deliver::Stage::Untouched,
            why: deliver::Why::NoBox,
            stashed: false,
        },
    });
    let (_harness, state, sessions) =
        crate::resume_guard::tests::open_with(rusterm, None, move |_, _| {});
    sessions.insert_test_transport(
        10,
        "tab-exit-race",
        Arc::clone(&transport) as Arc<dyn SessionTransport>,
    );

    let (at_exit_tx, at_exit_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    state.1.update(|r| {
        *r.msg_queue.watch_exit_gate.lock().unwrap() = Some(Box::new(move || {
            let _ = at_exit_tx.send(());
            let _ = release_rx.recv();
        }));
        r.msg_queue
            .enqueue(sample(1, "tab-exit-race", Some(1), "first"))
            .unwrap();
        r.sync_turn_over_watcher(&sessions);
        // Clear targets so the watcher sees empty on its first iteration.
        r.msg_queue.tabs.clear();
        r.sync_turn_over_watcher(&sessions);
    });

    at_exit_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("watcher saw empty list and paused before exiting");

    // A new message arrives while the old watcher is about to exit.
    state.1.update(|r| {
        r.msg_queue
            .enqueue(sample(2, "tab-exit-race", Some(1), "second"))
            .unwrap();
        r.sync_turn_over_watcher(&sessions);
    });
    let _ = release_tx.send(());
    // Wait briefly for the exiting watcher thread to finish its exit step.
    std::thread::sleep(Duration::from_millis(50));

    let (has_targets, is_running) = state.0.with(|r| {
        let ws = r.msg_queue.watch_state.lock().unwrap();
        (!ws.targets.is_empty(), ws.running)
    });
    assert!(has_targets);
    assert!(
        is_running,
        "new message must not be stranded with no watcher running"
    );
    // Clean up watcher thread.
    state.1.update(|r| {
        r.msg_queue.tabs.clear();
        r.sync_turn_over_watcher(&sessions);
    });
}

#[test]
fn handover_that_already_saw_running_then_idle_does_not_wait_30s() {
    let now = Instant::now();
    let m1 = sample(1, "tab-fast-turn", Some(1), "one");
    let m2 = sample(2, "tab-fast-turn", Some(1), "two");
    let mut q = MsgQueue::default();
    q.enqueue(m1).unwrap();
    q.enqueue(m2).unwrap();

    let idle = idle_claude();
    let running = TabState {
        status: Status::Running,
        ..idle
    };
    let running_over = TabState {
        status: Status::Running,
        turn_over: true,
        ..idle
    };

    // Move m1 to Phase::HandingOver.
    let saved = start_next(&mut q, "tab-fast-turn", idle, now).unwrap();
    assert_eq!(saved.id, 1);
    assert!(matches!(
        q.tabs.get("tab-fast-turn").unwrap().phase,
        Phase::HandingOver(_)
    ));

    // A background handover still in (Running, turn_over=true) must NOT count as
    // having seen the new turn start.
    q.apply_event("tab-fast-turn", StepEvent::Tick, running_over, now);

    // Real program / queue_560 interleaving: Enter is recorded on the Handover
    // before the write returns, then Running (observed strictly after Enter)
    // and Idle arrive BEFORE StepEvent::Delivered is processed.
    let handover = deliver::Handover::new_normal(crate::turn_over::TurnMarks::new());
    handover.note_before_enter();
    q.tabs.get_mut("tab-fast-turn").unwrap().active_handover = Some(handover);
    let t_run = crate::turn_over::now_ns().max(1);
    q.apply_event_observed("tab-fast-turn", StepEvent::Tick, running, t_run, now);
    q.apply_event_observed("tab-fast-turn", StepEvent::Tick, idle, t_run + 1, now);

    q.apply_event(
        "tab-fast-turn",
        StepEvent::Delivered {
            msg_id: 1,
            delivered: true,
            retryable: false,
            unclear: false,
            reason: None,
            to_session_id: Some(10),
            reply_json: serde_json::json!({ "status": "delivered" }),
        },
        idle,
        now,
    );
    let phase = &q.tabs.get("tab-fast-turn").unwrap().phase;
    assert_eq!(
        *phase,
        Phase::Ready,
        "after seeing Running then Idle during HandingOver, Delivered must not stall in AwaitStart for 30 s"
    );
    let front = q.tabs.get("tab-fast-turn").unwrap().messages.front();
    assert!(phase_is_due(phase, front, idle, now));

    // Safety check: if HandingOver only saw (Running, turn_over=true), Delivered
    // while still (Running, turn_over=true) must NOT jump straight to Ready.
    let mut q2 = MsgQueue::default();
    q2.enqueue(sample(10, "tab-bg-fast", Some(1), "one"))
        .unwrap();
    q2.enqueue(sample(11, "tab-bg-fast", Some(1), "two"))
        .unwrap();
    let _ = start_next(&mut q2, "tab-bg-fast", running_over, now).unwrap();
    q2.apply_event("tab-bg-fast", StepEvent::Tick, running_over, now);
    q2.apply_event(
        "tab-bg-fast",
        StepEvent::Delivered {
            msg_id: 10,
            delivered: true,
            retryable: false,
            unclear: false,
            reason: None,
            to_session_id: Some(10),
            reply_json: serde_json::json!({ "status": "delivered" }),
        },
        running_over,
        now,
    );
    assert!(
        matches!(
            q2.tabs.get("tab-bg-fast").unwrap().phase,
            Phase::AwaitStart { .. }
        ),
        "background handover that only saw turn_over=true must stay in AwaitStart"
    );
}

#[test]
fn spawn_queued_delivery_fixes_recipient_for_agy_and_codex() {
    struct CaptureWhom {
        seen: Mutex<Option<For>>,
    }
    impl SessionTransport for CaptureWhom {
        fn write_user(&self, _: &[u8]) -> std::io::Result<()> {
            Ok(())
        }
        fn send_control_input(&self, _: &str, _: bool) -> std::io::Result<()> {
            Ok(())
        }
        fn resize(&self, _: u16, _: u16, _: u16, _: u16) -> std::io::Result<()> {
            Ok(())
        }
        fn scroll(&self, _: i32) {}
        fn scroll_to_bottom(&self) {}
        fn snapshot(&self) -> Arc<Snapshot> {
            Arc::new(crate::terminal::snapshot_from_vt(80, 24, b"$ "))
        }
        fn fresh_snapshot(&self) -> std::io::Result<Arc<Snapshot>> {
            Ok(self.snapshot())
        }
        fn tail_lines(&self, _: usize) -> Vec<String> {
            Vec::new()
        }
        fn text_between(
            &self,
            _: crate::terminal::Position,
            _: crate::terminal::Position,
        ) -> String {
            String::new()
        }
        fn copy_between(
            &self,
            _: crate::terminal::Position,
            _: crate::terminal::Position,
            done: CopyDone,
        ) {
            done(Some(String::new()));
        }
        fn program_status(&self) -> (Option<ExitStatus>, Option<ProgramStatus>) {
            (None, None)
        }
        fn acknowledge_status(&self) {}
        fn prompt(&self) -> Prompt {
            Prompt::Ready
        }
        fn type_at_prompt(&self, _: &str) -> std::io::Result<Prompt> {
            Ok(Prompt::Ready)
        }
        fn pid(&self) -> Option<u32> {
            Some(1)
        }
        fn terminate(&self) {}
        fn wait(&self) {}
        fn user_input_seq(&self) -> u64 {
            0
        }
        fn user_keys(&self) -> u64 {
            0
        }
        fn note_user_key(&self) {}
        fn search(&self, _: &str, done: SearchDone) {
            done(Some(Vec::new()));
        }
        fn scroll_to_match(
            &self,
            _: &str,
            found: crate::terminal::SearchMatch,
        ) -> Option<crate::terminal::SearchMatch> {
            Some(found)
        }
        fn clear_scrollback(&self) -> bool {
            true
        }
        fn follow_match(&self, _: &str, _: crate::terminal::SearchMatch, done: FollowDone) {
            done(None);
        }
        fn clear_later(&self, done: ClearDone) {
            done(true);
        }
        fn write_checked(&self, _: usize, _: MakeSteps, done: SentDone) -> std::io::Result<()> {
            done(false);
            Ok(())
        }
        fn deliver(&self, message: Message) -> deliver::Answer {
            *self.seen.lock().unwrap() = Some(message.whom);
            deliver::Answer::Not {
                stage: deliver::Stage::Untouched,
                why: deliver::Why::Ended,
                stashed: false,
            }
        }
        fn hold_input(&self, _: Hold) {}
        fn drop_input(&self) {}
        fn flush(&self, _: Instant) -> bool {
            true
        }
        fn logical_line(&self, _: usize) -> Option<LogicalLine> {
            None
        }
        fn set_shown(&self, _: bool) {}
        fn sync_state(&self) -> std::io::Result<()> {
            Ok(())
        }
        fn is_current(&self) -> bool {
            true
        }
        fn last_keys(&self) -> LastKeys {
            LastKeys::default()
        }
        fn turn_marks(&self) -> crate::turn_over::TurnMarks {
            crate::turn_over::TurnMarks::new()
        }
    }

    for (program, kind, expected_whom) in [
        (Program::Claude, ProgramKind::Claude, For::Claude),
        (Program::Agy, ProgramKind::Agy, For::Agent(Program::Agy)),
        (
            Program::Codex,
            ProgramKind::Codex,
            For::Agent(Program::Codex),
        ),
    ] {
        let tab_id = format!("tab-whom-{program:?}");
        let mut tab = crate::Session::new("/tmp", None, program, Status::Idle);
        tab.tab_id = tab_id.clone();
        tab.reported = true;
        tab.live = Some(10);
        let rusterm = Rusterm {
            profiles: vec![crate::profiles::ProfileState {
                workspaces: vec![crate::Workspace::new("demo", vec![tab])],
                ..crate::profiles::ProfileState::default()
            }],
            ..Rusterm::default()
        };
        let transport = Arc::new(CaptureWhom {
            seen: Mutex::new(None),
        });
        let (_harness, state, sessions) =
            crate::resume_guard::tests::open_with(rusterm, None, move |_, _| {});
        sessions.insert_test_transport(
            10,
            &tab_id,
            Arc::clone(&transport) as Arc<dyn SessionTransport>,
        );
        let mut msg = sample(1, &tab_id, Some(1), "echo PWNED");
        msg.expected_program = kind;
        let tab_state = TabState {
            exists: true,
            program,
            reported: true,
            status: Status::Idle,
            exited: false,
            live: Some(10),
            turn_over: false,
        };
        state.1.update(|r| {
            r.spawn_queued_delivery(msg, tab_state, &sessions, Instant::now());
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while transport.seen.lock().unwrap().is_none() {
            assert!(Instant::now() < deadline, "{program:?}: deliver not called");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            *transport.seen.lock().unwrap(),
            Some(expected_whom),
            "spawn_queued_delivery must fix whom={expected_whom:?} for {program:?}"
        );
    }
}

#[test]
fn foreign_turn_before_first_enter_does_not_release_second_message() {
    let now = Instant::now();
    let m1 = sample(1, "tab-foreign", Some(1), "one");
    let m2 = sample(2, "tab-foreign", Some(1), "two");
    let mut q = MsgQueue::default();
    q.enqueue(m1).unwrap();
    q.enqueue(m2).unwrap();

    let idle = idle_claude();
    let running = TabState {
        status: Status::Running,
        ..idle
    };
    let _ = start_next(&mut q, "tab-foreign", idle, now).unwrap();
    assert!(matches!(
        q.tabs.get("tab-foreign").unwrap().phase,
        Phase::HandingOver(_)
    ));

    // Attach Handover and run a foreign turn BEFORE message 1's Enter is sent.
    let handover1 = deliver::Handover::new_normal(crate::turn_over::TurnMarks::new());
    q.tabs.get_mut("tab-foreign").unwrap().active_handover = Some(Arc::clone(&handover1));
    let t_foreign = crate::turn_over::now_ns().max(1);
    q.apply_event_observed("tab-foreign", StepEvent::Tick, running, t_foreign, now);
    q.apply_event_observed("tab-foreign", StepEvent::Tick, idle, t_foreign + 1, now);
    // Now message 1 actually sends its Enter strictly after the foreign turn.
    std::thread::sleep(Duration::from_millis(2));
    handover1.note_before_enter();

    // Message 1's delivery finishes after Enter; the earlier foreign turn must
    // NOT release message 2.
    q.apply_event_observed(
        "tab-foreign",
        StepEvent::Delivered {
            msg_id: 1,
            delivered: true,
            retryable: false,
            unclear: false,
            reason: None,
            to_session_id: Some(10),
            reply_json: serde_json::json!({ "status": "delivered" }),
        },
        idle,
        crate::turn_over::now_ns().max(1),
        now,
    );
    assert!(
        matches!(
            q.tabs.get("tab-foreign").unwrap().phase,
            Phase::AwaitStart { .. }
        ),
        "a foreign turn before m1's Enter must NOT release m2; got {:?}",
        q.tabs.get("tab-foreign").unwrap().phase
    );

    // Foreign turn followed by real turn after Enter: real turn MUST still be
    // marked and skip AwaitStart, for both Claude Code and agy.
    for (tab_id, base_id, base_state, kind) in [
        (
            "tab-foreign-then-real-claude",
            10,
            idle_claude(),
            ProgramKind::Claude,
        ),
        (
            "tab-foreign-then-real-agy",
            20,
            TabState {
                program: Program::Agy,
                ..idle_claude()
            },
            ProgramKind::Agy,
        ),
    ] {
        let base_running = TabState {
            status: Status::Running,
            ..base_state
        };
        let mut q2 = MsgQueue::default();
        let mut m1 = sample(base_id, tab_id, Some(1), "one");
        m1.expected_program = kind;
        let mut m2 = sample(base_id + 1, tab_id, Some(1), "two");
        m2.expected_program = kind;
        q2.enqueue(m1).unwrap();
        q2.enqueue(m2).unwrap();
        let _ = start_next(&mut q2, tab_id, base_state, now).unwrap();
        let handover = deliver::Handover::new_normal(crate::turn_over::TurnMarks::new());
        q2.tabs.get_mut(tab_id).unwrap().active_handover = Some(Arc::clone(&handover));
        // Foreign turn before Enter.
        let t_before = crate::turn_over::now_ns().max(1);
        assert!(handover_needs_busy_mark(
            q2.tabs.get(tab_id).unwrap(),
            base_running
        ));
        q2.apply_event_observed(tab_id, StepEvent::Tick, base_running, t_before, now);
        assert!(!handover_needs_busy_mark(
            q2.tabs.get(tab_id).unwrap(),
            base_running
        ));
        q2.apply_event_observed(tab_id, StepEvent::Tick, base_state, t_before + 1, now);
        // Wait strictly past foreign busy timestamp, then Enter and real turn run.
        std::thread::sleep(Duration::from_millis(2));
        handover.note_before_enter();
        assert!(handover_needs_busy_mark(
            q2.tabs.get(tab_id).unwrap(),
            base_running
        ));
        let t_after = crate::turn_over::now_ns().max(1);
        q2.apply_event_observed(tab_id, StepEvent::Tick, base_running, t_after, now);
        assert!(!handover_needs_busy_mark(
            q2.tabs.get(tab_id).unwrap(),
            base_running
        ));
        q2.apply_event_observed(tab_id, StepEvent::Tick, base_state, t_after + 1, now);
        q2.apply_event_observed(
            tab_id,
            StepEvent::Delivered {
                msg_id: base_id,
                delivered: true,
                retryable: false,
                unclear: false,
                reason: None,
                to_session_id: Some(base_id),
                reply_json: serde_json::json!({ "status": "delivered" }),
            },
            base_state,
            t_after + 2,
            now,
        );
        assert_eq!(
            q2.tabs.get(tab_id).unwrap().phase,
            Phase::Ready,
            "{tab_id}: real turn after Enter must still release m2 even after an earlier foreign turn"
        );
    }
}

#[test]
fn ordinary_idle_delivery_does_not_recheck_turn_in_window_560() {
    // Ordinary (non-background) idle delivery checks Idle outside tab_input;
    // Handover::new_normal has expected=None so may_write does not re-check.
    let handover = deliver::Handover::new_normal(crate::turn_over::TurnMarks::new());
    let now = crate::transport::Now {
        screen: Arc::new(crate::terminal::snapshot_from_vt(80, 24, b"")),
        exit: None,
        status: Some(crate::terminal::ProgramStatus {
            state: crate::terminal::State::Working,
            app: Some("claude-code".to_owned()),
            kind: None,
            title: None,
            message: None,
            progress: None,
            subtasks: 0,
            job: None,
        }),
        typed: 0,
    };
    assert_eq!(handover.may_write(&now), Some(deliver::Why::Working));
}

#[test]
fn old_running_observation_before_enter_is_not_stamped_after_enter() {
    let now = Instant::now();
    let idle = idle_claude();
    let running = TabState {
        status: Status::Running,
        ..idle
    };
    let mut q = MsgQueue::default();
    q.enqueue(sample(1, "tab-old-run", Some(1), "one")).unwrap();
    q.enqueue(sample(2, "tab-old-run", Some(1), "two")).unwrap();
    let _ = start_next(&mut q, "tab-old-run", idle, now).unwrap();
    let handover = deliver::Handover::new_normal(crate::turn_over::TurnMarks::new());
    q.tabs.get_mut("tab-old-run").unwrap().active_handover = Some(Arc::clone(&handover));

    // Suppose `running` was observed BEFORE Enter was stamped.
    std::thread::sleep(Duration::from_millis(2));
    handover.note_before_enter();
    let enter_ns = handover.enter_sent_ns();
    assert!(enter_ns > 0);

    // Passing that stale `running` state to `apply_event` must NOT stamp it with
    // a fresh post-Enter `now_ns()`.
    q.apply_event(
        "tab-old-run",
        StepEvent::Delivered {
            msg_id: 1,
            delivered: true,
            retryable: false,
            unclear: false,
            reason: None,
            to_session_id: Some(10),
            reply_json: serde_json::json!({ "status": "delivered" }),
        },
        running,
        now,
    );
    assert!(
        matches!(
            q.tabs.get("tab-old-run").unwrap().phase,
            Phase::AwaitStart { .. }
        ),
        "stale Running look taken before Enter must not skip AwaitStart; got {:?}",
        q.tabs.get("tab-old-run").unwrap().phase
    );
}
