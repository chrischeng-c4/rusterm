//! Batch 1 TDD RED tests for same-conversation tab loops (#398 / #507).
//!
//! Uses isolated fake homes (`tests/support/home.rs`), a controllable fake
//! clock, fake observations, and temporary directories. No real waiting, no
//! external commands, no live tabs, and no real schedules.

#[path = "support/home.rs"]
mod home;

use rusterm::loops::{
    format_safe_log_line, parse_interval_ms, AgentStatus, AttemptOutcome, AttemptSource, BoxState,
    CallerContext, FileLoopStore, GateDecision, LoadResult, LoopBinding, LoopEdit, LoopEngine,
    LoopError, LoopRecord, LoopStore, NewLoopSpec, PreEnterObservation, QuestionState,
    TabObservation, UnknownResolution, MAX_LOOPS_PER_TAB, MAX_PROMPT_BYTES, MIN_INTERVAL_MS,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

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

struct FailingStore;

impl LoopStore for FailingStore {
    fn save(&self, _records: &[LoopRecord]) -> Result<(), LoopError> {
        Err(LoopError::StoreFailed("injected disk failure".into()))
    }

    fn load(&self) -> Result<LoadResult, LoopError> {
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

fn ready_obs(tab_id: &str, conv: &str, job: u32) -> TabObservation {
    TabObservation {
        channel: "rusterm-test".into(),
        profile: "default".into(),
        tab_id: tab_id.into(),
        numeric_session_id: 7,
        conversation_id: Some(conv.into()),
        live_job: Some(job),
        tab_started: true,
        trusted_foreground_agent: true,
        status: Some(AgentStatus::Done),
        status_from_ack: false,
        bracketed_paste: true,
        box_state: BoxState::Empty,
        question: QuestionState::None,
        previous_turn_completed: true,
        last_human_key_age_ms: Some(1_000),
        daemon_supports_gate: true,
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

    let mut busy = ready_obs("tab-1", "conv-1", 42);
    busy.status = Some(AgentStatus::Working);

    // Miss 3 intervals (61_000, 121_000, 181_000).
    let _ = engine.on_tick(181_000, &busy).expect("tick");
    let after_miss = engine.get(&rec.id).expect("loop exists");
    assert_eq!(after_miss.missed_count, 3);
    assert_eq!(after_miss.orig_due_ms, Some(61_000));

    // Unblocking emits exactly ONE allow decision.
    let decisions = engine
        .on_tick(182_000, &ready_obs("tab-1", "conv-1", 42))
        .expect("unblock");
    assert_eq!(decisions.len(), 1);
    assert!(matches!(
        decisions[0].1,
        GateDecision::Allow { live_job: 42 }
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
        .on_tick(400_000, &ready_obs("tab-1", "conv-1", 42))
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
    let ok_done = ready_obs("tab-1", "conv-1", 10);
    assert_eq!(
        engine.evaluate_gate(&rec.id, &ok_done),
        Ok(GateDecision::Allow { live_job: 10 })
    );

    let mut ok_idle = ok_done.clone();
    ok_idle.status = Some(AgentStatus::Idle);
    assert_eq!(
        engine.evaluate_gate(&rec.id, &ok_idle),
        Ok(GateDecision::Allow { live_job: 10 })
    );

    // Rejects Error, None, post-ack Idle, and untrusted foreground agent.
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
    let base = ready_obs("tab-1", "conv-1", 11);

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

    // Same conversation with new job (job 99) and no status yet -> WAIT (do NOT stop).
    let mut after_restart = ready_obs("tab-1", "conv-1", 99);
    after_restart.status = None;
    assert!(matches!(
        engine.evaluate_gate(&rec.id, &after_restart),
        Ok(GateDecision::Wait { .. })
    ));

    // Once new foreground job reports real Done -> ALLOW.
    after_restart.status = Some(AgentStatus::Done);
    assert_eq!(
        engine.evaluate_gate(&rec.id, &after_restart),
        Ok(GateDecision::Allow { live_job: 99 })
    );

    // Conversation changed -> STOP.
    let switched = ready_obs("tab-1", "conv-OTHER", 99);
    assert!(matches!(
        engine.evaluate_gate(&rec.id, &switched),
        Ok(GateDecision::Stop { .. })
    ));

    // Reused numeric session_id on a different tab_id -> STOP.
    let mut reused_num = ready_obs("tab-DIFFERENT", "conv-1", 99);
    reused_num.numeric_session_id = 7;
    assert!(matches!(
        engine.evaluate_gate(&rec.id, &reused_num),
        Ok(GateDecision::Stop { .. })
    ));
}

#[test]
fn run_now_cannot_bypass_pause_unknown_or_changed_binding() {
    let mut engine = LoopEngine::new();
    let rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
        .expect("add");

    engine.pause(&rec.id).expect("pause");
    assert_eq!(
        engine.run_now(&caller(), &rec.id, &ready_obs("tab-1", "conv-1", 5), 10_000),
        Err(LoopError::Paused)
    );

    engine.resume(&rec.id, 10_000).expect("resume");
    let wrong_conv = ready_obs("tab-1", "conv-2", 5);
    assert!(matches!(
        engine.run_now(&caller(), &rec.id, &wrong_conv, 11_000),
        Ok(GateDecision::Stop { .. }) | Err(LoopError::BindingChanged)
    ));
}

#[test]
fn two_phase_process_swap_never_enters_clears_or_loses_human_keys() {
    let mut engine = LoopEngine::new();
    let rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
        .expect("add");

    let pre = PreEnterObservation {
        channel: "rusterm-test".into(),
        profile: "default".into(),
        tab_id: "tab-1".into(),
        conversation_id: Some("conv-1".into()),
        live_job: Some(200), // swapped from 100 mid-delivery
        pasted_text_matches_verbatim: true,
        new_prompt_or_menu_or_shell: false,
    };
    let outcome = engine
        .commit_two_phase_delivery(
            &rec.id,
            AttemptSource::Scheduled,
            100,
            &pre,
            b"human-keys".to_vec(),
            60_000,
        )
        .expect("returns outcome");

    assert!(!outcome.sent_enter);
    assert!(!outcome.cleared_input);
    assert_eq!(outcome.attempt.outcome, AttemptOutcome::UnknownAfterCrash);
    assert_eq!(outcome.returned_human_keys, b"human-keys".to_vec());
    assert!(engine.get(&rec.id).expect("record").pending_review);
}

#[test]
fn multiple_due_loops_wait_for_previous_turn_and_do_not_busy_loop() {
    let mut engine = LoopEngine::new();
    let _a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let _b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

    let mut not_finished = ready_obs("tab-1", "conv-1", 5);
    not_finished.previous_turn_completed = false;
    let res = engine.on_tick(60_000, &not_finished).expect("tick");
    assert!(res
        .iter()
        .all(|(_, d)| matches!(d, GateDecision::Wait { .. })));

    // Overdue but blocked must not schedule a tight spin wake at `now`.
    assert!(engine.next_wake_ms(60_000).is_none_or(|wake| wake > 60_000));
}

#[test]
fn edit_remove_restore_and_resolve_unknown_respect_safety_invariants() {
    let mut engine = LoopEngine::new();
    let rec = engine
        .add(
            &caller(),
            spec("tab-1", "conv-1", "l1", "secret-prompt", 60_000),
            0,
        )
        .expect("add");

    let pre = PreEnterObservation {
        channel: "rusterm-test".into(),
        profile: "default".into(),
        tab_id: "tab-1".into(),
        conversation_id: Some("conv-1".into()),
        live_job: Some(10),
        pasted_text_matches_verbatim: false,
        new_prompt_or_menu_or_shell: false,
    };
    let outcome = engine
        .commit_two_phase_delivery(
            &rec.id,
            AttemptSource::Scheduled,
            10,
            &pre,
            Vec::new(),
            60_000,
        )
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

    // Safe log line must NOT contain prompt body text.
    let line = format_safe_log_line(&edited, &outcome.attempt);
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
fn write_ahead_failure_aborts_and_file_store_enforces_0600_and_corrupt_backup() {
    let mut engine = LoopEngine::new();
    let rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
        .expect("add");

    let fail = engine.begin_in_flight(&rec.id, AttemptSource::Scheduled, 60_000, &FailingStore);
    assert!(matches!(fail, Err(LoopError::StoreFailed(_))));

    let dir = TempDir::new("store");
    let path = dir.path().join("loops.json");
    let store = FileLoopStore::new(&path);
    store.save(engine.list()).expect("save");
    let mode = fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // Corrupt file is preserved beside a fresh empty state.
    fs::write(&path, "{not valid json").expect("corrupt");
    let loaded = store.load().expect("load recovers");
    assert!(loaded.records.is_empty());
    assert!(loaded.corrupt_backup.is_some_and(|p| p.exists()));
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
