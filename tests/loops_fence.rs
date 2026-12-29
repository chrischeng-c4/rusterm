//! Pre-daemon-wiring RED tests for final 3 pure-model safety fences (#507):
//! 1. Confirmed Enter followed by final save failure locks the entire tab
//!    (not just the single loop) while isolating other tabs.
//! 2. Larger `Done` report_seq without an intervening new `Working` report
//!    (or with a `Working` earlier than delivery confirmation) must not
//!    release the turn barrier.
//! 3. Any unknown/unconfirmed delivery locks all loops on that tab across
//!    remove, restore, and restart until explicitly resolved.
//!
//! Uses only isolated fake homes, fake clocks, and synthetic observations.

#[path = "support/home.rs"]
mod home;

use rusterm::loops::{
    AgentStatus, AttemptOutcome, AttemptSource, BoxState, CallerContext, EnterConfirm,
    GateDecision, JobIdentity, LoadResult, LoopBinding, LoopEngine, LoopError, LoopRecord,
    LoopStore, NewLoopSpec, PreEnterObservation, QuestionState, TabObservation, UnknownResolution,
};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct SharedStore {
    snapshots: Arc<Mutex<Vec<Vec<LoopRecord>>>>,
    fail_after: Arc<Mutex<Option<usize>>>,
}

impl SharedStore {
    fn last_saved(&self) -> Option<Vec<LoopRecord>> {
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
    fn save(&self, records: &[LoopRecord]) -> Result<(), LoopError> {
        let mut guard = self.snapshots.lock().expect("lock snapshots");
        if let Some(limit) = *self.fail_after.lock().expect("lock fail_after") {
            if guard.len() >= limit {
                return Err(LoopError::StoreFailed("injected save failure".into()));
            }
        }
        guard.push(records.to_vec());
        Ok(())
    }

    fn load(&self) -> Result<LoadResult, LoopError> {
        Ok(LoadResult {
            records: self.last_saved().unwrap_or_default(),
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
fn confirmed_enter_then_save_fail_holds_whole_tab_and_isolates_other_tab() {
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

    let t_a = engine
        .begin_delivery(
            &a.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-1", "conv-1", job(5, 1), 10),
            60_000,
            &store,
        )
        .expect("begin a");
    store.fail_on_next_save();
    let out_a = engine
        .finish_delivery_with_confirm(
            t_a,
            &pre_enter_ok("tab-1", "conv-1", job(5, 1)),
            true,
            b"keys".to_vec(),
            60_100,
            &store,
            || EnterConfirm::Confirmed,
        )
        .expect("finish a save fail");

    assert_eq!(out_a.attempt.outcome, AttemptOutcome::UnknownAfterCrash);
    assert_eq!(out_a.returned_human_keys, b"keys".to_vec());
    assert!(engine.get(&a.id).expect("a").pending_review);

    // Sibling loop b on the SAME tab must be forbidden from immediate delivery.
    let b_obs = ready_obs("tab-1", "conv-1", job(5, 1), 20);
    assert_eq!(
        engine.begin_delivery(&b.id, AttemptSource::Scheduled, &b_obs, 60_200, &store),
        Err(LoopError::PendingReview),
        "sibling loop on tab with confirmed-but-unsaved delivery must be held"
    );

    // Different tab (tab-2) remains completely unaffected.
    assert_eq!(
        engine.evaluate_gate(&c.id, &ready_obs("tab-2", "conv-2", job(9, 1), 1)),
        Ok(GateDecision::Allow {
            live_job: job(9, 1)
        })
    );
}

#[test]
fn larger_done_seq_without_new_working_cannot_release_barrier() {
    let mut engine = LoopEngine::new();
    let store = SharedStore::default();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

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

    // Larger Done report_seq=20 WITHOUT any intervening Working > 10 must stay blocked.
    let done_20_no_work = ready_obs("tab-1", "conv-1", job(5, 1), 20);
    assert!(
        matches!(
            engine.evaluate_gate(&b.id, &done_20_no_work),
            Ok(GateDecision::Wait { .. })
        ),
        "larger Done report_seq=20 without new Working must not release barrier"
    );

    // Working with report_seq=9 (earlier than delivery seq=10) must not count.
    let mut old_working_9 = ready_obs("tab-1", "conv-1", job(5, 1), 9);
    old_working_9.status = Some(AgentStatus::Working);
    let _ = engine
        .on_tick(60_200, &old_working_9)
        .expect("tick old work");
    assert!(matches!(
        engine.evaluate_gate(&b.id, &done_20_no_work),
        Ok(GateDecision::Wait { .. })
    ));

    // Genuine new Working(11) -> Done(12) on the same job releases loop b.
    let mut new_working_11 = ready_obs("tab-1", "conv-1", job(5, 1), 11);
    new_working_11.status = Some(AgentStatus::Working);
    let _ = engine
        .on_tick(60_300, &new_working_11)
        .expect("tick new work");
    let done_12 = ready_obs("tab-1", "conv-1", job(5, 1), 12);
    assert_eq!(
        engine.evaluate_gate(&b.id, &done_12),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        })
    );
}

#[test]
fn unknown_hold_locks_all_tab_loops_across_remove_restore_and_restart() {
    let mut engine = LoopEngine::new();
    let store = SharedStore::default();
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
            &ready_obs("tab-1", "conv-1", job(5, 1), 10),
            60_000,
            &store,
        )
        .expect("begin a");
    let out_a = engine
        .finish_delivery_with_confirm(
            t_a,
            &pre_enter_ok("tab-1", "conv-1", job(5, 1)),
            true,
            b"u-keys".to_vec(),
            60_100,
            &store,
            || EnterConfirm::Unknown,
        )
        .expect("finish a unknown");
    assert_eq!(out_a.attempt.outcome, AttemptOutcome::UnknownAfterCrash);
    assert!(engine.get(&a.id).expect("a").pending_review);

    // Sibling loop b on tab-1 is locked while a is pending_review.
    assert!(
        matches!(
            engine.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 20)),
            Ok(GateDecision::Wait { .. })
        ),
        "pending_review on loop a must hold sibling loop b on tab-1"
    );

