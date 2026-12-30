//! Batch 1 TDD RED tests for `#398` daemon delivery orchestration.
//!
//! Uses a controlled fake `LoopTabPort` and isolated `FileLoopStore` under a
//! temporary directory. No live terminals, agents, or schedules.

#[path = "support/home.rs"]
mod home;

use rusterm::loops::{
    AgentStatus, AttemptOutcome, AttemptSource, BoxState, CallerContext, DaemonLoopDriver,
    EnterConfirm, FileLoopStore, GateDecision, JobIdentity, LoopBinding, LoopEngine, LoopError,
    LoopStore, LoopTabPort, NewLoopSpec, PreEnterObservation, QuestionState, TabObservation,
    UnknownResolution,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rusterm-loops-daemon-{tag}-{}-{seq}",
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

struct FakePortState {
    obs: TabObservation,
    events: Vec<String>,
    paste_saw_in_flight_on_disk: bool,
    enter_count: usize,
    buffered_keys: Vec<u8>,
    enter_confirm: EnterConfirm,
    enter_report_seq: u64,
    store_path: PathBuf,
}

#[derive(Clone)]
struct FakeTabPort {
    state: Arc<Mutex<FakePortState>>,
}

impl FakeTabPort {
    fn new(obs: TabObservation, store_path: PathBuf) -> Self {
        let enter_report_seq = obs.report_seq;
        Self {
            state: Arc::new(Mutex::new(FakePortState {
                obs,
                events: Vec::new(),
                paste_saw_in_flight_on_disk: false,
                enter_count: 0,
                buffered_keys: Vec::new(),
                enter_confirm: EnterConfirm::Confirmed,
                enter_report_seq,
                store_path,
            })),
        }
    }

    fn set_buffered_keys(&self, keys: &[u8]) {
        self.state.lock().expect("lock").buffered_keys = keys.to_vec();
    }

    fn set_live_job(&self, live: JobIdentity) {
        self.state.lock().expect("lock").obs.live_job = Some(live);
    }

    fn set_enter_report_seq(&self, seq: u64) {
        let mut s = self.state.lock().expect("lock");
        s.enter_report_seq = seq;
        s.obs.report_seq = seq;
    }

    fn set_enter_confirm(&self, confirm: EnterConfirm) {
        self.state.lock().expect("lock").enter_confirm = confirm;
    }

    fn enter_count(&self) -> usize {
        self.state.lock().expect("lock").enter_count
    }

    fn paste_saw_in_flight_on_disk(&self) -> bool {
        self.state.lock().expect("lock").paste_saw_in_flight_on_disk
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
        let mut s = self.state.lock().expect("lock");
        s.events.push("paste".into());
        let raw = fs::read_to_string(&s.store_path).unwrap_or_default();
        s.paste_saw_in_flight_on_disk = raw.contains("\"in_flight\"");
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
fn daemon_persists_in_flight_before_paste_and_blocks_enter_on_gen_change() {
    let dir = TempDir::new("gen-change");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

    let port = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(100, 1), 10), path.clone());
    port.set_buffered_keys(b"abc-ordered");
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);

    let port_hook = port.clone();
    let res = driver
        .deliver_due_once_with_hook(
            &a.id,
            AttemptSource::Scheduled,
            60_000,
            &port,
            move |_, _| {
                // Same PID (100), different generation (2) right before Enter.
                port_hook.set_live_job(job(100, 2));
            },
        )
        .expect("deliver handles gen change as hold");

    assert!(port.paste_saw_in_flight_on_disk());
    assert_eq!(port.enter_count(), 0);
    assert!(!res.outcome.sent_enter);
    assert_eq!(
        res.outcome.attempt.outcome,
        AttemptOutcome::UnknownAfterCrash
    );
    assert_eq!(res.outcome.returned_human_keys, b"abc-ordered".to_vec());

    // Same-tab sibling loop b must be blocked and persisted hold survives reload.
    assert_eq!(
        driver.deliver_due_once(&b.id, AttemptSource::Scheduled, 60_100, &port),
        Err(LoopError::PendingReview)
    );
    let reloaded = FileLoopStore::new(&path).load().expect("reload");
    assert_eq!(reloaded.snapshot.tab_holds.len(), 1);
}

#[test]
fn daemon_submits_enter_once_and_uses_enter_time_raw_report_seq_for_barrier() {
    let dir = TempDir::new("enter-seq");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

    let port = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 10), path.clone());
    port.set_buffered_keys(b"after-ok");
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);

    let port_hook = port.clone();
    let res = driver
        .deliver_due_once_with_hook(
            &a.id,
            AttemptSource::Scheduled,
            60_000,
            &port,
            move |_, _| {
                // Raw report_seq advances to 15 before actual Enter confirmation.
                port_hook.set_enter_report_seq(15);
            },
        )
        .expect("deliver ok");

    assert!(port.paste_saw_in_flight_on_disk());
    assert_eq!(port.enter_count(), 1);
    assert_eq!(port.events(), vec!["paste", "enter", "drain_keys"]);
    assert!(res.outcome.sent_enter);
    assert_eq!(res.enter_report_seq, Some(15));
    assert_eq!(res.outcome.returned_human_keys, b"after-ok".to_vec());

    // Pre-Enter Working(11) -> Done(14) MUST NOT clear barrier rooted at Enter-time 15.
    let mut old_work = ready_obs("tab-1", "conv-1", job(5, 1), 11);
    old_work.status = Some(AgentStatus::Working);
    let _ = driver.engine().evaluate_gate(&b.id, &old_work);
    assert!(matches!(
        driver
            .engine()
            .evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 14)),
        Ok(GateDecision::Wait { .. })
    ));

    // Only a genuine Working(16) -> Done(17) after Enter-time 15 releases loop b.
    let mut new_work = ready_obs("tab-1", "conv-1", job(5, 1), 16);
    new_work.status = Some(AgentStatus::Working);
    let _ = driver.engine().evaluate_gate(&b.id, &new_work);
    assert_eq!(
        driver
            .engine()
            .evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 17)),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        })
    );
}

