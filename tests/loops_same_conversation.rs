//! Batch 1 TDD RED tests for same-conversation tab loops (#398 / #507).
//!
//! Uses isolated fake homes (`tests/support/home.rs`), a controllable fake
//! clock, fake observations, and temporary directories. No real waiting, no
//! external commands, no live tabs, and no real schedules.

#[path = "support/home.rs"]
mod home;

use rusterm::loops::{
    format_safe_log_line, parse_interval_ms, AgentStatus, AttemptOutcome, AttemptSource, BoxState,
    CallerContext, EnterConfirm, FileLoopStore, GateDecision, JobIdentity, LoopBinding, LoopEdit,
    LoopEngine, LoopError, LoopSnapshot, LoopStore, NewLoopSpec, PreEnterObservation,
    QuestionState, SnapshotLoadResult, TabObservation, UnknownResolution, MAX_LOOPS_PER_TAB,
    MAX_PROMPT_BYTES, MIN_INTERVAL_MS,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rusterm-loops-red-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create isolated temp dir");
        Self(path)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// In-memory store recording every persisted snapshot for write-ahead and
/// restart-recovery verification.
#[derive(Default)]
struct RecordingStore {
    snapshots: Mutex<Vec<LoopSnapshot>>,
}

impl RecordingStore {
    fn save_count(&self) -> usize {
        self.snapshots.lock().expect("lock snapshots").len()
    }

    fn last_saved(&self) -> Option<LoopSnapshot> {
        self.snapshots
            .lock()
            .expect("lock snapshots")
            .last()
            .cloned()
    }
}

impl LoopStore for RecordingStore {
    fn save(&self, snapshot: &LoopSnapshot) -> Result<(), LoopError> {
        self.snapshots
            .lock()
            .expect("lock snapshots")
            .push(snapshot.clone());
        Ok(())
    }

    fn load(&self) -> Result<SnapshotLoadResult, LoopError> {
        let snapshot = self.last_saved().unwrap_or_else(|| LoopSnapshot {
            version: 2,
            ..LoopSnapshot::default()
        });
        Ok(SnapshotLoadResult {
            snapshot,
            corrupt_backup: None,
            warning: None,
        })
    }
}

struct FailingStore;

impl LoopStore for FailingStore {
    fn save(&self, _snapshot: &LoopSnapshot) -> Result<(), LoopError> {
        Err(LoopError::StoreFailed("injected disk failure".into()))
    }

    fn load(&self) -> Result<SnapshotLoadResult, LoopError> {
        Err(LoopError::StoreFailed("injected disk failure".into()))
    }
}

fn caller() -> CallerContext {
    CallerContext {
        channel: "rusterm-test".into(),
        profile: "default".into(),
        verified: true,
    }
}

fn job(job_id: u32, generation: u64) -> JobIdentity {
    JobIdentity { job_id, generation }
}

fn binding(tab_id: &str, conv: &str) -> LoopBinding {
    LoopBinding {
        channel: "rusterm-test".into(),
        profile: "default".into(),
        tab_id: tab_id.into(),
        conversation_id: conv.into(),
    }
}

fn spec(tab_id: &str, conv: &str, label: &str, prompt: &str, interval_ms: u64) -> NewLoopSpec {
    NewLoopSpec {
        binding: binding(tab_id, conv),
        label: label.into(),
        prompt: prompt.into(),
        interval_ms,
    }
}

fn ready_obs(tab_id: &str, conv: &str, live: JobIdentity) -> TabObservation {
    TabObservation {
        channel: "rusterm-test".into(),
        profile: "default".into(),
        tab_id: tab_id.into(),
        numeric_session_id: 7,
        conversation_id: Some(conv.into()),
        live_job: Some(live),
        tab_started: true,
        trusted_foreground_agent: true,
        status: Some(AgentStatus::Done),
        any_working_or_blocked: false,
        status_from_ack: false,
        bracketed_paste: true,
        box_state: BoxState::Empty,
        question: QuestionState::None,
        previous_turn_completed: true,
        report_seq: 1,
        last_human_key_age_ms: Some(1_000),
        daemon_supports_gate: true,
    }
}

fn pre_enter_ok(tab_id: &str, conv: &str, live: JobIdentity) -> PreEnterObservation {
    PreEnterObservation {
        channel: "rusterm-test".into(),
        profile: "default".into(),
        tab_id: tab_id.into(),
        conversation_id: Some(conv.into()),
        live_job: Some(live),
        pasted_text_matches_verbatim: true,
        new_prompt_or_menu_or_shell: false,
    }
}

#[test]
fn rejects_interval_under_one_minute_and_invalid_units() {
    assert_eq!(parse_interval_ms("1m"), Ok(MIN_INTERVAL_MS));
    assert_eq!(parse_interval_ms("2h"), Ok(2 * 60 * 60_000));
    assert_eq!(parse_interval_ms("1d"), Ok(24 * 60 * 60_000));
    assert_eq!(parse_interval_ms("30s"), Err(LoopError::InvalidInterval));
    assert_eq!(parse_interval_ms("0m"), Err(LoopError::InvalidInterval));

    let mut engine = LoopEngine::new();
    let res = engine.add(
        &caller(),
        spec("tab-1", "conv-1", "too-fast", "hi", 59_999),
        0,
    );
    assert_eq!(res, Err(LoopError::InvalidInterval));
}

#[test]
fn enforces_twenty_loops_per_tab_and_prompt_size_and_control_chars() {
    let mut engine = LoopEngine::new();
    for i in 0..MAX_LOOPS_PER_TAB {
        let added = engine.add(
            &caller(),
            spec(
                "tab-1",
                "conv-1",
                &format!("loop-{i}"),
                "ok",
                MIN_INTERVAL_MS,
            ),
            0,
        );
        assert!(added.is_ok(), "loop {i} should be allowed");
    }
    assert_eq!(
        engine.add(
            &caller(),
            spec("tab-1", "conv-1", "loop-20", "ok", MIN_INTERVAL_MS),
            0
        ),
        Err(LoopError::TooManyLoopsOnTab)
    );

    let big = "a".repeat(MAX_PROMPT_BYTES + 1);
    assert_eq!(
        engine.add(
            &caller(),
            spec("tab-2", "conv-2", "big", &big, MIN_INTERVAL_MS),
            0
        ),
        Err(LoopError::PromptTooLarge)
    );

    for bad in ["\x1b]7501;done\x07", "hello\u{202e}world", "nul\0byte"] {
        assert_eq!(
            engine.add(
                &caller(),
                spec("tab-2", "conv-2", "bad", bad, MIN_INTERVAL_MS),
                0
            ),
            Err(LoopError::UnsafeControlChar)
        );
    }
}

#[test]
fn caller_and_profile_verification_rejects_spoofed_identity() {
    let mut engine = LoopEngine::new();
    let unverified = CallerContext {
        channel: "rusterm-test".into(),
        profile: "default".into(),
        verified: false,
    };
    assert_eq!(
        engine.add(
            &unverified,
            spec("tab-1", "conv-1", "l", "hi", MIN_INTERVAL_MS),
            0
        ),
        Err(LoopError::UnauthorizedCaller)
    );

    let other_profile = CallerContext {
        channel: "rusterm-test".into(),
        profile: "work".into(),
        verified: true,
    };
    assert_eq!(
        engine.add(
            &other_profile,
            spec("tab-1", "conv-1", "l", "hi", MIN_INTERVAL_MS),
            0
        ),
        Err(LoopError::UnauthorizedCaller)
    );
}

#[test]
fn missed_multiple_cycles_coalesce_to_one_and_pause_resume_clears_pending() {
    let mut engine = LoopEngine::new();
    let rec = engine
        .add(
            &caller(),
            spec("tab-1", "conv-1", "l1", "check", 60_000),
            1_000,
        )
        .expect("add loop");

    let mut busy = ready_obs("tab-1", "conv-1", job(42, 1));
    busy.status = Some(AgentStatus::Working);

    // Miss 3 intervals (61_000, 121_000, 181_000).
    let _ = engine.on_tick(181_000, &busy).expect("tick");
    let after_miss = engine.get(&rec.id).expect("loop exists");
    assert_eq!(after_miss.missed_count, 3);
    assert_eq!(after_miss.orig_due_ms, Some(61_000));

    // Unblocking emits exactly ONE allow decision.
    let decisions = engine
        .on_tick(182_000, &ready_obs("tab-1", "conv-1", job(42, 1)))
        .expect("unblock");
    assert_eq!(decisions.len(), 1);
    assert!(matches!(
        decisions[0].1,
        GateDecision::Allow { live_job } if live_job == job(42, 1)
    ));

    // Pause clears pending; resume schedules next full interval with no retroactive send.
    let _ = engine.on_tick(360_000, &busy).expect("miss again");
    engine.pause(&rec.id).expect("pause");
    let paused = engine.get(&rec.id).expect("paused record");
    assert_eq!(paused.missed_count, 0);
    assert_eq!(paused.orig_due_ms, None);

    engine.resume(&rec.id, 400_000).expect("resume");
    let resumed = engine.get(&rec.id).expect("resumed record");
    assert_eq!(resumed.next_due_ms, 460_000);
    assert!(engine
        .on_tick(400_000, &ready_obs("tab-1", "conv-1", job(42, 1)))
        .expect("no retroactive")
        .is_empty());
}

#[test]
fn global_pause_preserves_individual_pause() {
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-2", "conv-2", "b", "two", 60_000), 0)
        .expect("add b");

    engine.pause(&b.id).expect("pause b individually");
    engine.pause_all().expect("pause all");
    assert!(engine.get(&a.id).expect("a").paused_by_global);
    assert!(engine.get(&b.id).expect("b").paused_individual);

    engine.resume_all(120_000).expect("resume all");
    assert!(!engine.get(&a.id).expect("a").paused_by_global);
    assert!(engine.get(&b.id).expect("b").paused_individual);
    assert_eq!(engine.get(&a.id).expect("a").next_due_ms, 180_000);
}

#[test]
fn allows_only_trusted_foreground_raw_done_or_trusted_idle_without_10m_hold() {
    let mut engine = LoopEngine::new();
    let rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
        .expect("add");

    // Recent human key (1s ago) does NOT block general loops.
    let ok_done = ready_obs("tab-1", "conv-1", job(10, 1));
    assert_eq!(
        engine.evaluate_gate(&rec.id, &ok_done),
        Ok(GateDecision::Allow {
            live_job: job(10, 1)
        })
    );

    let mut ok_idle = ok_done.clone();
    ok_idle.status = Some(AgentStatus::Idle);
    assert_eq!(
        engine.evaluate_gate(&rec.id, &ok_idle),
        Ok(GateDecision::Allow {
            live_job: job(10, 1)
        })
    );

    // Rejects Error, None, post-ack Idle, untrusted foreground, and masked Working/Blocked.
    let mut err_obs = ok_done.clone();
    err_obs.status = Some(AgentStatus::Error);
    assert!(matches!(
        engine.evaluate_gate(&rec.id, &err_obs),
        Ok(GateDecision::Wait { .. })
    ));

    let mut none_obs = ok_done.clone();
    none_obs.status = None;
    assert!(matches!(
        engine.evaluate_gate(&rec.id, &none_obs),
        Ok(GateDecision::Wait { .. })
    ));

    let mut ack_idle = ok_done.clone();
    ack_idle.status = Some(AgentStatus::Idle);
    ack_idle.status_from_ack = true;
    assert!(matches!(
        engine.evaluate_gate(&rec.id, &ack_idle),
        Ok(GateDecision::Wait { .. })
    ));

    let mut masked_done = ok_done.clone();
    masked_done.any_working_or_blocked = true;
    assert!(matches!(
        engine.evaluate_gate(&rec.id, &masked_done),
        Ok(GateDecision::Wait { .. })
    ));

    let mut untrusted = ok_done;
    untrusted.trusted_foreground_agent = false;
    assert!(matches!(
        engine.evaluate_gate(&rec.id, &untrusted),
        Ok(GateDecision::Wait { .. })
    ));
}

#[test]
fn blocks_on_busy_question_routed_menu_whitespace_draft_unknown_shell_and_not_started() {
    let mut engine = LoopEngine::new();
    let rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
        .expect("add");
    let base = ready_obs("tab-1", "conv-1", job(11, 1));

    let mut cases: Vec<TabObservation> = Vec::new();
    let mut working = base.clone();
    working.status = Some(AgentStatus::Working);
    cases.push(working);

    let mut blocked = base.clone();
    blocked.status = Some(AgentStatus::Blocked);
    cases.push(blocked);

    for q in [
        QuestionState::OpenHere,
        QuestionState::RoutedToConsole,
        QuestionState::Folded,
        QuestionState::Unverifiable,
    ] {
        let mut o = base.clone();
        o.question = q;
        cases.push(o);
    }

    for bx in [
        BoxState::Draft("draft".into()),
        BoxState::Draft("   ".into()),
        BoxState::Draft("\t\n".into()),
        BoxState::HalfLine,
        BoxState::Menu,
        BoxState::ShellMode,
        BoxState::Unknown,
    ] {
        let mut o = base.clone();
        o.box_state = bx;
        cases.push(o);
    }

    let mut not_started = base.clone();
    not_started.tab_started = false;
    cases.push(not_started);

    let mut old_daemon = base;
    old_daemon.daemon_supports_gate = false;
    cases.push(old_daemon);

    for obs in &cases {
        assert!(
            matches!(
                engine.evaluate_gate(&rec.id, obs),
                Ok(GateDecision::Wait { .. })
            ),
            "expected Wait for {obs:?}"
        );
    }
}

#[test]
fn restart_same_conversation_waits_for_new_job_and_conv_change_stops() {
    let mut engine = LoopEngine::new();
    let rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
        .expect("add");

    // Same conversation with new job (job 99 gen 2) and no status yet -> WAIT.
    let mut after_restart = ready_obs("tab-1", "conv-1", job(99, 2));
    after_restart.status = None;
    assert!(matches!(
        engine.evaluate_gate(&rec.id, &after_restart),
        Ok(GateDecision::Wait { .. })
    ));

    // Once new foreground job reports real Done -> ALLOW.
    after_restart.status = Some(AgentStatus::Done);
    assert_eq!(
        engine.evaluate_gate(&rec.id, &after_restart),
        Ok(GateDecision::Allow {
            live_job: job(99, 2)
        })
    );

    // Conversation changed -> STOP.
    let switched = ready_obs("tab-1", "conv-OTHER", job(99, 2));
    assert!(matches!(
        engine.evaluate_gate(&rec.id, &switched),
        Ok(GateDecision::Stop { .. })
    ));

    // Reused numeric session_id on a different tab_id -> STOP.
    let mut reused_num = ready_obs("tab-DIFFERENT", "conv-1", job(99, 2));
    reused_num.numeric_session_id = 7;
    assert!(matches!(
        engine.evaluate_gate(&rec.id, &reused_num),
        Ok(GateDecision::Stop { .. })
    ));
}

#[test]
fn run_now_cannot_bypass_individual_pause_global_pause_unknown_or_changed_binding() {
    let mut engine = LoopEngine::new();
    let rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
        .expect("add");

    // Individual pause blocks Run Now.
    engine.pause(&rec.id).expect("pause");
    assert_eq!(
        engine.run_now(
            &caller(),
            &rec.id,
            &ready_obs("tab-1", "conv-1", job(5, 1)),
            10_000
        ),
        Err(LoopError::Paused)
    );

    // Global pause blocks Run Now.
    engine.resume(&rec.id, 10_000).expect("resume");
    engine.pause_all().expect("pause all");
    assert_eq!(
        engine.run_now(
            &caller(),
            &rec.id,
            &ready_obs("tab-1", "conv-1", job(5, 1)),
            10_500
        ),
        Err(LoopError::Paused)
    );

    // Changed binding stops Run Now and leaves the loop paused.
    engine.resume_all(11_000).expect("resume all");
    let wrong_conv = ready_obs("tab-1", "conv-2", job(5, 1));
    assert!(matches!(
        engine.run_now(&caller(), &rec.id, &wrong_conv, 12_000),
        Ok(GateDecision::Stop { .. }) | Err(LoopError::BindingChanged)
    ));
    assert!(
        engine
            .get(&rec.id)
            .expect("stopped record")
            .paused_individual
    );

    // Separate fixture: pending review (unknown_after_crash) blocks Run Now.
    let mut pending_engine = LoopEngine::new();
    let pending_store = RecordingStore::default();
    let p_rec = pending_engine
        .add(&caller(), spec("tab-9", "conv-9", "lp", "ping", 60_000), 0)
        .expect("add pending fixture");
    let ticket = pending_engine
        .begin_delivery(
            &p_rec.id,
            AttemptSource::Manual,
            &ready_obs("tab-9", "conv-9", job(5, 1)),
            13_000,
            &pending_store,
        )
        .expect("begin");
    assert_eq!(pending_store.save_count(), 1);
    let mut bad_pre = pre_enter_ok("tab-9", "conv-9", job(5, 1));
    bad_pre.pasted_text_matches_verbatim = false;
    let _ = pending_engine
        .finish_delivery_with_confirm(
            ticket,
            &bad_pre,
            true,
            Vec::new(),
            13_100,
            &pending_store,
            || EnterConfirm::Confirmed,
        )
        .expect("finish");
    assert_eq!(
        pending_engine.run_now(
            &caller(),
            &p_rec.id,
            &ready_obs("tab-9", "conv-9", job(5, 1)),
            14_000
        ),
        Err(LoopError::PendingReview)
    );
}

#[test]
fn ticket_based_two_phase_guards_reuse_gen_change_paste_err_prompt_and_final_save_fail() {
    let mut engine = LoopEngine::new();
    let store = RecordingStore::default();
    let rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
        .expect("add");

    // 1. Normal single Enter delivery persists unique InFlight before minting ticket.
    let ok_ticket = engine
        .begin_delivery(
            &rec.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-1", "conv-1", job(100, 1)),
            60_000,
            &store,
        )
        .expect("begin ok");
    assert_eq!(store.save_count(), 1);
    let persisted_in_flight = store.last_saved().expect("saved snapshot");
    let persisted_attempt = persisted_in_flight.records[0]
        .attempts
        .last()
        .expect("persisted in-flight attempt");
    assert_eq!(persisted_attempt.attempt_id, ok_ticket.attempt_id());
    assert_eq!(persisted_attempt.outcome, AttemptOutcome::InFlight);

    let dup_ticket = ok_ticket.clone();
    let ok_out = engine
        .finish_delivery_with_confirm(
            ok_ticket,
            &pre_enter_ok("tab-1", "conv-1", job(100, 1)),
            true,
            b"ok-keys".to_vec(),
            60_100,
            &store,
            || EnterConfirm::Confirmed,
        )
        .expect("finish ok");
    assert!(ok_out.sent_enter);
    assert_eq!(ok_out.attempt.outcome, AttemptOutcome::Delivered);
    assert_eq!(ok_out.returned_human_keys, b"ok-keys".to_vec());

    // 2. Duplicate/consumed ticket is rejected.
    assert_eq!(
        engine.finish_delivery_with_confirm(
            dup_ticket,
            &pre_enter_ok("tab-1", "conv-1", job(100, 1)),
            true,
            Vec::new(),
            60_200,
            &store,
            || EnterConfirm::Confirmed,
        ),
        Err(LoopError::InvalidTicket)
    );

    // 3. Same job_id with different generation mid-delivery -> UnknownAfterCrash.
    // Previous finish was at 60_100 (report_seq=1), so next_due_ms is 120_100
    // and reusing report_seq=1 must remain blocked until a newer Working -> Done arrives.
    assert!(matches!(
        engine.evaluate_gate(&rec.id, &ready_obs("tab-1", "conv-1", job(100, 1))),
        Ok(GateDecision::Wait { .. })
    ));
    let mut working_2 = ready_obs("tab-1", "conv-1", job(100, 1));
    working_2.status = Some(AgentStatus::Working);
    working_2.report_seq = 2;
    assert!(matches!(
        engine.evaluate_gate(&rec.id, &working_2),
        Ok(GateDecision::Wait { .. })
    ));
    let mut done_3 = ready_obs("tab-1", "conv-1", job(100, 1));
    done_3.report_seq = 3;
    let t_gen = engine
        .begin_delivery(&rec.id, AttemptSource::Scheduled, &done_3, 120_100, &store)
        .expect("begin gen");
    let gen_out = engine
        .finish_delivery_with_confirm(
            t_gen,
            &pre_enter_ok("tab-1", "conv-1", job(100, 2)),
            true,
            b"held".to_vec(),
            120_200,
            &store,
            || EnterConfirm::Confirmed,
        )
        .expect("finish gen");
    assert!(!gen_out.sent_enter);
    assert!(!gen_out.cleared_input);
    assert_eq!(gen_out.attempt.outcome, AttemptOutcome::UnknownAfterCrash);
    assert_eq!(gen_out.returned_human_keys, b"held".to_vec());
    engine
        .resolve_unknown(&rec.id, UnknownResolution::MarkNotSent, 121_000)
        .expect("resolve");

    // 4. Target changed mid-delivery -> UnknownAfterCrash.
    let t_tgt = engine
        .begin_delivery(
            &rec.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-1", "conv-1", job(100, 2)),
            181_000,
            &store,
        )
        .expect("begin tgt");
    let tgt_out = engine
        .finish_delivery_with_confirm(
            t_tgt,
            &pre_enter_ok("tab-OTHER", "conv-1", job(100, 2)),
            true,
            b"t-keys".to_vec(),
            181_100,
            &store,
            || EnterConfirm::Confirmed,
        )
        .expect("finish tgt");
    assert!(!tgt_out.sent_enter);
    assert_eq!(tgt_out.attempt.outcome, AttemptOutcome::UnknownAfterCrash);
    assert_eq!(tgt_out.returned_human_keys, b"t-keys".to_vec());
    engine
        .resolve_unknown(&rec.id, UnknownResolution::MarkNotSent, 182_000)
        .expect("resolve");

    // 5. New prompt/menu/shell before Enter -> UnknownAfterCrash.
    let t_new = engine
        .begin_delivery(
            &rec.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-1", "conv-1", job(100, 2)),
            242_000,
            &store,
        )
        .expect("begin new");
    let mut prompt_pre = pre_enter_ok("tab-1", "conv-1", job(100, 2));
    prompt_pre.new_prompt_or_menu_or_shell = true;
    let prompt_out = engine
        .finish_delivery_with_confirm(
            t_new,
            &prompt_pre,
            true,
            b"p-keys".to_vec(),
            242_100,
            &store,
            || EnterConfirm::Confirmed,
        )
        .expect("finish prompt");
    assert!(!prompt_out.sent_enter);
    assert_eq!(
        prompt_out.attempt.outcome,
        AttemptOutcome::UnknownAfterCrash
    );
    assert_eq!(prompt_out.returned_human_keys, b"p-keys".to_vec());
    engine
        .resolve_unknown(&rec.id, UnknownResolution::MarkNotSent, 243_000)
        .expect("resolve");

    // 6. Paste error -> UnknownAfterCrash and returns human keys.
    let t_paste = engine
        .begin_delivery(
            &rec.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-1", "conv-1", job(100, 2)),
            303_000,
            &store,
        )
        .expect("begin paste");
    let paste_out = engine
        .finish_delivery_with_confirm(
            t_paste,
            &pre_enter_ok("tab-1", "conv-1", job(100, 2)),
            false,
            b"e-keys".to_vec(),
            303_100,
            &store,
            || EnterConfirm::Confirmed,
        )
        .expect("finish paste");
    assert!(!paste_out.sent_enter);
    assert_eq!(paste_out.attempt.outcome, AttemptOutcome::UnknownAfterCrash);
    assert_eq!(paste_out.returned_human_keys, b"e-keys".to_vec());
    engine
        .resolve_unknown(&rec.id, UnknownResolution::MarkNotSent, 304_000)
        .expect("resolve");

    // 7. Final save failure -> enters pending_review hold and returns human keys.
    let t_save = engine
        .begin_delivery(
            &rec.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-1", "conv-1", job(100, 2)),
            364_000,
            &store,
        )
        .expect("begin save");
    let save_out = engine
        .finish_delivery_with_confirm(
            t_save,
            &pre_enter_ok("tab-1", "conv-1", job(100, 2)),
            true,
            b"s-keys".to_vec(),
            364_100,
            &FailingStore,
            || EnterConfirm::Confirmed,
        )
        .expect("finish save fail enters hold");
    assert_eq!(save_out.attempt.outcome, AttemptOutcome::UnknownAfterCrash);
    assert_eq!(save_out.returned_human_keys, b"s-keys".to_vec());
    assert!(engine.get(&rec.id).expect("record").pending_review);
}

#[test]
fn same_tab_serializes_two_due_loops_isolates_other_tab_and_avoids_busy_loop() {
    let mut engine = LoopEngine::new();
    let store = RecordingStore::default();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");
    let c = engine
        .add(&caller(), spec("tab-2", "conv-2", "c", "three", 60_000), 0)
        .expect("add c");

    // Previous turn not completed -> both wait (non-empty check avoids vacuous .all()).
    let mut not_finished = ready_obs("tab-1", "conv-1", job(5, 1));
    not_finished.previous_turn_completed = false;
    let wait_res = engine.on_tick(60_000, &not_finished).expect("tick");
    assert_eq!(wait_res.len(), 2);
    assert!(wait_res
        .iter()
        .all(|(_, d)| matches!(d, GateDecision::Wait { .. })));

    // tab-2's loop (c) is due and unobserved, so global wake must still fire at 60_000.
    assert_eq!(engine.next_wake_ms(60_000), Some(60_000));

    // Observe tab-2 as incomplete: only c is returned and waits.
    let mut tab2_not_finished = ready_obs("tab-2", "conv-2", job(9, 1));
    tab2_not_finished.previous_turn_completed = false;
    let tab2_wait = engine
        .on_tick(60_000, &tab2_not_finished)
        .expect("tick tab-2");
    assert_eq!(tab2_wait.len(), 1);
    assert_eq!(tab2_wait[0].0, c.id);
    assert!(matches!(tab2_wait[0].1, GateDecision::Wait { .. }));

    // Overdue but blocked must not schedule a tight spin wake at `now`.
    assert!(engine.next_wake_ms(60_000).is_none_or(|wake| wake > 60_000));

    // When ready, ONLY ONE due loop on tab-1 is allowed.
    let one_res = engine
        .on_tick(60_000, &ready_obs("tab-1", "conv-1", job(5, 1)))
        .expect("tick ready");
    let allowed = one_res
        .iter()
        .filter(|(_, d)| matches!(d, GateDecision::Allow { .. }))
        .count();
    assert_eq!(allowed, 1);

    // Complete first delivery on tab-1: Enter once, next_due advances to now + interval.
    let t_a = engine
        .begin_delivery(
            &a.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-1", "conv-1", job(5, 1)),
            60_000,
            &store,
        )
        .expect("begin a");
    let out_a = engine
        .finish_delivery_with_confirm(
            t_a,
            &pre_enter_ok("tab-1", "conv-1", job(5, 1)),
            true,
            Vec::new(),
            60_100,
            &store,
            || EnterConfirm::Confirmed,
        )
        .expect("finish a");
    assert!(out_a.sent_enter);
    assert_eq!(out_a.attempt.outcome, AttemptOutcome::Delivered);
    assert_eq!(engine.get(&a.id).expect("a").next_due_ms, 120_100);

    // Persisted final snapshot records attempt_id, next_due, and cleared pending state.
    let saved_after_a = store.last_saved().expect("saved snapshot after finish");
    let saved_a = saved_after_a
        .records
        .iter()
        .find(|r| r.id == a.id)
        .expect("saved loop a");
    assert_eq!(saved_a.next_due_ms, 120_100);
    assert_eq!(saved_a.missed_count, 0);
    assert_eq!(saved_a.orig_due_ms, None);
    assert_eq!(saved_a.waiting_reason, None);
    let saved_attempt = saved_a.attempts.last().expect("saved attempt for a");
    assert_eq!(saved_attempt.attempt_id, out_a.attempt.attempt_id);
    assert_eq!(saved_attempt.outcome, AttemptOutcome::Delivered);

    // Stale Done without new turn completion MUST NOT release second loop (b).
    let mut stale_done = ready_obs("tab-1", "conv-1", job(5, 1));
    stale_done.previous_turn_completed = false;
    assert!(matches!(
        engine.evaluate_gate(&b.id, &stale_done),
        Ok(GateDecision::Wait { .. })
    ));

    // Reusing the exact same Done (report_seq=1) even with previous_turn_completed=true
    // MUST remain blocked until a newer Working -> Done arrives on the same job.
    assert!(matches!(
        engine.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1))),
        Ok(GateDecision::Wait { .. })
    ));
    let mut working_after_a = ready_obs("tab-1", "conv-1", job(5, 1));
    working_after_a.status = Some(AgentStatus::Working);
    working_after_a.report_seq = 2;
    assert!(matches!(
        engine.evaluate_gate(&b.id, &working_after_a),
        Ok(GateDecision::Wait { .. })
    ));

    // After new work/completion report arrives, second loop (b) may proceed.
    let mut done_after_a = ready_obs("tab-1", "conv-1", job(5, 1));
    done_after_a.report_seq = 3;
    assert_eq!(
        engine.evaluate_gate(&b.id, &done_after_a),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        })
    );

    // Different tab (tab-2) is completely unaffected by tab-1's barrier and
    // can be scheduled independently without altering tab-1 state.
    let tab2_ready = engine
        .on_tick(60_000, &ready_obs("tab-2", "conv-2", job(9, 1)))
        .expect("tick tab-2 ready");
    assert_eq!(tab2_ready.len(), 1);
    assert_eq!(tab2_ready[0].0, c.id);
    assert!(matches!(
        tab2_ready[0].1,
        GateDecision::Allow { live_job } if live_job == job(9, 1)
    ));
    assert_eq!(engine.get(&a.id).expect("a unchanged").next_due_ms, 120_100);
    assert_eq!(
        engine.evaluate_gate(&c.id, &ready_obs("tab-2", "conv-2", job(9, 1))),
        Ok(GateDecision::Allow {
            live_job: job(9, 1)
        })
    );
}