    // Removing loop a MUST NOT erase the tab-level unknown hold for b.
    let removed_a = engine.remove(&a.id).expect("remove a");
    assert!(
        matches!(
            engine.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 21)),
            Ok(GateDecision::Wait { .. })
        ),
        "removing held loop a must not release tab-1 unknown hold for b"
    );

    // Restoring loop a keeps both a and b held across restart.
    engine.restore(removed_a, 60_200).expect("restore a");
    assert!(engine.get(&a.id).expect("restored a").pending_review);

    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(engine.list().to_vec())
        .expect("recover");
    assert!(matches!(
        restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 22)),
        Ok(GateDecision::Wait { .. })
    ));

    // Explicit human resolution clears the hold and schedules a from next cycle.
    restarted
        .resolve_unknown(&a.id, UnknownResolution::MarkNotSent, 70_000)
        .expect("resolve a");
    assert!(!restarted.get(&a.id).expect("a").pending_review);
    assert_eq!(restarted.get(&a.id).expect("a").next_due_ms, 130_000);
    assert_eq!(
        restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 23)),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        })
    );
}

#[test]
fn removing_only_pending_review_loop_without_restore_still_holds_sibling_after_restart() {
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

    let t_a = engine
        .begin_delivery(
            &a.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-1", "conv-1", job(5, 1), 10),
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
            || EnterConfirm::Unknown,
        )
        .expect("finish a unknown");
    assert_eq!(out_a.attempt.outcome, AttemptOutcome::UnknownAfterCrash);

    // Remove the only pending-review loop on tab-1 WITHOUT restoring it.
    let _removed_a = engine.remove(&a.id).expect("remove a");
    store.save(engine.list()).expect("persist after remove");

    let loaded = store.load().expect("reload after restart");
    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.records)
        .expect("recover");

    // Fresh trusted status on tab-1 must NOT allow sibling loop b to deliver.
    assert!(
        matches!(
            restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 2), 20)),
            Ok(GateDecision::Wait { .. })
        ),
        "removing the only pending-review loop without restore must keep tab-1 held after restart"
    );

    // Other tab remains completely unaffected.
    assert_eq!(
        restarted.evaluate_gate(&c.id, &ready_obs("tab-2", "conv-2", job(9, 1), 1)),
        Ok(GateDecision::Allow {
            live_job: job(9, 1)
        })
    );
}