#[test]
fn daemon_remove_mid_flight_preserves_tab_hold_across_restart() {
    let dir = TempDir::new("remove-midflight");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let secret = "DAEMON_REMOVED_SECRET_PROMPT";
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", secret, 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

    let port = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 10), path.clone());
    port.set_buffered_keys(b"keep-keys");
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
    let a_id = a.id.clone();

    let res = driver
        .deliver_due_once_with_hook(
            &a.id,
            AttemptSource::Scheduled,
            60_000,
            &port,
            move |eng, _| {
                let _ = eng.remove(&a_id).expect("remove mid-flight");
            },
        )
        .expect("remove mid-flight returns outcome");

    assert_eq!(port.enter_count(), 0);
    assert!(!res.outcome.sent_enter);
    assert_eq!(res.outcome.returned_human_keys, b"keep-keys".to_vec());

    let raw = fs::read_to_string(&path).expect("read persisted file");
    assert!(!raw.contains(secret));

    let loaded = FileLoopStore::new(&path).load().expect("reload");
    assert_eq!(loaded.snapshot.tab_holds.len(), 1);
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
fn daemon_restart_after_mark_sent_rejects_old_working_and_old_done() {
    let dir = TempDir::new("mark-sent-restart");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

    let port = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 10), path.clone());
    port.set_enter_confirm(EnterConfirm::Unknown);
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);

    let res = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port)
        .expect("deliver unknown");
    assert_eq!(
        res.outcome.attempt.outcome,
        AttemptOutcome::UnknownAfterCrash
    );

    driver
        .resolve_unknown_and_save(&a.id, UnknownResolution::MarkSent, 61_000)
        .expect("resolve MarkSent and save");

    let loaded = FileLoopStore::new(&path).load().expect("reload");
    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.snapshot)
        .expect("recover");

    // Pre-restart Working(10) -> Done(11) MUST NOT release loop b.
    let mut old_work = ready_obs("tab-1", "conv-1", job(5, 1), 10);
    old_work.status = Some(AgentStatus::Working);
    let _ = restarted.evaluate_gate(&b.id, &old_work);
    assert!(matches!(
        restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 11)),
        Ok(GateDecision::Wait { .. })
    ));

    // Only a genuinely new Working(12) -> Done(13) releases loop b.
    let mut new_work = ready_obs("tab-1", "conv-1", job(5, 1), 12);
    new_work.status = Some(AgentStatus::Working);
    let _ = restarted.evaluate_gate(&b.id, &new_work);
    assert_eq!(
        restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 13)),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        })
    );
}

#[test]
fn manual_run_now_blocked_on_second_observe_does_not_create_pending_catchup() {
    let dir = TempDir::new("manual-blocked-empty");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    store.save(&engine.snapshot()).expect("persist initial");

    let ready = ready_obs("tab-1", "conv-1", job(5, 1), 10);
    assert_eq!(
        engine.run_now(&caller(), &a.id, &ready, 130_000),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        })
    );

    let mut blocked = ready_obs("tab-1", "conv-1", job(5, 1), 10);
    blocked.question = QuestionState::OpenHere;
    let port = FakeTabPort::new(blocked, path.clone());
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);

    let res = driver.deliver_due_once(&a.id, AttemptSource::Manual, 130_000, &port);
    assert!(
        res.is_err(),
        "manual delivery blocked by OpenHere must fail"
    );
    assert!(port.events().is_empty(), "must not paste or submit");
    assert_eq!(port.enter_count(), 0);

    let mem = driver.engine().get(&a.id).expect("in-memory record");
    assert_eq!(mem.waiting_reason.as_deref(), Some("等待你回覆問題"));
    assert_eq!(mem.next_due_ms, 60_000);
    assert_eq!(
        mem.orig_due_ms, None,
        "manual Wait must not fabricate orig_due_ms when none was pending"
    );
    assert_eq!(
        mem.missed_count, 0,
        "manual Wait must not fabricate missed_count when none was pending"
    );
    assert!(mem.attempts.is_empty());

    // Raw persisted snapshot must record the new waiting_reason without pending catchup.
    let loaded = FileLoopStore::new(&path).load().expect("reload raw");
    let raw = loaded
        .snapshot
        .records
        .iter()
        .find(|r| r.id == a.id)
        .expect("raw record");
    assert_eq!(raw.waiting_reason.as_deref(), Some("等待你回覆問題"));
    assert_eq!(raw.next_due_ms, 60_000);
    assert_eq!(raw.orig_due_ms, None);
    assert_eq!(raw.missed_count, 0);
    assert!(raw.attempts.is_empty());

    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.snapshot)
        .expect("recover");
    let rec = restarted.get(&a.id).expect("recovered record");
    assert_eq!(rec.waiting_reason, None);
    assert_eq!(rec.next_due_ms, 60_000);
    assert_eq!(rec.orig_due_ms, None);
    assert_eq!(rec.missed_count, 0);
    assert!(rec.attempts.is_empty());
}

#[test]
fn manual_run_now_blocked_on_second_observe_preserves_existing_pending_catchup() {
    let dir = TempDir::new("manual-blocked-pending");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");

    // Establish an existing pending catchup (`missed=3`, `orig_due=Some(60_000)`).
    let mut draft = ready_obs("tab-1", "conv-1", job(5, 1), 10);
    draft.box_state = BoxState::Draft("wip".into());
    let _ = engine.on_tick(180_000, &draft).expect("on_tick draft");
    let pre = engine.get(&a.id).expect("pre record");
    assert_eq!(pre.missed_count, 3);
    assert_eq!(pre.orig_due_ms, Some(60_000));
    assert_eq!(pre.next_due_ms, 60_000);
    store.save(&engine.snapshot()).expect("persist pending");

    let ready = ready_obs("tab-1", "conv-1", job(5, 1), 10);
    assert_eq!(
        engine.run_now(&caller(), &a.id, &ready, 300_000),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        })
    );

    let mut blocked = ready_obs("tab-1", "conv-1", job(5, 1), 10);
    blocked.question = QuestionState::OpenHere;
    let port = FakeTabPort::new(blocked, path.clone());
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);

    let res = driver.deliver_due_once(&a.id, AttemptSource::Manual, 300_000, &port);
    assert!(
        res.is_err(),
        "manual delivery blocked by OpenHere must fail"
    );
    assert!(port.events().is_empty(), "must not paste or submit");
    assert_eq!(port.enter_count(), 0);

    let mem = driver.engine().get(&a.id).expect("in-memory record");
    assert_eq!(mem.waiting_reason.as_deref(), Some("等待你回覆問題"));
    assert_eq!(mem.next_due_ms, 60_000);
    assert_eq!(mem.orig_due_ms, Some(60_000));
    assert_eq!(
        mem.missed_count, 3,
        "manual Wait must preserve existing pending missed_count=3"
    );
    assert!(mem.attempts.is_empty());

    let loaded = FileLoopStore::new(&path).load().expect("reload raw");
    let raw = loaded
        .snapshot
        .records
        .iter()
        .find(|r| r.id == a.id)
        .expect("raw record");
    assert_eq!(raw.waiting_reason.as_deref(), Some("等待你回覆問題"));
    assert_eq!(raw.next_due_ms, 60_000);
    assert_eq!(raw.orig_due_ms, Some(60_000));
    assert_eq!(raw.missed_count, 3);
    assert!(raw.attempts.is_empty());

    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.snapshot)
        .expect("recover");
    let rec = restarted.get(&a.id).expect("recovered record");
    assert_eq!(rec.waiting_reason, None);
    assert_eq!(rec.next_due_ms, 60_000);
    assert_eq!(rec.orig_due_ms, Some(60_000));
    assert_eq!(rec.missed_count, 3);
    assert!(rec.attempts.is_empty());
}

