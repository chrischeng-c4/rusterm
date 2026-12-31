//! Security and lifecycle regression RED tests for same-conversation loops (#507).
//!
//! Uses only isolated temporary directories, fake clocks, and synthetic
//! observations. No live agents, real schedules, or external commands.

#[path = "support/home.rs"]
mod home;

use rusterm::loops::{
    parse_interval_ms, AgentStatus, AttemptOutcome, AttemptSource, BoxState, CallerContext,
    EnterConfirm, FileLoopStore, GateDecision, JobIdentity, LoopBinding, LoopEdit, LoopEngine,
    LoopError, LoopSnapshot, LoopStore, NewLoopSpec, PreEnterObservation, QuestionState,
    SnapshotLoadResult, TabObservation, UnknownResolution, MIN_INTERVAL_MS,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rusterm-loops-lifecycle-{tag}-{}-{seq}",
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

fn spec(tab_id: &str, conv: &str, label: &str, prompt: &str, interval_ms: u64) -> NewLoopSpec {
    NewLoopSpec {
        binding: LoopBinding {
            channel: "rusterm-test".into(),
            profile: "default".into(),
            tab_id: tab_id.into(),
            conversation_id: conv.into(),
        },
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
fn scheduled_begin_delivery_before_next_due_is_rejected() {
    let mut engine = LoopEngine::new();
    let store = RecordingStore::default();
    let rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
        .expect("add");

    // First delivery completes at 60_100, so next_due_ms is 120_100.
    let t1 = engine
        .begin_delivery(
            &rec.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-1", "conv-1", job(10, 1)),
            60_000,
            &store,
        )
        .expect("begin at 60_000");
    let out1 = engine
        .finish_delivery_with_confirm(
            t1,
            &pre_enter_ok("tab-1", "conv-1", job(10, 1)),
            true,
            Vec::new(),
            60_100,
            &store,
            || EnterConfirm::Confirmed,
        )
        .expect("finish at 60_100");
    assert!(out1.sent_enter);
    assert_eq!(engine.get(&rec.id).expect("rec").next_due_ms, 120_100);
    let saves_after_first = store.save_count();

    // Scheduled delivery at 120_000 (100ms early) must be rejected without saving InFlight.
    let early = engine.begin_delivery(
        &rec.id,
        AttemptSource::Scheduled,
        &ready_obs("tab-1", "conv-1", job(10, 1)),
        120_000,
        &store,
    );
    assert!(
        early.is_err(),
        "scheduled delivery at 120_000 before next_due_ms=120_100 must be rejected"
    );
    assert_eq!(store.save_count(), saves_after_first);
}

#[test]
fn stale_done_after_delivery_without_new_completion_blocks_second_loop() {
    let mut engine = LoopEngine::new();
    let store = RecordingStore::default();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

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

    let mut stale_done = ready_obs("tab-1", "conv-1", job(5, 1));
    stale_done.previous_turn_completed = false;
    assert!(matches!(
        engine.evaluate_gate(&b.id, &stale_done),
        Ok(GateDecision::Wait { .. })
    ));
}

#[test]
fn pause_and_pause_all_after_begin_block_enter_and_preserve_human_keys() {
    // Individual pause mid-flight.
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
        .expect("begin");
    engine.pause(&rec.id).expect("pause mid-flight");
    let out = engine
        .finish_delivery_with_confirm(
            ticket,
            &pre_enter_ok("tab-1", "conv-1", job(10, 1)),
            true,
            b"human-after-pause".to_vec(),
            60_100,
            &store,
            || EnterConfirm::Confirmed,
        )
        .expect("finish returns outcome with human keys");
    assert!(!out.sent_enter, "paused loop must never press Enter");
    assert!(!out.cleared_input);
    assert_eq!(out.returned_human_keys, b"human-after-pause".to_vec());
    assert_ne!(out.attempt.outcome, AttemptOutcome::Delivered);

    // Global pause_all mid-flight.
    let mut engine2 = LoopEngine::new();
    let store2 = RecordingStore::default();
    let rec2 = engine2
        .add(&caller(), spec("tab-2", "conv-2", "l2", "ping", 60_000), 0)
        .expect("add 2");

    let ticket2 = engine2
        .begin_delivery(
            &rec2.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-2", "conv-2", job(11, 1)),
            60_000,
            &store2,
        )
        .expect("begin 2");
    engine2.pause_all().expect("pause_all mid-flight");
    let out2 = engine2
        .finish_delivery_with_confirm(
            ticket2,
            &pre_enter_ok("tab-2", "conv-2", job(11, 1)),
            true,
            b"human-after-pause-all".to_vec(),
            60_100,
            &store2,
            || EnterConfirm::Confirmed,
        )
        .expect("finish 2 returns outcome with human keys");
    assert!(
        !out2.sent_enter,
        "globally paused loop must never press Enter"
    );
    assert!(!out2.cleared_input);
    assert_eq!(out2.returned_human_keys, b"human-after-pause-all".to_vec());
    assert_ne!(out2.attempt.outcome, AttemptOutcome::Delivered);
}

#[test]
fn edit_after_begin_blocks_enter_and_preserves_human_keys() {
    let mut engine = LoopEngine::new();
    let store = RecordingStore::default();
    let rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "old", 60_000), 0)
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
    engine
        .edit(
            &caller(),
            &rec.id,
            LoopEdit {
                label: None,
                prompt: Some("new-prompt".into()),
                interval_ms: None,
            },
            60_050,
        )
        .expect("edit mid-flight");

    let out = engine
        .finish_delivery_with_confirm(
            ticket,
            &pre_enter_ok("tab-1", "conv-1", job(10, 1)),
            true,
            b"human-after-edit".to_vec(),
            60_100,
            &store,
            || EnterConfirm::Confirmed,
        )
        .expect("finish returns outcome with human keys");
    assert!(
        !out.sent_enter,
        "edited loop must not press Enter for old ticket"
    );
    assert!(!out.cleared_input);
    assert_eq!(out.returned_human_keys, b"human-after-edit".to_vec());
    assert_ne!(out.attempt.outcome, AttemptOutcome::Delivered);
}

#[test]
fn remove_and_tab_close_reopen_after_begin_never_allow_enter() {
    // remove mid-flight.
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
        .expect("begin");
    let removed = engine.remove(&rec.id).expect("remove");
    engine.restore(removed, 60_050).expect("restore");
    let res = engine.finish_delivery_with_confirm(
        ticket,
        &pre_enter_ok("tab-1", "conv-1", job(10, 1)),
        true,
        b"human-after-remove".to_vec(),
        60_100,
        &store,
        || EnterConfirm::Confirmed,
    );
    match res {
        Ok(out) => {
            assert!(!out.sent_enter);
            assert_eq!(out.returned_human_keys, b"human-after-remove".to_vec());
        }
        Err(LoopError::InvalidTicket) => {}
        Err(other) => panic!("unexpected error after remove+restore: {other:?}"),
    }

    // on_tab_closed + on_tab_reopened mid-flight.
    let mut engine2 = LoopEngine::new();
    let store2 = RecordingStore::default();
    let rec2 = engine2
        .add(&caller(), spec("tab-2", "conv-2", "l2", "ping", 60_000), 0)
        .expect("add 2");
    let ticket2 = engine2
        .begin_delivery(
            &rec2.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-2", "conv-2", job(11, 1)),
            60_000,
            &store2,
        )
        .expect("begin 2");
    let closed = engine2.on_tab_closed("tab-2");
    engine2.on_tab_reopened(closed).expect("reopen");
    assert!(engine2.get(&rec2.id).expect("reopened").paused_individual);
    let res2 = engine2.finish_delivery_with_confirm(
        ticket2,
        &pre_enter_ok("tab-2", "conv-2", job(11, 1)),
        true,
        b"human-after-close".to_vec(),
        60_100,
        &store2,
        || EnterConfirm::Confirmed,
    );
    match res2 {
        Ok(out) => {
            assert!(!out.sent_enter);
            assert_eq!(out.returned_human_keys, b"human-after-close".to_vec());
        }
        Err(LoopError::InvalidTicket) => {}
        Err(other) => panic!("unexpected error after close+reopen: {other:?}"),
    }
}

#[test]
fn new_question_after_begin_blocks_enter_and_holds_unknown() {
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
        .expect("begin");
    let mut pre = pre_enter_ok("tab-1", "conv-1", job(10, 1));
    pre.new_prompt_or_menu_or_shell = true;

    let out = engine
        .finish_delivery_with_confirm(
            ticket,
            &pre,
            true,
            b"human-after-question".to_vec(),
            60_100,
            &store,
            || EnterConfirm::Confirmed,
        )
        .expect("finish");
    assert!(!out.sent_enter);
    assert!(!out.cleared_input);
    assert_eq!(out.attempt.outcome, AttemptOutcome::UnknownAfterCrash);
    assert_eq!(out.returned_human_keys, b"human-after-question".to_vec());
    assert!(engine.get(&rec.id).expect("rec").pending_review);

    // Must refuse automatic resend or Run Now while pending_review is active.
    assert_eq!(
        engine.run_now(
            &caller(),
            &rec.id,
            &ready_obs("tab-1", "conv-1", job(10, 1)),
            120_100
        ),
        Err(LoopError::PendingReview)
    );
    assert_eq!(
        engine.begin_delivery(
            &rec.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-1", "conv-1", job(10, 1)),
            120_100,
            &store
        ),
        Err(LoopError::PendingReview)
    );
}

#[test]
fn resolve_unknown_rejects_loop_not_in_pending_review() {
    let mut engine = LoopEngine::new();
    let rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
        .expect("add");
    assert!(!engine.get(&rec.id).expect("rec").pending_review);

    let res = engine.resolve_unknown(&rec.id, UnknownResolution::MarkNotSent, 10_000);
    assert!(
        res.is_err(),
        "resolve_unknown must reject loops that are not in pending_review"
    );
    assert_eq!(engine.get(&rec.id).expect("rec").next_due_ms, 60_000);
    assert!(engine.get(&rec.id).expect("rec").attempts.is_empty());
}

#[test]
fn parse_interval_ms_rejects_multibyte_unicode_without_panicking() {
    for raw in ["1分", "2小時", "1é", "分", "10日"] {
        assert_eq!(
            parse_interval_ms(raw),
            Err(LoopError::InvalidInterval),
            "multibyte input {raw:?} must return InvalidInterval without panicking"
        );
    }
}

#[test]
fn store_and_recover_reject_semantically_invalid_json_without_panic_or_auto_run() {
    let dir = TempDir::new("semantic-invalid");
    let path = dir.path().join("loops.json");
    let store = FileLoopStore::new(&path);

    let bad_zero_interval = serde_json::json!([
        {
            "id": "loop-1",
            "binding": {
                "channel": "rusterm-test",
                "profile": "default",
                "tab_id": "tab-1",
                "conversation_id": "conv-1"
            },
            "label": "zero",
            "prompt": "ping",
            "interval_ms": 0,
            "next_due_ms": 0,
            "orig_due_ms": null,
            "missed_count": 0,
            "waiting_reason": null,
            "paused_individual": false,
            "paused_by_global": false,
            "pending_review": false,
            "attempts": []
        }
    ]);
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .expect("open zero");
        f.write_all(&serde_json::to_vec_pretty(&bad_zero_interval).expect("serialize zero"))
            .expect("write zero");
    }
    #[cfg(not(unix))]
    fs::write(
        &path,
        serde_json::to_vec_pretty(&bad_zero_interval).expect("serialize zero"),
    )
    .expect("write zero");

    let loaded_zero = store.load().expect("load must not panic on interval_ms=0");
    assert!(
        loaded_zero.snapshot.records.is_empty() && loaded_zero.corrupt_backup.is_some(),
        "interval_ms=0 JSON must be treated as corrupt and backed up"
    );

    let bad_dup_id = serde_json::json!([
        {
            "id": "loop-1",
            "binding": {
                "channel": "rusterm-test",
                "profile": "default",
                "tab_id": "tab-1",
                "conversation_id": "conv-1"
            },
            "label": "dup-a",
            "prompt": "one",
            "interval_ms": MIN_INTERVAL_MS,
            "next_due_ms": 60_000,
            "orig_due_ms": null,
            "missed_count": 0,
            "waiting_reason": null,
            "paused_individual": false,
            "paused_by_global": false,
            "pending_review": false,
            "attempts": []
        },
        {
            "id": "loop-1",
            "binding": {
                "channel": "rusterm-test",
                "profile": "default",
                "tab_id": "tab-1",
                "conversation_id": "conv-1"
            },
            "label": "dup-b",
            "prompt": "two",
            "interval_ms": MIN_INTERVAL_MS,
            "next_due_ms": 60_000,
            "orig_due_ms": null,
            "missed_count": 0,
            "waiting_reason": null,
            "paused_individual": false,
            "paused_by_global": false,
            "pending_review": false,
            "attempts": []
        }
    ]);
    fs::write(
        &path,
        serde_json::to_vec_pretty(&bad_dup_id).expect("serialize dup"),
    )
    .expect("write dup");

    let loaded_dup = store.load().expect("load must not panic on duplicate id");
    assert!(
        loaded_dup.snapshot.records.is_empty() && loaded_dup.corrupt_backup.is_some(),
        "duplicate id JSON must be treated as corrupt and backed up"
    );
}

#[test]
fn restart_with_in_flight_attempt_retains_unknown_hold_and_never_marks_delivered() {
    let mut engine = LoopEngine::new();
    let store = RecordingStore::default();
    let rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
        .expect("add");
    let _ticket = engine
        .begin_delivery(
            &rec.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-1", "conv-1", job(10, 1)),
            60_000,
            &store,
        )
        .expect("begin");

    let loaded = store.load().expect("load in-flight snapshot");
    assert_eq!(
        loaded.snapshot.records[0].attempts[0].outcome,
        AttemptOutcome::InFlight
    );

    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.snapshot)
        .expect("recover");
    let recovered = restarted.get(&rec.id).expect("recovered");
    assert!(recovered.pending_review);
    assert_eq!(
        recovered.attempts[0].outcome,
        AttemptOutcome::UnknownAfterCrash
    );
    assert_ne!(recovered.attempts[0].outcome, AttemptOutcome::Delivered);
}