#[test]
fn edit_remove_restore_resolve_unknown_and_safe_log_line() {
    let mut engine = LoopEngine::new();
    let store = RecordingStore::default();
    let rec = engine
        .add(
            &caller(),
            spec("tab-1", "conv-1", "l1", "secret-prompt", 60_000),
            0,
        )
        .expect("add");

    let ticket = engine
        .begin_delivery(
            &rec.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-1", "conv-1", job(10, 1)),
            60_000,
            &store,
        )
        .expect("begin");
    let mut bad_pre = pre_enter_ok("tab-1", "conv-1", job(10, 1));
    bad_pre.pasted_text_matches_verbatim = false;
    let outcome = engine
        .finish_delivery_with_confirm(ticket, &bad_pre, true, Vec::new(), 60_100, &store, || {
            EnterConfirm::Confirmed
        })
        .expect("outcome");
    assert_eq!(outcome.attempt.outcome, AttemptOutcome::UnknownAfterCrash);

    // Edit must NOT clear pending_review.
    let edited = engine
        .edit(
            &caller(),
            &rec.id,
            LoopEdit {
                label: Some("renamed".into()),
                prompt: Some("updated".into()),
                interval_ms: Some(120_000),
            },
            70_000,
        )
        .expect("edit");
    assert!(edited.pending_review);

    // Safe log line includes loop_id, outcome, and reason, and NEVER leaks prompt body.
    let line = format_safe_log_line(&edited, &outcome.attempt);
    assert!(line.contains(&edited.id));
    assert!(line.contains("unknown_after_crash"));
    assert!(line.contains(&outcome.attempt.reason));
    assert!(!line.contains("secret-prompt"));
    assert!(!line.contains("updated"));

    // Remove + restore keeps paused and preserves pending_review.
    let removed = engine.remove(&rec.id).expect("remove");
    engine.restore(removed, 80_000).expect("restore");
    let restored = engine.get(&rec.id).expect("restored");
    assert!(restored.paused_individual);
    assert!(restored.pending_review);

    // Resolve unknown clears hold and schedules next interval.
    engine
        .resolve_unknown(&rec.id, UnknownResolution::MarkNotSent, 90_000)
        .expect("resolve");
    let resolved = engine.get(&rec.id).expect("resolved");
    assert!(!resolved.pending_review);
    assert_eq!(resolved.next_due_ms, 210_000);
}