#[test]
fn barrier_restart_blocks_same_job_old_done_even_after_removing_original_loop() {
    let dir = TempDir::new("barrier-restart-same-job");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

    let port = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 100), path.clone());
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
    let res = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port)
        .expect("deliver a on job A seq 100");
    assert_eq!(res.outcome.attempt.outcome, AttemptOutcome::Delivered);

    // Remove the original delivered loop `a` and persist the snapshot.
    let _ = driver.engine_mut().remove(&a.id).expect("remove a");
    store
        .save(&driver.engine().snapshot())
        .expect("save after removing a");

    let loaded = FileLoopStore::new(&path).load().expect("reload");
    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.snapshot)
        .expect("recover");

    // Same job A with Done(100) or earlier Done(50) must stay blocked.
    assert!(matches!(
        restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 100)),
        Ok(GateDecision::Wait { .. })
    ));
    assert!(matches!(
        restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 50)),
        Ok(GateDecision::Wait { .. })
    ));

    // Only a newer normal Working(101) -> Done(102) on job A releases `b`.
    let mut work = ready_obs("tab-1", "conv-1", job(5, 1), 101);
    work.status = Some(AgentStatus::Working);
    let _ = restarted.evaluate_gate(&b.id, &work);
    assert_eq!(
        restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 102)),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        })
    );
}

#[test]
fn barrier_restart_allows_new_verified_job_after_fresh_working_done_from_seq_one() {
    let dir = TempDir::new("barrier-restart-new-job");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

    let port = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 100), path.clone());
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
    let res = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port)
        .expect("deliver a on job A seq 100");
    assert_eq!(res.outcome.attempt.outcome, AttemptOutcome::Delivered);

    let loaded = FileLoopStore::new(&path).load().expect("reload");
    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.snapshot)
        .expect("recover");

    // Same job A old Done(100) must stay blocked.
    assert!(matches!(
        restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 100)),
        Ok(GateDecision::Wait { .. })
    ));

    // New verified job B (same conversation, different pgid/generation) resets seq to 1.
    // Bare Done(1) without fresh Working on job B must stay Wait.
    assert!(matches!(
        restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(9, 2), 1)),
        Ok(GateDecision::Wait { .. })
    ));

    // Working(2) on job B must stay Wait (not Done yet).
    let mut work_b = ready_obs("tab-1", "conv-1", job(9, 2), 2);
    work_b.status = Some(AgentStatus::Working);
    assert!(matches!(
        restarted.evaluate_gate(&b.id, &work_b),
        Ok(GateDecision::Wait { .. })
    ));

    // Fresh Done(3) on the SAME job B MUST allow loop `b` (not permanently
    // blocked by job A's old seq 100).
    assert_eq!(
        restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(9, 2), 3)),
        Ok(GateDecision::Allow {
            live_job: job(9, 2)
        }),
        "new verified job B with fresh Working(2)->Done(3) must not be permanently blocked by job A's seq 100"
    );
}

#[test]
fn barrier_restart_working_on_job_b_cannot_unlock_done_on_job_c_or_reused_pgid() {
    let dir = TempDir::new("barrier-restart-mixed-job");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

    let port = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 100), path.clone());
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
    let res = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port)
        .expect("deliver a on job A seq 100");
    assert_eq!(res.outcome.attempt.outcome, AttemptOutcome::Delivered);

    let loaded = FileLoopStore::new(&path).load().expect("reload");
    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.snapshot)
        .expect("recover");

    // Job B emits Working(2).
    let mut work_b = ready_obs("tab-1", "conv-1", job(9, 2), 2);
    work_b.status = Some(AgentStatus::Working);
    let _ = restarted.evaluate_gate(&b.id, &work_b);

    // Same PGID 9 with different birth/generation 3 sending Done(3) must stay Wait.
    assert!(matches!(
        restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(9, 3), 3)),
        Ok(GateDecision::Wait { .. })
    ));

    // Different PGID 11 / generation 4 sending Done(3) must stay Wait.
    assert!(matches!(
        restarted.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(11, 4), 3)),
        Ok(GateDecision::Wait { .. })
    ));
}

#[test]
fn barrier_restart_after_new_job_b_delivery_does_not_reinject_old_job_a_seq() {
    let dir = TempDir::new("barrier-restart-job-b-seq");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");
    let c = engine
        .add(&caller(), spec("tab-1", "conv-1", "c", "three", 60_000), 0)
        .expect("add c");

    let port_a = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 100), path.clone());
    let mut driver1 = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
    let res_a = driver1
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port_a)
        .expect("deliver a on job A seq 100");
    assert_eq!(res_a.outcome.attempt.outcome, AttemptOutcome::Delivered);

    // Remove old loop `a` and persist before restart #1.
    let _ = driver1.engine_mut().remove(&a.id).expect("remove a");
    store
        .save(&driver1.engine().snapshot())
        .expect("save without a");

    let loaded1 = FileLoopStore::new(&path).load().expect("reload 1");
    let mut eng2 = LoopEngine::new();
    eng2.recover_after_restart(loaded1.snapshot)
        .expect("recover 1");

    // Job B emits Working(2) -> Done(3) and delivers `b` at seq=3.
    let mut work_b = ready_obs("tab-1", "conv-1", job(9, 2), 2);
    work_b.status = Some(AgentStatus::Working);
    let _ = eng2.evaluate_gate(&b.id, &work_b);
    let port_b = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(9, 2), 3), path.clone());
    let mut driver2 = DaemonLoopDriver::new(eng2, Arc::clone(&store) as Arc<dyn LoopStore>);
    let res_b = driver2
        .deliver_due_once(&b.id, AttemptSource::Scheduled, 120_000, &port_b)
        .expect("deliver b on job B seq 3");
    assert_eq!(res_b.outcome.attempt.outcome, AttemptOutcome::Delivered);

    // Restart #2: B's old Done(3) stays Wait; B's fresh Working(4)->Done(5) MUST Allow.
    let loaded2 = FileLoopStore::new(&path).load().expect("reload 2");
    let mut eng3 = LoopEngine::new();
    eng3.recover_after_restart(loaded2.snapshot)
        .expect("recover 2");
    assert!(matches!(
        eng3.evaluate_gate(&c.id, &ready_obs("tab-1", "conv-1", job(9, 2), 3)),
        Ok(GateDecision::Wait { .. })
    ));
    let mut work_b2 = ready_obs("tab-1", "conv-1", job(9, 2), 4);
    work_b2.status = Some(AgentStatus::Working);
    let _ = eng3.evaluate_gate(&c.id, &work_b2);
    assert_eq!(
        eng3.evaluate_gate(&c.id, &ready_obs("tab-1", "conv-1", job(9, 2), 5)),
        Ok(GateDecision::Allow {
            live_job: job(9, 2)
        }),
        "old job A seq 100 must not be re-injected over job B's barrier after restart #2"
    );
}

