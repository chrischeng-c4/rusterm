//! RED tests for atomic Enter-time persistence and save-failure rollback (#507).
//!
//! Uses a deterministic recording store with failure injection, a controlled
//! fake `LoopTabPort`, and zero sleeping. No live terminals or schedules.

#[path = "support/home.rs"]
mod home;

use rusterm::loops::{
    AgentStatus, AttemptOutcome, AttemptSource, BoxState, CallerContext, DaemonLoopDriver,
    EnterConfirm, GateDecision, JobIdentity, LoopBinding, LoopEngine, LoopError, LoopSnapshot,
    LoopStore, LoopTabPort, NewLoopSpec, PreEnterObservation, QuestionState, SnapshotLoadResult,
    TabObservation, UnknownResolution,
};
use std::sync::{Arc, Mutex};

struct RecordingStoreState {
    saves: Vec<LoopSnapshot>,
    fail_next: bool,
}

#[derive(Clone)]
struct RecordingStore {
    state: Arc<Mutex<RecordingStoreState>>,
}

impl RecordingStore {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(RecordingStoreState {
                saves: Vec::new(),
                fail_next: false,
            })),
        }
    }

    fn saves(&self) -> Vec<LoopSnapshot> {
        self.state.lock().expect("lock").saves.clone()
    }

    fn fail_next_save(&self) {
        self.state.lock().expect("lock").fail_next = true;
    }
}

impl LoopStore for RecordingStore {
    fn save(&self, snapshot: &LoopSnapshot) -> Result<(), LoopError> {
        let mut s = self.state.lock().expect("lock");
        if s.fail_next {
            s.fail_next = false;
            return Err(LoopError::StoreFailed("injected save failure".into()));
        }
        s.saves.push(snapshot.clone());
        Ok(())
    }