#[test]
fn removing_last_held_loop_on_tab_still_holds_new_loop_added_after_restart() {
    let mut engine = LoopEngine::new();
    let store = SharedStore::default();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "secret", 60_000), 0)
        .expect("add a");

    let t_a = engine
        .begin_delivery(
            &a.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-1", "conv-1", job(5, 1), 10),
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
            || EnterConfirm::Unknown,
        )
        .expect("finish a unknown");
    assert_eq!(out_a.attempt.outcome, AttemptOutcome::UnknownAfterCrash);

    // Remove the only loop on tab-1 (zero surviving loops on tab-1).
    let _removed_a = engine.remove(&a.id).expect("remove last held loop");
    store.save(engine.list()).expect("persist empty records");

    let loaded = store.load().expect("reload after restart");
    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.records)
        .expect("recover");

    // Adding a brand-new loop on tab-1 after restart must NOT bypass the tab hold.
    let d = restarted
        .add(
            &caller(),
            spec("tab-1", "conv-1", "d", "new", 60_000),
            65_000,
        )
        .expect("add new loop d");
    assert!(
        matches!(
            restarted.evaluate_gate(&d.id, &ready_obs("tab-1", "conv-1", job(5, 2), 20)),
            Ok(GateDecision::Wait { .. })
        ),
        "new loop added to a previously held tab after restart must remain held"
    );
}

#[test]
fn mark_sent_keeps_turn_barrier_and_removing_delivered_loop_keeps_barrier_after_restart() {
    // Part 1: Marking an unknown attempt as MarkSent clears pending_review,
    // but sibling loop b MUST still wait for a real Working -> Done turn completion.
    let mut engine = LoopEngine::new();
    let store = SharedStore::default();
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
            &ready_obs("tab-1", "conv-1", job(5, 1), 10),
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
            || EnterConfirm::Unknown,
        )
        .expect("finish a unknown");
    assert_eq!(out_a.attempt.outcome, AttemptOutcome::UnknownAfterCrash);

    engine
        .resolve_unknown(&a.id, UnknownResolution::MarkSent, 61_000)
        .expect("resolve as MarkSent");
    assert!(!engine.get(&a.id).expect("a").pending_review);
    assert!(
        matches!(
            engine.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 10)),
            Ok(GateDecision::Wait { .. })
        ),
        "MarkSent must NOT allow sibling loop b to fire on the old Done report_seq=10"
    );

    // Part 2: After a confirmed delivery, removing the original loop a and restarting
    // must still protect sibling loop b from reusing the old Done.
    let mut engine2 = LoopEngine::new();
    let store2 = SharedStore::default();
    let a2 = engine2
        .add(&caller(), spec("tab-1", "conv-1", "a2", "one", 60_000), 0)
        .expect("add a2");
    let b2 = engine2
        .add(&caller(), spec("tab-1", "conv-1", "b2", "two", 60_000), 0)
        .expect("add b2");

    let t_a2 = engine2
        .begin_delivery(
            &a2.id,
            AttemptSource::Scheduled,
            &ready_obs("tab-1", "conv-1", job(5, 1), 10),
            60_000,
            &store2,
        )
        .expect("begin a2");
    let out_a2 = engine2
        .finish_delivery_with_confirm(
            t_a2,
            &pre_enter_ok("tab-1", "conv-1", job(5, 1)),
            true,
            Vec::new(),
            60_100,
            &store2,
            || EnterConfirm::Confirmed,
        )
        .expect("finish a2 confirmed");
    assert!(out_a2.sent_enter);

    let _ = engine2.remove(&a2.id).expect("remove delivered a2");
    store2.save(engine2.list()).expect("save after remove a2");
    let loaded2 = store2.load().expect("reload after remove a2");
    let mut restarted2 = LoopEngine::new();
    restarted2
        .recover_after_restart(loaded2.records)
        .expect("recover 2");
    assert!(
        matches!(
            restarted2.evaluate_gate(&b2.id, &ready_obs("tab-1", "conv-1", job(5, 1), 10)),
            Ok(GateDecision::Wait { .. })
        ),
        "removing delivered loop a2 and restarting must still block old Done for b2"
    );
}

#[test]
fn new_working_with_previous_turn_not_completed_still_records_transition() {
    let mut engine = LoopEngine::new();
    let store = SharedStore::default();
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
            &ready_obs("tab-1", "conv-1", job(5, 1), 10),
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

    // Real daemons naturally emit Working with previous_turn_completed=false.
    let mut working_11 = ready_obs("tab-1", "conv-1", job(5, 1), 11);
    working_11.status = Some(AgentStatus::Working);
    working_11.previous_turn_completed = false;
    assert!(matches!(
        engine.evaluate_gate(&b.id, &working_11),
        Ok(GateDecision::Wait { .. })
    ));

    // The subsequent fresh Done(12) must NOT stay deadlocked.
    let done_12 = ready_obs("tab-1", "conv-1", job(5, 1), 12);
    assert_eq!(
        engine.evaluate_gate(&b.id, &done_12),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        })
    );
}
