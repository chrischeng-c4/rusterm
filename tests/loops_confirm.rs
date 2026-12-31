//! Round 3 RED tests for the final 3 pure-model safety gaps (#507):
//! 1. Enter confirmation callback (prepare-to-send vs. confirmed-sent).
//! 2. Monotonic raw report sequence barrier preventing stale `Done` reuse.
//! 3. Returning human keys & retaining unknown hold across remove/tab-close,
//!    plus `Restart` early-send guard and post-restart blocked wake recovery.
//!
//! Uses only isolated fake homes, fake clocks, and synthetic observations.

#[path = "support/home.rs"]
mod home;

use rusterm::loops::{
    AgentStatus, AttemptOutcome, AttemptSource, BoxState, CallerContext, EnterConfirm,
    GateDecision, JobIdentity, LoopBinding, LoopEngine, LoopError, LoopSnapshot, LoopStore,
    NewLoopSpec, PreEnterObservation, QuestionState, SnapshotLoadResult, TabObservation,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct SharedStore {
    snapshots: Arc<Mutex<Vec<LoopSnapshot>>>,
    fail_after: Arc<Mutex<Option<usize>>>,
}

impl SharedStore {
    fn last_saved(&self) -> Option<LoopSnapshot> {
        self.snapshots
            .lock()
            .expect("lock snapshots")
            .last()
            .cloned()
    }

    fn save_count(&self) -> usize {
        self.snapshots.lock().expect("lock snapshots").len()
    }

    fn fail_on_next_save(&self) {
        let count = self.save_count();
        *self.fail_after.lock().expect("lock fail_after") = Some(count);
    }
}

impl LoopStore for SharedStore {
    fn save(&self, snapshot: &LoopSnapshot) -> Result<(), LoopError> {
        let mut guard = self.snapshots.lock().expect("lock snapshots");
        if let Some(limit) = *self.fail_after.lock().expect("lock fail_after") {
            if guard.len() >= limit {
                return Err(LoopError::StoreFailed("injected save failure".into()));
            }
        }
        guard.push(snapshot.clone());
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

fn ready_obs(tab_id: &str, conv: &str, live: JobIdentity, report_seq: u64) -> TabObservation {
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
        report_seq,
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
fn confirm_callback_sees_in_flight_and_only_confirmed_writes_delivered() {
    let mut engine = LoopEngine::new();
    let store = SharedStore::default();
    let rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
        .expect("add");
    let ticket = engine
        .begin_delivery(
            &rec.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-1", "conv-1", job(10, 1), 10),
            60_000,
            &store,
        )
        .expect("begin");
    let attempt_id = ticket.attempt_id();
    let dup_ticket = ticket.clone();

    let store_in_cb = store.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_in_cb = Arc::clone(&calls);

    let out = engine
        .finish_delivery_with_confirm(
            ticket,
            &pre_enter_ok("tab-1", "conv-1", job(10, 1)),
            true,
            b"after-enter".to_vec(),
            60_100,
            &store,
            move || {
                calls_in_cb.fetch_add(1, Ordering::Relaxed);
                let snap = store_in_cb.last_saved().expect("snapshot during callback");
                let last = snap.records[0]
                    .attempts
                    .last()
                    .expect("attempt during callback");
                assert_eq!(last.attempt_id, attempt_id);
                assert_eq!(
                    last.outcome,
                    AttemptOutcome::InFlight,
                    "store must still hold InFlight while awaiting Enter confirmation"
                );
                EnterConfirm::Confirmed
            },
        )
        .expect("confirmed finish");

    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert!(out.sent_enter);
    assert_eq!(out.attempt.outcome, AttemptOutcome::Delivered);
    assert_eq!(out.returned_human_keys, b"after-enter".to_vec());

    let final_snap = store.last_saved().expect("final snapshot");
    assert_eq!(final_snap.records[0].next_due_ms, 120_100);
    assert_eq!(final_snap.records[0].missed_count, 0);
    assert_eq!(final_snap.records[0].orig_due_ms, None);
    assert_eq!(
        final_snap.records[0]
            .attempts
            .last()
            .expect("final")
            .outcome,
        AttemptOutcome::Delivered
    );

    // Duplicate ticket can never trigger Enter again.
    let dup_calls = Arc::new(AtomicUsize::new(0));
    let dup_calls_cb = Arc::clone(&dup_calls);
    assert_eq!(
        engine.finish_delivery_with_confirm(
            dup_ticket,
            &pre_enter_ok("tab-1", "conv-1", job(10, 1)),
            true,
            Vec::new(),
            60_200,
            &store,
            move || {
                dup_calls_cb.fetch_add(1, Ordering::Relaxed);
                EnterConfirm::Confirmed
            }
        ),
        Err(LoopError::InvalidTicket)
    );
    assert_eq!(dup_calls.load(Ordering::Relaxed), 0);
}

#[test]
fn pre_enter_pause_or_target_change_never_invokes_confirm_callback() {
    for case in ["pre_enter", "pause", "target_change"] {
        let mut engine = LoopEngine::new();
        let store = SharedStore::default();
        let rec = engine
            .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
            .expect("add");
        let ticket = engine
            .begin_delivery(
                &rec.id,
                AttemptSource::Scheduled,
                &ready_obs("tab-1", "conv-1", job(10, 1), 10),
                60_000,
                &store,
            )
            .expect("begin");

        let mut pre = pre_enter_ok("tab-1", "conv-1", job(10, 1));
        match case {
            "pre_enter" => pre.new_prompt_or_menu_or_shell = true,
            "pause" => engine.pause(&rec.id).expect("pause"),
            "target_change" => pre.tab_id = "tab-OTHER".into(),
            _ => unreachable!(),
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let out = engine
            .finish_delivery_with_confirm(
                ticket,
                &pre,
                true,
                b"kept".to_vec(),
                60_100,
                &store,
                move || {
                    calls_cb.fetch_add(1, Ordering::Relaxed);
                    EnterConfirm::Confirmed
                },
            )
            .expect("blocked finish");

        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "case {case} must call confirm callback 0 times"
        );
        assert!(!out.sent_enter);
        assert!(!out.cleared_input);
        assert_eq!(out.returned_human_keys, b"kept".to_vec());
        assert_eq!(out.attempt.outcome, AttemptOutcome::UnknownAfterCrash);
        assert!(engine.get(&rec.id).expect("rec").pending_review);
    }
}

#[test]
fn unconfirmed_unknown_or_final_save_failure_enters_hold_and_never_marks_delivered() {
    for (tag, confirm, fail_save) in [
        ("not_sent", EnterConfirm::NotSent, false),
        ("unknown", EnterConfirm::Unknown, false),
        ("save_fail", EnterConfirm::Confirmed, true),
    ] {
        let mut engine = LoopEngine::new();
        let store = SharedStore::default();
        let rec = engine
            .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
            .expect("add");
        let ticket = engine
            .begin_delivery(
                &rec.id,
                AttemptSource::Scheduled,
                &ready_obs("tab-1", "conv-1", job(10, 1), 10),
                60_000,
                &store,
            )
            .expect("begin");

        if fail_save {
            store.fail_on_next_save();
        }

        let out = engine
            .finish_delivery_with_confirm(
                ticket,
                &pre_enter_ok("tab-1", "conv-1", job(10, 1)),
                true,
                b"keys".to_vec(),
                60_100,
                &store,
                move || confirm,
            )
            .expect("finish");

        assert!(!out.sent_enter, "{tag} must not report sent_enter");
        assert_eq!(out.returned_human_keys, b"keys".to_vec());
        assert_eq!(out.attempt.outcome, AttemptOutcome::UnknownAfterCrash);
        assert!(engine.get(&rec.id).expect("rec").pending_review);

        let snap = store.last_saved().expect("snapshot");
        assert_ne!(
            snap.records[0].attempts.last().expect("attempt").outcome,
            AttemptOutcome::Delivered,
            "{tag} must never persist Delivered"
        );
    }
}

#[test]
fn reusing_same_done_report_seq_blocks_second_loop_until_new_working_then_done() {
    let mut engine = LoopEngine::new();
    let store = SharedStore::default();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");
    let c = engine
        .add(&caller(), spec("tab-2", "conv-2", "c", "three", 60_000), 0)
        .expect("add c");

    let done_10 = ready_obs("tab-1", "conv-1", job(5, 1), 10);
    let t_a = engine
        .begin_delivery(&a.id, AttemptSource::Scheduled, &done_10, 60_000, &store)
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

    // Reusing the exact same Done (report_seq=10, previous_turn_completed=true) MUST be rejected.
    assert!(
        matches!(
            engine.evaluate_gate(&b.id, &done_10),
            Ok(GateDecision::Wait { .. })
        ),
        "same raw Done report_seq=10 must not release second loop"
    );

    // Another tab is unaffected.
    assert_eq!(
        engine.evaluate_gate(&c.id, &ready_obs("tab-2", "conv-2", job(9, 1), 1)),
        Ok(GateDecision::Allow {
            live_job: job(9, 1)
        })
    );

    // New Working (seq=11) alone does not allow delivery.
    let mut working_11 = ready_obs("tab-1", "conv-1", job(5, 1), 11);
    working_11.status = Some(AgentStatus::Working);
    assert!(matches!(
        engine.evaluate_gate(&b.id, &working_11),
        Ok(GateDecision::Wait { .. })
    ));

    // After Working(11) -> Done(12) on same job, second loop is allowed.
    let done_12 = ready_obs("tab-1", "conv-1", job(5, 1), 12);
    assert_eq!(
        engine.evaluate_gate(&b.id, &done_12),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        })
    );

    // Restart must not allow reusing pre-restart report_seq=10.
    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(store.last_saved().expect("persisted"))
        .expect("recover");
    assert!(matches!(
        restarted.evaluate_gate(&b.id, &done_10),
        Ok(GateDecision::Wait { .. })
    ));
}

#[test]
fn remove_and_tab_close_mid_flight_return_human_keys_and_keep_unknown_hold() {
    for case in ["remove", "tab_close"] {
        let mut engine = LoopEngine::new();
        let store = SharedStore::default();
        let rec = engine
            .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
            .expect("add");
        let ticket = engine
            .begin_delivery(
                &rec.id,
                AttemptSource::Scheduled,
                &ready_obs("tab-1", "conv-1", job(10, 1), 10),
                60_000,
                &store,
            )
            .expect("begin");

        match case {
            "remove" => {
                let removed = engine.remove(&rec.id).expect("remove");
                engine.restore(removed, 60_050).expect("restore");
            }
            "tab_close" => {
                let closed = engine.on_tab_closed("tab-1");
                engine.on_tab_reopened(closed).expect("reopen");
            }
            _ => unreachable!(),
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let out = engine
            .finish_delivery_with_confirm(
                ticket,
                &pre_enter_ok("tab-1", "conv-1", job(10, 1)),
                true,
                b"must-return-keys".to_vec(),
                60_100,
                &store,
                move || {
                    calls_cb.fetch_add(1, Ordering::Relaxed);
                    EnterConfirm::Confirmed
                },
            )
            .expect("must return Outcome with human keys instead of dropping them");

        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(!out.sent_enter);
        assert!(!out.cleared_input);
        assert_eq!(out.returned_human_keys, b"must-return-keys".to_vec());
        assert_eq!(out.attempt.outcome, AttemptOutcome::UnknownAfterCrash);

        let after = engine.get(&rec.id).expect("restored or reopened");
        assert!(after.pending_review, "{case} must preserve pending_review");

        engine.resume(&rec.id, 61_000).expect("resume");
        assert_eq!(
            engine.run_now(
                &caller(),
                &rec.id,
                &ready_obs("tab-1", "conv-1", job(10, 1), 20),
                61_000
            ),
            Err(LoopError::PendingReview)
        );
    }
}

#[test]
fn restart_source_cannot_send_early_and_blocked_wake_survives_restart() {
    let mut engine = LoopEngine::new();
    let store = SharedStore::default();
    let rec = engine
        .add(&caller(), spec("tab-1", "conv-1", "l1", "ping", 60_000), 0)
        .expect("add");

    // Restart source before next_due_ms (60_000) must be rejected.
    let early = engine.begin_delivery(
        &rec.id,
        AttemptSource::Restart,
        &ready_obs("tab-1", "conv-1", job(10, 1), 1),
        59_999,
        &store,
    );
    assert!(
        early.is_err(),
        "AttemptSource::Restart before next_due_ms must be rejected"
    );

    // Block overdue loop, then simulate restart: must not permanently lose wake opportunity.
    let mut busy = ready_obs("tab-1", "conv-1", job(10, 1), 2);
    busy.status = Some(AgentStatus::Working);
    let _ = engine.on_tick(60_000, &busy).expect("tick blocked");
    assert!(engine.next_wake_ms(60_000).is_none_or(|w| w > 60_000));

    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(engine.snapshot())
        .expect("recover");
    assert_eq!(
        restarted.next_wake_ms(60_000),
        Some(60_000),
        "overdue loop blocked before restart must be re-observed on next process"
    );
}