#[test]
fn barrier_restart_legacy_schema_without_delivered_job_stays_conservative() {
    use std::os::unix::fs::OpenOptionsExt;

    let dir = TempDir::new("barrier-restart-legacy");
    let path = dir.path().join("loops.json");

    // Legacy v2 barrier record with no `delivered_job` field, using `rusterm-test`.
    let legacy = serde_json::json!({
        "version": 2,
        "records": [{
            "id": "loop-legacy-1",
            "binding": {
                "channel": "rusterm-test",
                "profile": "default",
                "tab_id": "tab-1",
                "conversation_id": "conv-1"
            },
            "label": "legacy",
            "prompt": "hello",
            "interval_ms": 60000,
            "next_due_ms": 60000,
            "orig_due_ms": null,
            "missed_count": 0,
            "waiting_reason": null,
            "paused_individual": false,
            "paused_by_global": false,
            "pending_review": false,
            "last_delivered_report_seq": 100,
            "attempts": []
        }],
        "tab_holds": [],
        "tab_barriers": [{
            "channel": "rusterm-test",
            "profile": "default",
            "tab_id": "tab-1",
            "delivered_report_seq": 100
        }]
    });
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .expect("create 0600 legacy v2 store");
    std::io::Write::write_all(
        &mut file,
        serde_json::to_string(&legacy).unwrap().as_bytes(),
    )
    .expect("write legacy v2");
    drop(file);

    let loaded = FileLoopStore::new(&path).load().expect("load legacy v2");
    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.snapshot)
        .expect("recover legacy v2");

    // Unknown/legacy delivered_job must stay conservative even on job B Working(2)->Done(3).
    let mut work_b = ready_obs("tab-1", "conv-1", job(9, 2), 2);
    work_b.status = Some(AgentStatus::Working);
    let _ = restarted.evaluate_gate("loop-legacy-1", &work_b);
    assert!(matches!(
        restarted.evaluate_gate("loop-legacy-1", &ready_obs("tab-1", "conv-1", job(9, 2), 3)),
        Ok(GateDecision::Wait { .. })
    ));
}

#[test]
fn barrier_restart_unknown_hold_never_cleared_by_switching_to_job_b() {
    let dir = TempDir::new("barrier-restart-hold");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut eng = LoopEngine::new();
    let a = eng
        .add(&caller(), spec("tab-1", "conv-1", "a2", "one", 60_000), 0)
        .expect("add a2");
    let port = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 100), path.clone());
    port.set_enter_confirm(EnterConfirm::Unknown);
    let mut driver = DaemonLoopDriver::new(eng, Arc::clone(&store) as Arc<dyn LoopStore>);
    let res = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port)
        .expect("deliver unknown");
    assert_eq!(
        res.outcome.attempt.outcome,
        AttemptOutcome::UnknownAfterCrash
    );

    let loaded = FileLoopStore::new(&path).load().expect("reload hold");
    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.snapshot)
        .expect("recover hold");
    let mut work_b = ready_obs("tab-1", "conv-1", job(9, 2), 2);
    work_b.status = Some(AgentStatus::Working);
    let _ = restarted.evaluate_gate(&a.id, &work_b);
    assert!(matches!(
        restarted.evaluate_gate(&a.id, &ready_obs("tab-1", "conv-1", job(9, 2), 3)),
        Ok(GateDecision::Wait { .. })
    ));
}

#[test]
fn barrier_restart_isolates_same_tab_uuid_across_profiles() {
    let dir = TempDir::new("barrier-restart-profile");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let shared_tab = "11111111-1111-4111-8111-111111111111";

    let caller_default = CallerContext {
        channel: "rusterm-test".into(),
        profile: "default".into(),
        verified: true,
    };
    let caller_work = CallerContext {
        channel: "rusterm-test".into(),
        profile: "work".into(),
        verified: true,
    };
    let a = engine
        .add(
            &caller_default,
            NewLoopSpec {
                binding: LoopBinding {
                    channel: "rusterm-test".into(),
                    profile: "default".into(),
                    tab_id: shared_tab.into(),
                    conversation_id: "conv-1".into(),
                },
                label: "default-a".into(),
                prompt: "one".into(),
                interval_ms: 60_000,
            },
            0,
        )
        .expect("add default a");
    let b = engine
        .add(
            &caller_default,
            NewLoopSpec {
                binding: LoopBinding {
                    channel: "rusterm-test".into(),
                    profile: "default".into(),
                    tab_id: shared_tab.into(),
                    conversation_id: "conv-1".into(),
                },
                label: "default-b".into(),
                prompt: "two".into(),
                interval_ms: 60_000,
            },
            0,
        )
        .expect("add default b");
    let w = engine
        .add(
            &caller_work,
            NewLoopSpec {
                binding: LoopBinding {
                    channel: "rusterm-test".into(),
                    profile: "work".into(),
                    tab_id: shared_tab.into(),
                    conversation_id: "conv-1".into(),
                },
                label: "work-w".into(),
                prompt: "three".into(),
                interval_ms: 60_000,
            },
            0,
        )
        .expect("add work w");

    let port = FakeTabPort::new(
        ready_obs(shared_tab, "conv-1", job(5, 1), 100),
        path.clone(),
    );
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
    let res = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port)
        .expect("deliver default a seq 100");
    assert_eq!(res.outcome.attempt.outcome, AttemptOutcome::Delivered);

    let loaded = FileLoopStore::new(&path).load().expect("reload");
    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.snapshot)
        .expect("recover");

    // Profile `default` stays blocked on old Done(100).
    assert!(matches!(
        restarted.evaluate_gate(&b.id, &ready_obs(shared_tab, "conv-1", job(5, 1), 100)),
        Ok(GateDecision::Wait { .. })
    ));

    // Profile `work` with the same tab UUID is completely unaffected.
    let mut work_obs = ready_obs(shared_tab, "conv-1", job(9, 2), 2);
    work_obs.profile = "work".into();
    assert_eq!(
        restarted.evaluate_gate(&w.id, &work_obs),
        Ok(GateDecision::Allow {
            live_job: job(9, 2)
        })
    );
}