#[test]
fn recover_after_restart_converts_in_flight_to_unknown_and_blocks_resend() {
    let mut engine = LoopEngine::new();
    let store = RecordingStore::default();
    let rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
        .expect("add");
    let ticket = engine
        .begin_delivery(
            &rec.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-1", "conv-1", job(10, 1)),
            60_000,
            &store,
        )
        .expect("begin in-flight");
    assert_eq!(store.save_count(), 1);

    // Reload strictly from what the store actually persisted (NOT engine.list()).
    let loaded = store.load().expect("load persisted snapshot");
    assert_eq!(
        loaded.snapshot.records[0]
            .attempts
            .last()
            .expect("in-flight")
            .attempt_id,
        ticket.attempt_id()
    );
    assert_eq!(
        loaded.snapshot.records[0]
            .attempts
            .last()
            .expect("in-flight")
            .outcome,
        AttemptOutcome::InFlight
    );

    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.snapshot)
        .expect("recover after restart");
    let recovered = restarted.get(&rec.id).expect("recovered record");
    assert!(recovered.pending_review);
    assert_eq!(
        recovered.attempts.last().expect("attempt").outcome,
        AttemptOutcome::UnknownAfterCrash
    );
    assert_eq!(
        restarted.run_now(
            &caller(),
            &rec.id,
            &ready_obs("tab-1", "conv-1", job(10, 1)),
            61_000
        ),
        Err(LoopError::PendingReview)
    );
}