    fn load(&self) -> Result<SnapshotLoadResult, LoopError> {
        let snapshot = self
            .state
            .lock()
            .expect("lock")
            .saves
            .last()
            .cloned()
            .unwrap_or_else(|| LoopSnapshot {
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

type PreEnterHook = Box<dyn FnOnce() + Send>;
type ConfirmHook = Box<dyn FnOnce() + Send>;

struct FakePortState {
    obs: TabObservation,
    enter_report_seq: u64,
    enter_confirm: EnterConfirm,
    enter_count: usize,
    buffered_keys: Vec<u8>,
    events: Vec<String>,
    on_pre_enter: Option<PreEnterHook>,
    on_confirm_entry: Option<ConfirmHook>,
}

#[derive(Clone)]
struct FakeTabPort {
    state: Arc<Mutex<FakePortState>>,
}

impl FakeTabPort {
    fn new(obs: TabObservation) -> Self {
        let enter_report_seq = obs.report_seq;
        Self {
            state: Arc::new(Mutex::new(FakePortState {
                obs,
                enter_report_seq,
                enter_confirm: EnterConfirm::Confirmed,
                enter_count: 0,
                buffered_keys: Vec::new(),
                events: Vec::new(),
                on_pre_enter: None,
                on_confirm_entry: None,
            })),
        }
    }

    fn set_enter_report_seq(&self, seq: u64) {
        let mut s = self.state.lock().expect("lock");
        s.enter_report_seq = seq;
        s.obs.report_seq = seq;
    }

    fn set_enter_confirm(&self, confirm: EnterConfirm) {
        self.state.lock().expect("lock").enter_confirm = confirm;
    }

    fn set_buffered_keys(&self, keys: &[u8]) {
        self.state.lock().expect("lock").buffered_keys = keys.to_vec();
    }

    fn set_on_pre_enter<F: FnOnce() + Send + 'static>(&self, hook: F) {
        self.state.lock().expect("lock").on_pre_enter = Some(Box::new(hook));
    }

    fn set_on_confirm_entry<F: FnOnce() + Send + 'static>(&self, hook: F) {
        self.state.lock().expect("lock").on_confirm_entry = Some(Box::new(hook));
    }

    fn enter_count(&self) -> usize {
        self.state.lock().expect("lock").enter_count
    }

    fn events(&self) -> Vec<String> {
        self.state.lock().expect("lock").events.clone()
    }
}

impl LoopTabPort for FakeTabPort {
    fn observe(&self) -> TabObservation {
        self.state.lock().expect("lock").obs.clone()
    }

    fn pre_enter_observe(&self, _expected_text: &str) -> PreEnterObservation {
        let hook = self.state.lock().expect("lock").on_pre_enter.take();
        if let Some(hook) = hook {
            hook();
        }
        let s = self.state.lock().expect("lock");
        PreEnterObservation {
            channel: s.obs.channel.clone(),
            profile: s.obs.profile.clone(),
            tab_id: s.obs.tab_id.clone(),
            conversation_id: s.obs.conversation_id.clone(),
            live_job: s.obs.live_job,
            pasted_text_matches_verbatim: true,
            new_prompt_or_menu_or_shell: false,
        }
    }

    fn paste_only(&self, _text: &str) -> Result<(), LoopError> {
        self.state.lock().expect("lock").events.push("paste".into());
        Ok(())
    }

    fn paste_only_for_target(
        &self,
        text: &str,
        _expected_binding: &rusterm::loops::LoopBinding,
        _expected_job: JobIdentity,
    ) -> Result<(), LoopError> {
        self.paste_only(text)
    }

    fn confirm_and_submit_enter(&self) -> (EnterConfirm, u64) {
        let hook = self.state.lock().expect("lock").on_confirm_entry.take();
        if let Some(hook) = hook {
            hook();
        }
        let mut s = self.state.lock().expect("lock");
        s.events.push("enter".into());
        s.enter_count += 1;
        (s.enter_confirm, s.enter_report_seq)
    }

    fn confirm_and_submit_enter_for_target(
        &self,
        _expected_binding: &rusterm::loops::LoopBinding,
        _expected_job: JobIdentity,
        _expected_text: &str,
    ) -> (EnterConfirm, u64) {
        self.confirm_and_submit_enter()
    }

    fn drain_buffered_human_keys(&self) -> Vec<u8> {
        let mut s = self.state.lock().expect("lock");
        s.events.push("drain_keys".into());
        std::mem::take(&mut s.buffered_keys)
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

#[test]
fn atomic_save_never_persists_delivered_with_stale_pre_paste_report_seq() {
    let store = Arc::new(RecordingStore::new());
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");

    let port = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 10));
    port.set_buffered_keys(b"ordered-keys");
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);

    let port_hook = port.clone();
    let res = driver
        .deliver_due_once_with_hook(
            &a.id,
            AttemptSource::Scheduled,
            60_000,
            &port,
            move |_, _| {
                // Report sequence advances from 10 to 15 before actual Enter confirmation.
                port_hook.set_enter_report_seq(15);
            },
        )
        .expect("deliver ok");

    assert!(res.outcome.sent_enter);
    assert_eq!(res.enter_report_seq, Some(15));
    assert_eq!(res.outcome.returned_human_keys, b"ordered-keys".to_vec());
    assert_eq!(port.events(), vec!["paste", "enter", "drain_keys"]);

    let saves = store.saves();
    let delivered_saves: Vec<&LoopSnapshot> = saves
        .iter()
        .filter(|snap| {
            snap.records
                .iter()
                .flat_map(|r| &r.attempts)
                .any(|att| att.outcome == AttemptOutcome::Delivered)
        })
        .collect();

    assert_eq!(
        delivered_saves.len(),
        1,
        "Delivered must be persisted exactly once with final Enter-time report_seq, never twice"
    );
    let final_rec = &delivered_saves[0].records[0];
    assert_eq!(
        final_rec.last_delivered_report_seq,
        Some(15),
        "persisted Delivered snapshot must carry Enter-time report_seq=15, not stale 10"
    );
    let barrier = delivered_saves[0]
        .tab_barriers
        .iter()
        .find(|b| b.tab_id == "tab-1")
        .expect("persisted tab barrier");
    assert_eq!(barrier.delivered_report_seq, 15);
}

#[test]
fn resolve_unknown_save_failure_preserves_in_memory_and_disk_hold() {
    let store = Arc::new(RecordingStore::new());
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");
    let c = engine
        .add(&caller(), spec("tab-2", "conv-2", "c", "three", 60_000), 0)
        .expect("add c");

    let port = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 10));
    port.set_enter_confirm(EnterConfirm::Unknown);
    port.set_buffered_keys(b"hold-keys");
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);

    let res = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port)
        .expect("deliver unknown");
    assert_eq!(
        res.outcome.attempt.outcome,
        AttemptOutcome::UnknownAfterCrash
    );
    assert_eq!(res.outcome.returned_human_keys, b"hold-keys".to_vec());

    // Fail the save inside resolve_unknown_and_save.
    store.fail_next_save();
    let resolve_res = driver.resolve_unknown_and_save(&a.id, UnknownResolution::MarkSent, 61_000);
    assert!(matches!(resolve_res, Err(LoopError::StoreFailed(_))));

    // In-memory state MUST stay held (rolled back / never mutated before save).
    assert!(
        driver.engine().get(&a.id).expect("a").pending_review,
        "failed resolve_unknown_and_save must keep loop a in pending_review"
    );
    assert!(
        !driver.engine().tab_holds().is_empty(),
        "failed resolve_unknown_and_save must keep tab-1 hold in memory"
    );
    assert_eq!(
        driver.deliver_due_once(&b.id, AttemptSource::Scheduled, 61_100, &port),
        Err(LoopError::PendingReview)
    );

    // Other tab remains unaffected.
    assert_eq!(
        driver
            .engine()
            .evaluate_gate(&c.id, &ready_obs("tab-2", "conv-2", job(9, 1), 1)),
        Ok(GateDecision::Allow {
            live_job: job(9, 1)
        })
    );

    // Disk snapshot also remains held on reload.
    let loaded = store.load().expect("reload");
    assert!(!loaded.snapshot.tab_holds.is_empty());
    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.snapshot)
        .expect("recover");
    assert!(matches!(
        restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 2), 20)),
        Ok(GateDecision::Wait { .. })
    ));
}