#[test]
fn barrier_restart_with_original_loop_a_present_keeps_job_b_barrier_and_after_removing_a() {
    let dir = TempDir::new("barrier-restart-a-present");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");
    let c = engine
        .add(&caller(), spec("tab-1", "conv-1", "c", "three", 60_000), 0)
        .expect("add c");

    // Deliver loop `a` on job A at seq=100, keep `a` in the store.
    let port_a = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 100), path.clone());
    let mut driver1 = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
    let res_a = driver1
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port_a)
        .expect("deliver a on job A seq 100");
    assert_eq!(res_a.outcome.attempt.outcome, AttemptOutcome::Delivered);

    // Restart #1: `a` is still present. Job B sends Working(2)->Done(3) and delivers `b` at seq=3.
    let loaded1 = FileLoopStore::new(&path).load().expect("reload 1");
    let mut eng2 = LoopEngine::new();
    eng2.recover_after_restart(loaded1.snapshot)
        .expect("recover 1");
    let mut work_b = ready_obs("tab-1", "conv-1", job(9, 2), 2);
    work_b.status = Some(AgentStatus::Working);
    let _ = eng2.evaluate_gate(&b.id, &work_b);
    let port_b = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(9, 2), 3), path.clone());
    let mut driver2 = DaemonLoopDriver::new(eng2, Arc::clone(&store) as Arc<dyn LoopStore>);
    let res_b = driver2
        .deliver_due_once(&b.id, AttemptSource::Scheduled, 120_000, &port_b)
        .expect("deliver b on job B seq 3");
    assert_eq!(res_b.outcome.attempt.outcome, AttemptOutcome::Delivered);

    // Restart #2 (with `a` STILL present): B's old Done(3) stays Wait; B's Working(4)->Done(5) Allows.
    let b3_snapshot = FileLoopStore::new(&path)
        .load()
        .expect("reload B3 snapshot")
        .snapshot;
    let mut eng3 = LoopEngine::new();
    eng3.recover_after_restart(b3_snapshot.clone())
        .expect("recover 2 with a present");
    assert!(
        eng3.get(&a.id).is_some(),
        "original loop a must still exist"
    );
    assert!(matches!(
        eng3.evaluate_gate(&c.id, &ready_obs("tab-1", "conv-1", job(9, 2), 3)),
        Ok(GateDecision::Wait { .. })
    ));
    let mut work_b2 = ready_obs("tab-1", "conv-1", job(9, 2), 4);
    work_b2.status = Some(AgentStatus::Working);
    let _ = eng3.evaluate_gate(&c.id, &work_b2);
    assert_eq!(
        eng3.evaluate_gate(&c.id, &ready_obs("tab-1", "conv-1", job(9, 2), 5)),
        Ok(GateDecision::Allow {
            live_job: job(9, 2)
        })
    );

    // From the SAME persisted B3 snapshot: remove `a`, save, reopen.
    // Job A's old seq 100 must NOT pollute B's seq 3 barrier.
    let mut eng_rm = LoopEngine::new();
    eng_rm
        .recover_after_restart(b3_snapshot)
        .expect("recover B3 for remove");
    let _ = eng_rm.remove(&a.id).expect("remove a from B3 state");
    store
        .save(&eng_rm.snapshot())
        .expect("persist B3 without a");

    let loaded3 = FileLoopStore::new(&path).load().expect("reload 3");
    let mut eng4 = LoopEngine::new();
    eng4.recover_after_restart(loaded3.snapshot)
        .expect("recover 3 without a");
    assert!(matches!(
        eng4.evaluate_gate(&c.id, &ready_obs("tab-1", "conv-1", job(9, 2), 3)),
        Ok(GateDecision::Wait { .. })
    ));
    let mut work_b3 = ready_obs("tab-1", "conv-1", job(9, 2), 4);
    work_b3.status = Some(AgentStatus::Working);
    let _ = eng4.evaluate_gate(&c.id, &work_b3);
    assert_eq!(
        eng4.evaluate_gate(&c.id, &ready_obs("tab-1", "conv-1", job(9, 2), 5)),
        Ok(GateDecision::Allow {
            live_job: job(9, 2)
        })
    );
}

#[test]
fn barrier_restart_rejects_scalar_seq_crossover_across_jobs_and_generations() {
    let dir = TempDir::new("barrier-restart-scalar-cross");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

    let port_a = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 100), path.clone());
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
    let res_a = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port_a)
        .expect("deliver a on job A seq 100");
    assert_eq!(res_a.outcome.attempt.outcome, AttemptOutcome::Delivered);
    let baseline = FileLoopStore::new(&path)
        .load()
        .expect("reload baseline")
        .snapshot;

    // Subcase 1: same PGID (9), different generation (2 vs 3).
    // B Working(101) must NOT let C Done(102) pass; C's own Working(103)->Done(104) MUST pass.
    let mut eng1 = LoopEngine::new();
    eng1.recover_after_restart(baseline.clone())
        .expect("recover subcase 1");
    let mut work_b = ready_obs("tab-1", "conv-1", job(9, 2), 101);
    work_b.status = Some(AgentStatus::Working);
    let _ = eng1.evaluate_gate(&b.id, &work_b);
    assert!(matches!(
        eng1.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(9, 3), 102)),
        Ok(GateDecision::Wait { .. })
    ));
    let mut work_c = ready_obs("tab-1", "conv-1", job(9, 3), 103);
    work_c.status = Some(AgentStatus::Working);
    let _ = eng1.evaluate_gate(&b.id, &work_c);
    assert_eq!(
        eng1.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(9, 3), 104)),
        Ok(GateDecision::Allow {
            live_job: job(9, 3)
        })
    );

    // Subcase 2: different PGID (9 vs 11).
    // B Working(101) must NOT let D Done(102) pass; D's own Working(103)->Done(104) MUST pass.
    let mut eng2 = LoopEngine::new();
    eng2.recover_after_restart(baseline.clone())
        .expect("recover subcase 2");
    let _ = eng2.evaluate_gate(&b.id, &work_b);
    assert!(matches!(
        eng2.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(11, 4), 102)),
        Ok(GateDecision::Wait { .. })
    ));
    let mut work_d = ready_obs("tab-1", "conv-1", job(11, 4), 103);
    work_d.status = Some(AgentStatus::Working);
    let _ = eng2.evaluate_gate(&b.id, &work_d);
    assert_eq!(
        eng2.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(11, 4), 104)),
        Ok(GateDecision::Allow {
            live_job: job(11, 4)
        })
    );

    // Subcase 3: B Working(101) must NOT unlock job A's old Done(100) or Done(102).
    let mut eng3 = LoopEngine::new();
    eng3.recover_after_restart(baseline)
        .expect("recover subcase 3");
    let _ = eng3.evaluate_gate(&b.id, &work_b);
    assert!(matches!(
        eng3.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 100)),
        Ok(GateDecision::Wait { .. })
    ));
    assert!(matches!(
        eng3.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 102)),
        Ok(GateDecision::Wait { .. })
    ));
}