#[test]
fn write_ahead_failure_aborts_and_file_store_round_trips_0600_and_preserves_corrupt_data() {
    let mut engine = LoopEngine::new();
    let rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
        .expect("add");

    let fail = engine.begin_delivery(
        &rec.id,
        AttemptSource::Scheduled,
        &ready_obs("tab-1", "conv-1", job(10, 1)),
        60_000,
        &FailingStore,
    );
    assert!(matches!(fail, Err(LoopError::StoreFailed(_))));

    let dir = TempDir::new("store");
    let path = dir.path().join("loops.json");
    let store = FileLoopStore::new(&path);
    store.save(&engine.snapshot()).expect("save");
    let mode = fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // Valid round-trip yields identical records.
    let round_trip = store.load().expect("round trip load");
    assert_eq!(round_trip.snapshot.records, engine.list());
    assert!(round_trip.corrupt_backup.is_none());

    // Corrupt file raw bytes are preserved verbatim in backup beside a fresh empty state.
    let raw_corrupt = "{not valid json\nkeep-me-intact";
    fs::write(&path, raw_corrupt).expect("corrupt");
    let loaded = store.load().expect("load recovers");
    assert!(loaded.snapshot.records.is_empty());
    let backup = loaded.corrupt_backup.expect("corrupt backup path");
    assert_eq!(
        fs::read_to_string(&backup).expect("read backup"),
        raw_corrupt
    );
    assert!(loaded.warning.is_some());
}

#[test]
fn closing_tab_ends_loops_and_reopen_restores_paused() {
    let mut engine = LoopEngine::new();
    let _rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
        .expect("add");

    let saved = engine.on_tab_closed("tab-1");
    assert_eq!(saved.len(), 1);
    assert!(engine.list().is_empty());

    engine.on_tab_reopened(saved).expect("reopen");
    let reopened = &engine.list()[0];
    assert!(reopened.paused_individual);
    assert_eq!(reopened.missed_count, 0);
    assert_eq!(reopened.orig_due_ms, None);
}