#[test]
fn confirmed_enter_final_save_failure_holds_on_restart_and_mark_sent_blocks_old_reports() {
    let store = Arc::new(RecordingStore::new());
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");
    let c = engine
        .add(&caller(), spec("tab-2", "conv-2", "c", "three", 60_000), 0)
        .expect("add c");

    let port = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 10));
    port.set_buffered_keys(b"final-fail-keys");
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);

    let store_for_confirm = Arc::clone(&store);
    port.set_on_confirm_entry(move || {
        // Arm failure AFTER pre-Enter intent save succeeded, so it hits the final Delivered save.
        store_for_confirm.fail_next_save();
    });

    let port_hook = port.clone();
    let res = driver
        .deliver_due_once_with_hook(
            &a.id,
            AttemptSource::Scheduled,
            60_000,
            &port,
            move |_, _| {
                // Report sequence advances to 15 before pre-Enter intent save.
                port_hook.set_enter_report_seq(15);
            },
        )
        .expect("final save failure returns hold outcome");

    assert_eq!(
        port.enter_count(),
        1,
        "must have submitted Enter exactly once before hitting final save failure"
    );
    assert_eq!(
        res.outcome.attempt.outcome,
        AttemptOutcome::UnknownAfterCrash
    );
    assert_eq!(res.outcome.returned_human_keys, b"final-fail-keys".to_vec());
    assert!(driver.engine().get(&a.id).expect("a").pending_review);
    assert_eq!(
        driver.deliver_due_once(&b.id, AttemptSource::Scheduled, 60_100, &port),
        Err(LoopError::PendingReview)
    );
    assert_eq!(
        driver
            .engine()
            .evaluate_gate(&c.id, &ready_obs("tab-2", "conv-2", job(9, 1), 1)),
        Ok(GateDecision::Allow {
            live_job: job(9, 1)
        })
    );

    // Reload strictly from the last durable snapshot on disk (pre-Enter InFlight seq=15).
    let loaded = store.load().expect("reload last durable snapshot");
    assert_eq!(
        loaded.snapshot.records[0]
            .attempts
            .last()
            .expect("persisted in-flight")
            .report_seq,
        Some(15)
    );
    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.snapshot)
        .expect("recover");
    assert!(restarted.get(&a.id).expect("a").pending_review);
    assert!(matches!(
        restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 15)),
        Ok(GateDecision::Wait { .. })
    ));

    // Human resolves as MarkSent after restart: old Done(10) and old Working(10)->Done(11)
    // must NOT release sibling loop b.
    restarted
        .resolve_unknown(&a.id, UnknownResolution::MarkSent, 61_000)
        .expect("resolve MarkSent after restart");
    assert!(!restarted.get(&a.id).expect("a").pending_review);
    let mut old_work = ready_obs("tab-1", "conv-1", job(5, 1), 10);
    old_work.status = Some(AgentStatus::Working);
    let _ = restarted.evaluate_gate(&b.id, &old_work);
    assert!(
        matches!(
            restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 11)),
            Ok(GateDecision::Wait { .. })
        ),
        "MarkSent after final-save failure and restart must not allow pre-restart reports"
    );
}