#[test]
fn barrier_legacy_missing_delivered_job_rejects_crossover_and_allows_same_job_sequence() {
    use std::os::unix::fs::OpenOptionsExt;

    let dir = TempDir::new("barrier-legacy-cross");
    let path = dir.path().join("loops.json");
    let legacy = serde_json::json!({
        "version": 2,
        "records": [{
            "id": "loop-legacy-cross",
            "binding": {
                "channel": "rusterm-test",
                "profile": "default",
                "tab_id": "tab-1",
                "conversation_id": "conv-1"
            },
            "label": "legacy-cross",
            "prompt": "hello",
            "interval_ms": 60000,
            "next_due_ms": 60000,
            "orig_due_ms": null,
            "missed_count": 0,
            "waiting_reason": null,
            "paused_individual": false,
            "paused_by_global": false,
            "pending_review": false,
            "last_delivered_report_seq": 100,
            "attempts": []
        }],
        "tab_holds": [],
        "tab_barriers": [{
            "channel": "rusterm-test",
            "profile": "default",
            "tab_id": "tab-1",
            "delivered_report_seq": 100
        }]
    });
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .expect("create 0600 legacy store");
    std::io::Write::write_all(
        &mut file,
        serde_json::to_string(&legacy).unwrap().as_bytes(),
    )
    .expect("write legacy");
    drop(file);

    let loaded = FileLoopStore::new(&path).load().expect("load legacy");
    let mut eng = LoopEngine::new();
    eng.recover_after_restart(loaded.snapshot)
        .expect("recover legacy");

    // Job B Working(101) must NOT unlock C Done(102) (same PGID different gen) or D Done(102).
    let mut work_b = ready_obs("tab-1", "conv-1", job(9, 2), 101);
    work_b.status = Some(AgentStatus::Working);
    let _ = eng.evaluate_gate("loop-legacy-cross", &work_b);
    assert!(matches!(
        eng.evaluate_gate(
            "loop-legacy-cross",
            &ready_obs("tab-1", "conv-1", job(9, 3), 102)
        ),
        Ok(GateDecision::Wait { .. })
    ));
    assert!(matches!(
        eng.evaluate_gate(
            "loop-legacy-cross",
            &ready_obs("tab-1", "conv-1", job(11, 4), 102)
        ),
        Ok(GateDecision::Wait { .. })
    ));

    // Only a complete fresh Working(103) -> Done(104) on the SAME job/gen unlocks (staying > 100).
    let mut work_c = ready_obs("tab-1", "conv-1", job(9, 3), 103);
    work_c.status = Some(AgentStatus::Working);
    let _ = eng.evaluate_gate("loop-legacy-cross", &work_c);
    assert_eq!(
        eng.evaluate_gate(
            "loop-legacy-cross",
            &ready_obs("tab-1", "conv-1", job(9, 3), 104)
        ),
        Ok(GateDecision::Allow {
            live_job: job(9, 3)
        })
    );
}

#[test]
fn barrier_mark_sent_at_new_seq_clears_prior_working_before_and_after_restart() {
    let dir = TempDir::new("barrier-mark-sent-new-seq");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

    // Step 1: deliver `a` on job A at seq=100.
    let port_100 = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 100), path.clone());
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
    let r1 = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port_100)
        .expect("deliver a seq 100");
    assert_eq!(r1.outcome.attempt.outcome, AttemptOutcome::Delivered);

    // Step 2: observe fresh A Working(101) -> Done(102).
    let mut work_101 = ready_obs("tab-1", "conv-1", job(5, 1), 101);
    work_101.status = Some(AgentStatus::Working);
    let _ = driver.engine_mut().evaluate_gate(&b.id, &work_101);
    assert_eq!(
        driver
            .engine()
            .evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 102)),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        }),
        "precondition: A Working(101)->Done(102) must unlock before unknown attempt"
    );

    // Step 3: new attempt on `b` at A seq=102 ends UnknownAfterCrash; user chooses MarkSent.
    let port_102 = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 102), path.clone());
    port_102.set_enter_confirm(EnterConfirm::Unknown);
    let r2 = driver
        .deliver_due_once(&b.id, AttemptSource::Scheduled, 120_000, &port_102)
        .expect("deliver b unknown at 102");
    assert_eq!(
        r2.outcome.attempt.outcome,
        AttemptOutcome::UnknownAfterCrash
    );

    driver
        .resolve_unknown_and_save(&b.id, UnknownResolution::MarkSent, 121_000)
        .expect("resolve MarkSent at 102");

    // In-memory: old Done(102) MUST stay Wait (prior Working(101) cleared).
    assert!(matches!(
        driver
            .engine()
            .evaluate_gate(&a.id, &ready_obs("tab-1", "conv-1", job(5, 1), 102)),
        Ok(GateDecision::Wait { .. })
    ));

    // After restart: old Done(102) MUST stay Wait; only fresh Working(103)->Done(104) unlocks.
    let loaded = FileLoopStore::new(&path).load().expect("reload");
    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.snapshot)
        .expect("recover");
    assert!(matches!(
        restarted.evaluate_gate(&a.id, &ready_obs("tab-1", "conv-1", job(5, 1), 102)),
        Ok(GateDecision::Wait { .. })
    ));
    let mut work_103 = ready_obs("tab-1", "conv-1", job(5, 1), 103);
    work_103.status = Some(AgentStatus::Working);
    let _ = restarted.evaluate_gate(&a.id, &work_103);
    assert_eq!(
        restarted.evaluate_gate(&a.id, &ready_obs("tab-1", "conv-1", job(5, 1), 104)),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        })
    );
}

#[test]
fn barrier_legacy_without_tab_barriers_takes_max_record_seq_regardless_of_order() {
    use std::os::unix::fs::OpenOptionsExt;

    let make_rec = |id: &str, seq: u64| {
        serde_json::json!({
            "id": id,
            "binding": {
                "channel": "rusterm-test",
                "profile": "default",
                "tab_id": "tab-1",
                "conversation_id": "conv-1"
            },
            "label": id,
            "prompt": "hello",
            "interval_ms": 60000,
            "next_due_ms": 60000,
            "orig_due_ms": null,
            "missed_count": 0,
            "waiting_reason": null,
            "paused_individual": false,
            "paused_by_global": false,
            "pending_review": false,
            "last_delivered_report_seq": seq,
            "attempts": []
        })
    };

    for (tag, records) in [
        (
            "low-first",
            vec![make_rec("r-10", 10), make_rec("r-100", 100)],
        ),
        (
            "high-first",
            vec![make_rec("r-100", 100), make_rec("r-10", 10)],
        ),
    ] {
        let dir = TempDir::new(tag);
        let path = dir.path().join("loops.json");
        let snap = serde_json::json!({
            "version": 2,
            "records": records,
            "tab_holds": [],
            "tab_barriers": []
        });
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .expect("create 0600 legacy no-barrier store");
        std::io::Write::write_all(&mut file, serde_json::to_string(&snap).unwrap().as_bytes())
            .expect("write legacy");
        drop(file);

        let loaded = FileLoopStore::new(&path).load().expect("load legacy");
        let mut eng = LoopEngine::new();
        eng.recover_after_restart(loaded.snapshot)
            .expect("recover legacy");

        // Must take max(10, 100) == 100 regardless of record order:
        // Working(11)->Done(12) MUST stay Wait!
        let mut work_11 = ready_obs("tab-1", "conv-1", job(5, 1), 11);
        work_11.status = Some(AgentStatus::Working);
        let _ = eng.evaluate_gate("r-10", &work_11);
        assert!(
            matches!(
                eng.evaluate_gate("r-10", &ready_obs("tab-1", "conv-1", job(5, 1), 12)),
                Ok(GateDecision::Wait { .. })
            ),
            "order {tag}: must take max legacy record seq 100 (Working 11 -> Done 12 stays Wait)"
        );

        // Fresh Working(101)->Done(102) MUST Allow.
        let mut work_101 = ready_obs("tab-1", "conv-1", job(5, 1), 101);
        work_101.status = Some(AgentStatus::Working);
        let _ = eng.evaluate_gate("r-10", &work_101);
        assert_eq!(
            eng.evaluate_gate("r-10", &ready_obs("tab-1", "conv-1", job(5, 1), 102)),
            Ok(GateDecision::Allow {
                live_job: job(5, 1)
            })
        );
    }
}