#[test]
fn pre_enter_intent_persists_latest_seq_and_job_before_enter_callback() {
    let store = Arc::new(RecordingStore::new());
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

    let port = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 10));
    port.set_buffered_keys(b"after-intent");

    // Advance seq from 10 to 15 right before pre_enter_observe returns.
    let port_for_pre = port.clone();
    port.set_on_pre_enter(move || {
        port_for_pre.set_enter_report_seq(15);
    });

    // Capture the latest durable snapshot AT THE ENTRY of confirm_and_submit_enter.
    type CapturedIntent = (AttemptOutcome, Option<JobIdentity>, Option<u64>);
    let captured_in_enter: Arc<Mutex<Option<CapturedIntent>>> = Arc::new(Mutex::new(None));
    let store_in_enter = Arc::clone(&store);
    let captured_clone = Arc::clone(&captured_in_enter);
    port.set_on_confirm_entry(move || {
        let saves = store_in_enter.saves();
        let last_snap = saves.last().expect("durable snapshot before Enter");
        let att = last_snap.records[0]
            .attempts
            .last()
            .expect("in-flight attempt before Enter");
        *captured_clone.lock().expect("lock") =
            Some((att.outcome, att.expected_job, att.report_seq));
    });

    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
    let res = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port)
        .expect("deliver ok");

    assert!(res.outcome.sent_enter);
    assert_eq!(res.outcome.returned_human_keys, b"after-intent".to_vec());

    let (outcome, exp_job, seq) = captured_in_enter
        .lock()
        .expect("lock")
        .expect("confirm entry hook ran");
    assert_eq!(outcome, AttemptOutcome::InFlight);
    assert_eq!(exp_job, Some(job(5, 1)));
    assert_eq!(
        seq,
        Some(15),
        "durable InFlight intent at Enter entry must already carry updated report_seq=15"
    );

    // Even if we simulate a crash right after that pre-Enter intent save (losing Delivered),
    // restarting and choosing MarkSent must reject Working(12) -> Done(13) (< 15).
    let pre_enter_intent_snap = store
        .saves()
        .into_iter()
        .find(|s| {
            s.records[0].attempts.last().is_some_and(|att| {
                att.outcome == AttemptOutcome::InFlight && att.report_seq == Some(15)
            })
        })
        .expect("durable pre-Enter InFlight snapshot with seq=15");
    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(pre_enter_intent_snap)
        .expect("recover");
    restarted
        .resolve_unknown(&a.id, UnknownResolution::MarkSent, 61_000)
        .expect("resolve MarkSent");
    let mut old_work_12 = ready_obs("tab-1", "conv-1", job(5, 1), 12);
    old_work_12.status = Some(AgentStatus::Working);
    let _ = restarted.evaluate_gate(&b.id, &old_work_12);
    assert!(
        matches!(
            restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 13)),
            Ok(GateDecision::Wait { .. })
        ),
        "MarkSent after pre-Enter intent seq=15 must reject Working(12)->Done(13)"
    );
}

#[test]
fn pre_enter_intent_save_failure_sends_zero_enter_and_preserves_keys_and_hold() {
    let store = Arc::new(RecordingStore::new());
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

    let port = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 10));
    port.set_buffered_keys(b"intent-fail-keys");

    let port_for_pre = port.clone();
    let store_for_pre = Arc::clone(&store);
    port.set_on_pre_enter(move || {
        port_for_pre.set_enter_report_seq(15);
        store_for_pre.fail_next_save();
    });

    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
    let res = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port)
        .expect("intent save failure returns hold outcome");

    assert_eq!(
        port.enter_count(),
        0,
        "failed pre-Enter intent save must submit 0 Enter"
    );
    assert!(!res.outcome.sent_enter);
    assert_eq!(
        res.outcome.attempt.outcome,
        AttemptOutcome::UnknownAfterCrash
    );
    assert_eq!(
        res.outcome.returned_human_keys,
        b"intent-fail-keys".to_vec()
    );
    assert!(driver.engine().get(&a.id).expect("a").pending_review);
    assert_eq!(
        driver.deliver_due_once(&b.id, AttemptSource::Scheduled, 60_100, &port),
        Err(LoopError::PendingReview)
    );
}

#[test]
fn confirm_seq_equal_to_pre_enter_intent_seq_does_not_unlock_newer_done_without_working() {
    let store = Arc::new(RecordingStore::new());
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");

    // Round 1 starts at Done(10) (`begin_report_seq = 10`).
    let port = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 10));
    // Before Enter, seq advances to Done(15) (`intent_seq = 15`), and
    // confirm_and_submit_enter returns `(Confirmed, 15)` — equal to `intent_seq`
    // (no strictly newer Working report was observed after Enter).
    let port_for_pre = port.clone();
    port.set_on_pre_enter(move || {
        port_for_pre.set_enter_report_seq(15);
    });

    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
    let res = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port)
        .expect("round 1 deliver ok");
    assert!(res.outcome.sent_enter);
    assert_eq!(res.enter_report_seq, Some(15));
    assert_eq!(port.enter_count(), 1);
    let pastes_after_r1 = port
        .events()
        .iter()
        .filter(|e| e.as_str() == "paste")
        .count();
    assert_eq!(pastes_after_r1, 1);

    // Without restarting, inject a newer Done(16) on the same job/generation
    // with NO new Working report after Enter. Next round MUST stay Wait with 0 extra paste.
    let done_16 = ready_obs("tab-1", "conv-1", job(5, 1), 16);
    assert!(
        matches!(
            driver.engine().evaluate_gate(&a.id, &done_16),
            Ok(GateDecision::Wait { .. })
        ),
        "confirm seq == pre-Enter intent seq (15 == 15) must NOT treat Done(15) as Working and unlock Done(16)"
    );
    port.set_enter_report_seq(16);
    let err = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 120_000, &port)
        .expect_err("must not deliver on Done(16) without new Working");
    assert!(
        matches!(err, LoopError::StoreFailed(_) | LoopError::BindingChanged),
        "unexpected error: {err:?}"
    );
    let pastes_after_done_16 = port
        .events()
        .iter()
        .filter(|e| e.as_str() == "paste")
        .count();
    assert_eq!(
        pastes_after_done_16, pastes_after_r1,
        "must send 0 extra pastes on Done(16) without new Working"
    );

    // After a real new Working(17) -> strictly newer Done(18) on same job/generation,
    // next round unlocks and delivers exactly once.
    let mut working_17 = ready_obs("tab-1", "conv-1", job(5, 1), 17);
    working_17.status = Some(AgentStatus::Working);
    working_17.previous_turn_completed = false;
    let _ = driver.engine().evaluate_gate(&a.id, &working_17);

    let done_18 = ready_obs("tab-1", "conv-1", job(5, 1), 18);
    assert!(
        matches!(
            driver.engine().evaluate_gate(&a.id, &done_18),
            Ok(GateDecision::Allow { .. })
        ),
        "new Working(17) followed by Done(18) must unlock next round"
    );
    port.set_enter_report_seq(18);
    let res2 = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 120_000, &port)
        .expect("round 2 deliver ok");
    assert!(res2.outcome.sent_enter);
    assert_eq!(port.enter_count(), 2);
}