#[test]
fn barrier_resolve_tab_hold_mark_sent_after_removing_record_clears_prior_working() {
    let dir = TempDir::new("barrier-resolve-hold-removed");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

    // Deliver `a` on job A seq=100.
    let port_100 = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 100), path.clone());
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
    let r1 = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port_100)
        .expect("deliver a seq 100");
    assert_eq!(r1.outcome.attempt.outcome, AttemptOutcome::Delivered);

    // Observe fresh A Working(101) -> Done(102).
    let mut work_101 = ready_obs("tab-1", "conv-1", job(5, 1), 101);
    work_101.status = Some(AgentStatus::Working);
    let _ = driver.engine_mut().evaluate_gate(&b.id, &work_101);
    assert_eq!(
        driver
            .engine()
            .evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 102)),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        })
    );

    // Unknown attempt on `b` at 102, then remove `b`, leaving a tab-level hold with no pending record.
    let port_102 = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 102), path.clone());
    port_102.set_enter_confirm(EnterConfirm::Unknown);
    let r2 = driver
        .deliver_due_once(&b.id, AttemptSource::Scheduled, 120_000, &port_102)
        .expect("deliver b unknown at 102");
    assert_eq!(
        r2.outcome.attempt.outcome,
        AttemptOutcome::UnknownAfterCrash
    );
    let _ = driver
        .engine_mut()
        .remove(&b.id)
        .expect("remove b leaving tab hold");

    // Resolve the orphaned tab hold as MarkSent: prior Working(101) MUST NOT stay reusable!
    driver
        .engine_mut()
        .resolve_tab_hold(&caller(), "tab-1", UnknownResolution::MarkSent, 121_000)
        .expect("resolve orphaned tab hold as MarkSent");
    assert!(
        matches!(
            driver
                .engine()
                .evaluate_gate(&a.id, &ready_obs("tab-1", "conv-1", job(5, 1), 102)),
            Ok(GateDecision::Wait { .. })
        ),
        "resolve_tab_hold(MarkSent) after removing record must clear prior Working evidence"
    );

    // Only a fresh Working(103)->Done(104) unlocks.
    let mut work_103 = ready_obs("tab-1", "conv-1", job(5, 1), 103);
    work_103.status = Some(AgentStatus::Working);
    let _ = driver.engine_mut().evaluate_gate(&a.id, &work_103);
    assert_eq!(
        driver
            .engine()
            .evaluate_gate(&a.id, &ready_obs("tab-1", "conv-1", job(5, 1), 104)),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        })
    );
}

#[test]
fn barrier_mark_sent_at_102_blocks_replayed_old_working_101_done_102_before_and_after_restart() {
    let dir = TempDir::new("barrier-mark-sent-replay-101");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

    // Step 1: deliver `a` on job A at seq=100.
    let port_100 = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 100), path.clone());
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
    let r1 = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port_100)
        .expect("deliver a seq 100");
    assert_eq!(r1.outcome.attempt.outcome, AttemptOutcome::Delivered);

    // Step 2: prove A Working(101) is Wait and A Done(102) is Allow before `b` turns Unknown at 102.
    let mut work_101 = ready_obs("tab-1", "conv-1", job(5, 1), 101);
    work_101.status = Some(AgentStatus::Working);
    assert!(matches!(
        driver.engine_mut().evaluate_gate(&b.id, &work_101),
        Ok(GateDecision::Wait { .. })
    ));
    assert_eq!(
        driver
            .engine()
            .evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 102)),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        }),
        "precondition: A Working(101)->Done(102) must unlock before unknown attempt"
    );

    // Unknown attempt on `b` at job A seq=102, resolve as MarkSent.
    let port_102 = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 102), path.clone());
    port_102.set_enter_confirm(EnterConfirm::Unknown);
    let r2 = driver
        .deliver_due_once(&b.id, AttemptSource::Scheduled, 120_000, &port_102)
        .expect("deliver b unknown at 102");
    assert_eq!(
        r2.outcome.attempt.outcome,
        AttemptOutcome::UnknownAfterCrash
    );
    driver
        .resolve_unknown_and_save(&b.id, UnknownResolution::MarkSent, 121_000)
        .expect("resolve MarkSent at 102");

    // In-memory: replaying old Working(101)->Done(102) MUST stay Wait
    // (proving baseline moved to 102, not merely clearing Working with baseline 100).
    let _ = driver.engine_mut().evaluate_gate(&a.id, &work_101);
    assert!(
        matches!(
            driver
                .engine()
                .evaluate_gate(&a.id, &ready_obs("tab-1", "conv-1", job(5, 1), 102)),
            Ok(GateDecision::Wait { .. })
        ),
        "MarkSent at 102 must reject replayed Working(101)->Done(102) in memory"
    );

    // After restart: replaying old Working(101)->Done(102) MUST still stay Wait;
    // only fresh Working(103)->Done(104) unlocks.
    let loaded = FileLoopStore::new(&path).load().expect("reload");
    let mut restarted = LoopEngine::new();
    restarted
        .recover_after_restart(loaded.snapshot)
        .expect("recover");
    let _ = restarted.evaluate_gate(&a.id, &work_101);
    assert!(
        matches!(
            restarted.evaluate_gate(&a.id, &ready_obs("tab-1", "conv-1", job(5, 1), 102)),
            Ok(GateDecision::Wait { .. })
        ),
        "MarkSent at 102 must reject replayed Working(101)->Done(102) after restart"
    );
    let mut work_103 = ready_obs("tab-1", "conv-1", job(5, 1), 103);
    work_103.status = Some(AgentStatus::Working);
    let _ = restarted.evaluate_gate(&a.id, &work_103);
    assert_eq!(
        restarted.evaluate_gate(&a.id, &ready_obs("tab-1", "conv-1", job(5, 1), 104)),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        })
    );
}

#[test]
fn barrier_resolve_tab_hold_mark_sent_after_remove_save_reload_blocks_old_working_101_done_102() {
    let dir = TempDir::new("barrier-hold-remove-reload-101");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

    // Step 1: deliver `a` on job A at seq=100.
    let port_100 = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 100), path.clone());
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
    let r1 = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port_100)
        .expect("deliver a seq 100");
    assert_eq!(r1.outcome.attempt.outcome, AttemptOutcome::Delivered);

    // Step 2: prove A Working(101) is Wait and A Done(102) is Allow before `b` turns Unknown at 102.
    let mut work_101 = ready_obs("tab-1", "conv-1", job(5, 1), 101);
    work_101.status = Some(AgentStatus::Working);
    assert!(matches!(
        driver.engine_mut().evaluate_gate(&b.id, &work_101),
        Ok(GateDecision::Wait { .. })
    ));
    assert_eq!(
        driver
            .engine()
            .evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 102)),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        }),
        "precondition: A Working(101)->Done(102) must unlock before unknown attempt"
    );

    // Unknown attempt on `b` at job A seq=102, remove `b`, persist, and reload #1.
    let port_102 = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 102), path.clone());
    port_102.set_enter_confirm(EnterConfirm::Unknown);
    let r2 = driver
        .deliver_due_once(&b.id, AttemptSource::Scheduled, 120_000, &port_102)
        .expect("deliver b unknown at 102");
    assert_eq!(
        r2.outcome.attempt.outcome,
        AttemptOutcome::UnknownAfterCrash
    );
    let _ = driver
        .engine_mut()
        .remove(&b.id)
        .expect("remove unknown loop b");
    store
        .save(&driver.engine().snapshot())
        .expect("save orphaned tab hold");

    let loaded1 = FileLoopStore::new(&path).load().expect("reload #1");
    let mut eng2 = LoopEngine::new();
    eng2.recover_after_restart(loaded1.snapshot)
        .expect("recover #1");
    assert_eq!(eng2.tab_holds().len(), 1);

    // Step 3: resolve orphaned tab hold as MarkSent, save, and reload #2.
    eng2.resolve_tab_hold(&caller(), "tab-1", UnknownResolution::MarkSent, 121_000)
        .expect("resolve orphaned hold MarkSent");
    store
        .save(&eng2.snapshot())
        .expect("save after resolve_tab_hold MarkSent");

    let _ = eng2.evaluate_gate(&a.id, &work_101);
    assert!(
        matches!(
            eng2.evaluate_gate(&a.id, &ready_obs("tab-1", "conv-1", job(5, 1), 102)),
            Ok(GateDecision::Wait { .. })
        ),
        "resolve_tab_hold(MarkSent) must reject replayed Working(101)->Done(102) in memory"
    );

    let loaded2 = FileLoopStore::new(&path).load().expect("reload #2");
    let mut eng3 = LoopEngine::new();
    eng3.recover_after_restart(loaded2.snapshot)
        .expect("recover #2");
    let _ = eng3.evaluate_gate(&a.id, &work_101);
    assert!(
        matches!(
            eng3.evaluate_gate(&a.id, &ready_obs("tab-1", "conv-1", job(5, 1), 102)),
            Ok(GateDecision::Wait { .. })
        ),
        "resolve_tab_hold(MarkSent) must reject replayed Working(101)->Done(102) after reload #2"
    );
    let mut work_103 = ready_obs("tab-1", "conv-1", job(5, 1), 103);
    work_103.status = Some(AgentStatus::Working);
    let _ = eng3.evaluate_gate(&a.id, &work_103);
    assert_eq!(
        eng3.evaluate_gate(&a.id, &ready_obs("tab-1", "conv-1", job(5, 1), 104)),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        })
    );
}

#[test]
fn barrier_mark_not_sent_after_completed_a_barrier_allows_new_job_bare_done_and_persists() {
    let dir = TempDir::new("barrier-mark-not-sent");
    let path = dir.path().join("loops.json");
    let store = Arc::new(FileLoopStore::new(&path));
    let mut engine = LoopEngine::new();
    let a = engine
        .add(&caller(), spec("tab-1", "conv-1", "a", "one", 60_000), 0)
        .expect("add a");
    let b = engine
        .add(&caller(), spec("tab-1", "conv-1", "b", "two", 60_000), 0)
        .expect("add b");

    // Step 1: deliver `a` on job A at seq=1.
    let port_a = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 1), path.clone());
    let mut driver = DaemonLoopDriver::new(engine, Arc::clone(&store) as Arc<dyn LoopStore>);
    let r1 = driver
        .deliver_due_once(&a.id, AttemptSource::Scheduled, 60_000, &port_a)
        .expect("deliver a seq 1");
    assert_eq!(r1.outcome.attempt.outcome, AttemptOutcome::Delivered);

    // Step 2: prove A's barrier is genuinely satisfied via Working(2) -> Wait, Done(3) -> Allow.
    let mut work_2 = ready_obs("tab-1", "conv-1", job(5, 1), 2);
    work_2.status = Some(AgentStatus::Working);
    assert!(matches!(
        driver.engine_mut().evaluate_gate(&b.id, &work_2),
        Ok(GateDecision::Wait { .. })
    ));
    assert_eq!(
        driver
            .engine()
            .evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 1), 3)),
        Ok(GateDecision::Allow {
            live_job: job(5, 1)
        })
    );

    // Step 3: new attempt on `b` sees foreground switch to job B (5, 2) mid-flight -> UnknownAfterCrash.
    let port_b = FakeTabPort::new(ready_obs("tab-1", "conv-1", job(5, 1), 3), path.clone());
    let port_hook = port_b.clone();
    let r2 = driver
        .deliver_due_once_with_hook(
            &b.id,
            AttemptSource::Scheduled,
            120_000,
            &port_b,
            move |_eng, _p| {
                port_hook.set_live_job(job(5, 2));
            },
        )
        .expect("deliver b unknown after job gen switch");
    assert_eq!(
        r2.outcome.attempt.outcome,
        AttemptOutcome::UnknownAfterCrash
    );

    // Step 4: save/reload #1, resolve as MarkNotSent, save/reload #2.
    let loaded1 = FileLoopStore::new(&path).load().expect("reload #1");
    let mut eng2 = LoopEngine::new();
    eng2.recover_after_restart(loaded1.snapshot)
        .expect("recover #1");
    eng2.resolve_unknown(&b.id, UnknownResolution::MarkNotSent, 121_000)
        .expect("resolve MarkNotSent");
    store
        .save(&eng2.snapshot())
        .expect("save after MarkNotSent");

    let loaded2 = FileLoopStore::new(&path).load().expect("reload #2");
    let mut eng3 = LoopEngine::new();
    eng3.recover_after_restart(loaded2.snapshot)
        .expect("recover #2");
    assert_eq!(
        eng3.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 2), 1)),
        Ok(GateDecision::Allow {
            live_job: job(5, 2)
        }),
        "after A's barrier completed and unknown attempt was resolved MarkNotSent, new job B bare Done(1) must be allowed"
    );

    // Persist and reload #3: allowance must remain stable.
    store.save(&eng3.snapshot()).expect("save #3");
    let loaded3 = FileLoopStore::new(&path).load().expect("reload #3");
    let mut eng4 = LoopEngine::new();
    eng4.recover_after_restart(loaded3.snapshot)
        .expect("recover #3");
    assert_eq!(
        eng4.evaluate_gate(&b.id, &ready_obs("tab-1", "conv-1", job(5, 2), 1)),
        Ok(GateDecision::Allow {
            live_job: job(5, 2)
        })
    );
}
