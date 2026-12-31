//! RED tests verifying that distinct profiles sharing the exact same 36-char
//! tab UUID are strictly isolated across `LoopEngine` `on_tick`, per-tab limits
//! (`add`/`restore`), active delivery tickets, turn barriers, and `pause`/`remove`
//! (`#398` / `#507`).
//!
//! Purely synthetic in-memory tests; follows `docs/test-homes.md` via
//! `tests/support/home.rs`. Zero real endpoints, sockets, agents, or sleeps.

#[path = "support/home.rs"]
mod home;

use rusterm::loops::{
    AgentStatus, AttemptOutcome, AttemptSource, BoxState, CallerContext, EnterConfirm,
    FileLoopStore, GateDecision, JobIdentity, LoopBinding, LoopEngine, LoopError, LoopRecord,
    LoopSnapshot, LoopStore, NewLoopSpec, PreEnterObservation, QuestionState, SnapshotLoadResult,
    TabObservation, MAX_LOOPS_PER_TAB, MIN_INTERVAL_MS,
};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const CHANNEL: &str = "rusterm";
const PROFILE_A: &str = "default";
const PROFILE_B: &str = "11111111111111111111111111111111";
const SHARED_TAB: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

#[derive(Clone, Default)]
struct MemoryStore {
    last: Arc<Mutex<Option<LoopSnapshot>>>,
}

impl LoopStore for MemoryStore {
    fn save(&self, snapshot: &LoopSnapshot) -> Result<(), LoopError> {
        *self.last.lock().expect("lock") = Some(snapshot.clone());
        Ok(())
    }

    fn load(&self) -> Result<SnapshotLoadResult, LoopError> {
        Ok(SnapshotLoadResult {
            snapshot: self
                .last
                .lock()
                .expect("lock")
                .clone()
                .unwrap_or_else(|| LoopSnapshot {
                    version: 2,
                    ..LoopSnapshot::default()
                }),
            corrupt_backup: None,
            warning: None,
        })
    }
}

fn caller(profile: &str) -> CallerContext {
    CallerContext {
        channel: CHANNEL.into(),
        profile: profile.into(),
        verified: true,
    }
}

fn spec(profile: &str, conv: &str, label: &str) -> NewLoopSpec {
    NewLoopSpec {
        binding: LoopBinding {
            channel: CHANNEL.into(),
            profile: profile.into(),
            tab_id: SHARED_TAB.into(),
            conversation_id: conv.into(),
        },
        label: label.into(),
        prompt: format!("prompt-{label}"),
        interval_ms: MIN_INTERVAL_MS,
    }
}

fn obs(profile: &str, numeric_session_id: u64, conv: &str, report_seq: u64) -> TabObservation {
    TabObservation {
        channel: CHANNEL.into(),
        profile: profile.into(),
        tab_id: SHARED_TAB.into(),
        numeric_session_id,
        conversation_id: Some(conv.into()),
        live_job: Some(JobIdentity {
            job_id: 100 + numeric_session_id as u32,
            generation: 1,
        }),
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
        last_human_key_age_ms: None,
        daemon_supports_gate: true,
    }
}

fn pre_enter(profile: &str, conv: &str, live_job: JobIdentity) -> PreEnterObservation {
    PreEnterObservation {
        channel: CHANNEL.into(),
        profile: profile.into(),
        tab_id: SHARED_TAB.into(),
        conversation_id: Some(conv.into()),
        live_job: Some(live_job),
        pasted_text_matches_verbatim: true,
        new_prompt_or_menu_or_shell: false,
    }
}

#[test]
fn on_tick_same_tab_uuid_different_profile_does_not_stop_or_mutate_other_profile() {
    let mut engine = LoopEngine::new();
    let rec_a = engine
        .add(&caller(PROFILE_A), spec(PROFILE_A, "conv-a", "a"), 0)
        .expect("add A");
    let rec_b = engine
        .add(&caller(PROFILE_B), spec(PROFILE_B, "conv-b", "b"), 0)
        .expect("add B");

    // 1. Healthy tick for Profile A must only decide rec_a, never rec_b.
    let obs_a = obs(PROFILE_A, 1, "conv-a", 10);
    let decisions = engine.on_tick(MIN_INTERVAL_MS, &obs_a).expect("tick A");
    assert_eq!(
        decisions.len(),
        1,
        "Profile A observation must NOT evaluate Profile B record sharing the same tab UUID (got {decisions:?})"
    );
    assert_eq!(decisions[0].0, rec_a.id);
    assert!(matches!(decisions[0].1, GateDecision::Allow { .. }));
    let b_after_allow = engine.get(&rec_b.id).expect("rec_b exists");
    assert!(!b_after_allow.paused_individual);
    assert!(!b_after_allow.paused_by_global);
    assert!(!b_after_allow.pending_review);
    assert_eq!(b_after_allow.missed_count, 0);
    assert_eq!(b_after_allow.orig_due_ms, None);
    assert_eq!(b_after_allow.waiting_reason, None);
    assert!(b_after_allow.attempts.is_empty());

    // 2. Blocked tick for Profile A (draft text) must NOT increment missed_count
    //    or set waiting_reason/orig_due_ms on Profile B.
    let mut obs_a_draft = obs(PROFILE_A, 1, "conv-a", 11);
    obs_a_draft.box_state = BoxState::Draft("user draft".into());
    let draft_decisions = engine
        .on_tick(MIN_INTERVAL_MS, &obs_a_draft)
        .expect("tick A draft");
    assert_eq!(draft_decisions.len(), 1);
    assert_eq!(draft_decisions[0].0, rec_a.id);
    assert!(matches!(draft_decisions[0].1, GateDecision::Wait { .. }));
    let b_after_draft = engine.get(&rec_b.id).expect("rec_b exists");
    assert_eq!(b_after_draft.missed_count, 0);
    assert_eq!(b_after_draft.orig_due_ms, None);
    assert_eq!(b_after_draft.waiting_reason, None);

    // 3. Conversation change on Profile A MUST stop rec_a, leaving rec_b untouched.
    let obs_a_switched = obs(PROFILE_A, 1, "conv-a-switched", 12);
    let stop_decisions = engine
        .on_tick(MIN_INTERVAL_MS, &obs_a_switched)
        .expect("tick A switched");
    assert_eq!(stop_decisions.len(), 1);
    assert_eq!(stop_decisions[0].0, rec_a.id);
    assert!(matches!(stop_decisions[0].1, GateDecision::Stop { .. }));
    assert!(engine.get(&rec_a.id).expect("rec_a").paused_individual);
    let b_after_stop = engine.get(&rec_b.id).expect("rec_b exists");
    assert!(!b_after_stop.paused_individual);
    assert_eq!(b_after_stop.missed_count, 0);
    assert_eq!(b_after_stop.orig_due_ms, None);
    assert_eq!(b_after_stop.waiting_reason, None);
}

#[test]
fn add_and_restore_count_max_loops_per_profile_tab_independently() {
    let mut engine = LoopEngine::new();
    for i in 0..MAX_LOOPS_PER_TAB {
        engine
            .add(
                &caller(PROFILE_A),
                spec(PROFILE_A, "conv-a", &format!("a-{i}")),
                0,
            )
            .expect("add A within cap");
    }
    assert_eq!(
        engine.add(&caller(PROFILE_A), spec(PROFILE_A, "conv-a", "a-over"), 0),
        Err(LoopError::TooManyLoopsOnTab),
        "Profile A 21st loop on SHARED_TAB must hit per-tab cap"
    );

    let rec_b = engine
        .add(&caller(PROFILE_B), spec(PROFILE_B, "conv-b", "b-0"), 0)
        .expect("Profile B sharing the same tab UUID must have its own independent cap");
    let removed_b = engine.remove(&rec_b.id).expect("remove B");
    engine
        .restore(removed_b, 1_000)
        .expect("restore B must NOT be blocked by Profile A's 20 loops on the same tab UUID");
}

#[test]
fn active_delivery_ticket_and_barrier_are_isolated_per_profile_on_same_tab_uuid() {
    let mut engine = LoopEngine::new();
    let store = MemoryStore::default();
    let rec_a = engine
        .add(&caller(PROFILE_A), spec(PROFILE_A, "conv-a", "a"), 0)
        .expect("add A");
    let rec_b = engine
        .add(&caller(PROFILE_B), spec(PROFILE_B, "conv-b", "b"), 0)
        .expect("add B");

    let obs_a = obs(PROFILE_A, 1, "conv-a", 10);
    let obs_b = obs(PROFILE_B, 2, "conv-b", 5);

    let ticket_a = engine
        .begin_delivery(
            &rec_a.id,
            AttemptSource::Scheduled,
            &obs_a,
            MIN_INTERVAL_MS,
            &store,
        )
        .expect("begin delivery A");
    let ticket_b = engine
        .begin_delivery(
            &rec_b.id,
            AttemptSource::Scheduled,
            &obs_b,
            MIN_INTERVAL_MS,
            &store,
        )
        .expect("active ticket for Profile A must NOT reject Profile B sharing the same tab UUID");

    let job_a = obs_a.live_job.expect("job_a");
    let job_b = obs_b.live_job.expect("job_b");
    let out_a = engine
        .finish_delivery_with_confirm(
            ticket_a,
            &pre_enter(PROFILE_A, "conv-a", job_a),
            true,
            Vec::new(),
            MIN_INTERVAL_MS,
            &store,
            || EnterConfirm::Confirmed,
        )
        .expect("finish A");
    let out_b = engine
        .finish_delivery_with_confirm(
            ticket_b,
            &pre_enter(PROFILE_B, "conv-b", job_b),
            true,
            Vec::new(),
            MIN_INTERVAL_MS,
            &store,
            || EnterConfirm::Confirmed,
        )
        .expect("finish B");

    assert_eq!(out_a.attempt.outcome, AttemptOutcome::Delivered);
    assert_eq!(out_b.attempt.outcome, AttemptOutcome::Delivered);

    let snap = engine.snapshot();
    let barrier_a = snap
        .tab_barriers
        .iter()
        .find(|b| b.profile == PROFILE_A && b.tab_id == SHARED_TAB)
        .expect("barrier A");
    let barrier_b = snap
        .tab_barriers
        .iter()
        .find(|b| b.profile == PROFILE_B && b.tab_id == SHARED_TAB)
        .expect("barrier B");
    assert_eq!(barrier_a.delivered_report_seq, 10);
    assert_eq!(barrier_b.delivered_report_seq, 5);
}

#[test]
fn pause_and_remove_affect_only_target_profile_loop_on_same_tab_uuid() {
    let mut engine = LoopEngine::new();
    let store = MemoryStore::default();
    let rec_a = engine
        .add(&caller(PROFILE_A), spec(PROFILE_A, "conv-a", "a"), 0)
        .expect("add A");
    let rec_b = engine
        .add(&caller(PROFILE_B), spec(PROFILE_B, "conv-b", "b"), 0)
        .expect("add B");

    let obs_b = obs(PROFILE_B, 2, "conv-b", 7);
    let ticket_b = engine
        .begin_delivery(
            &rec_b.id,
            AttemptSource::Scheduled,
            &obs_b,
            MIN_INTERVAL_MS,
            &store,
        )
        .expect("begin delivery B");

    engine.pause(&rec_a.id).expect("pause A");
    let _ = engine.remove(&rec_a.id).expect("remove A");

    assert!(engine.get(&rec_a.id).is_none());
    let b_state = engine.get(&rec_b.id).expect("rec_b must remain");
    assert!(!b_state.paused_individual);

    let out_b = engine
        .finish_delivery_with_confirm(
            ticket_b,
            &pre_enter(PROFILE_B, "conv-b", obs_b.live_job.expect("job_b")),
            true,
            Vec::new(),
            MIN_INTERVAL_MS,
            &store,
            || EnterConfirm::Confirmed,
        )
        .expect("finish B must not be invalidated by pause/remove of Profile A");
    assert_eq!(out_b.attempt.outcome, AttemptOutcome::Delivered);
}

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct PrivateDir(PathBuf);

impl PrivateDir {
    fn new(label: &str) -> Self {
        let dir = (0..64)
            .find_map(|_| {
                let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
                let d = PathBuf::from(format!("/tmp/lpi-{}-{label}-{n}", std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&d) {
                    Ok(()) => Some(d),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create 0700 dir failed: {e}"),
                }
            })
            .expect("allocate unique /tmp dir within 64 attempts");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_0600_new(path: &Path, bytes: &[u8]) {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .expect("create_new 0600 file");
    f.write_all(bytes).expect("write 0600 file");
}

#[test]
fn restore_b_succeeds_after_a_fills_same_tab_uuid_to_cap() {
    let mut engine = LoopEngine::new();
    let rec_b = engine
        .add(&caller(PROFILE_B), spec(PROFILE_B, "conv-b", "b-0"), 0)
        .expect("add B on empty engine");
    let removed_b = engine.remove(&rec_b.id).expect("remove B");

    for i in 0..MAX_LOOPS_PER_TAB {
        engine
            .add(
                &caller(PROFILE_A),
                spec(PROFILE_A, "conv-a", &format!("a-{i}")),
                0,
            )
            .expect("add A within cap");
    }

    engine
        .restore(removed_b, 1_000)
        .expect("restore(B) must succeed even when Profile A already has 20 loops on SHARED_TAB");
}

fn build_21_unique_records() -> Vec<LoopRecord> {
    let mut engine_a = LoopEngine::new();
    let mut records: Vec<LoopRecord> = Vec::with_capacity(MAX_LOOPS_PER_TAB + 1);
    for i in 0..MAX_LOOPS_PER_TAB {
        let mut r = engine_a
            .add(
                &caller(PROFILE_A),
                spec(PROFILE_A, "conv-a", &format!("a-{i}")),
                0,
            )
            .expect("add A record");
        r.id = format!("loop-a-{i}");
        assert!(r.attempts.is_empty());
        records.push(r);
    }

    let mut engine_b = LoopEngine::new();
    let mut rec_b = engine_b
        .add(&caller(PROFILE_B), spec(PROFILE_B, "conv-b", "b-0"), 0)
        .expect("add B record");
    rec_b.id = "loop-b-0".into();
    assert!(rec_b.attempts.is_empty());
    records.push(rec_b);
    records
}

#[test]
fn load_and_recover_21_records_across_two_profiles_sharing_tab_uuid() {
    let records = build_21_unique_records();
    assert_eq!(records.len(), MAX_LOOPS_PER_TAB + 1);

    // 1. v1 bare Vec<LoopRecord>
    let dir_v1 = PrivateDir::new("v1");
    let path_v1 = dir_v1.path().join("loops.json");
    let bytes_v1 = serde_json::to_vec(&records).expect("serialize v1 bare Vec");
    write_0600_new(&path_v1, &bytes_v1);
    let loaded_v1 = FileLoopStore::new(&path_v1)
        .load()
        .expect("v1 bare Vec with 20(A)+1(B) on same UUID must load cleanly");
    assert_eq!(loaded_v1.snapshot.version, 1, "must preserve v1 version");
    assert_eq!(loaded_v1.snapshot.records.len(), MAX_LOOPS_PER_TAB + 1);
    assert!(
        loaded_v1.corrupt_backup.is_none(),
        "valid 21-record v1 file must NOT be backed up as corrupt"
    );
    assert_eq!(
        fs::read(&path_v1).expect("read v1 after"),
        bytes_v1,
        "valid v1 file bytes must stay untouched"
    );
    let mut engine_v1 = LoopEngine::new();
    engine_v1
        .recover_after_restart(loaded_v1.snapshot)
        .expect("recover_after_restart must accept 20(A)+1(B) v1 snapshot");
    assert_eq!(engine_v1.list().len(), MAX_LOOPS_PER_TAB + 1);

    // 2. v2 LoopSnapshot
    let dir_v2 = PrivateDir::new("v2");
    let path_v2 = dir_v2.path().join("loops.json");
    let snap_v2 = LoopSnapshot {
        version: 2,
        records,
        tab_holds: Vec::new(),
        tab_barriers: Vec::new(),
    };
    let bytes_v2 = serde_json::to_vec(&snap_v2).expect("serialize v2 snapshot");
    write_0600_new(&path_v2, &bytes_v2);
    let loaded_v2 = FileLoopStore::new(&path_v2)
        .load()
        .expect("v2 snapshot with 20(A)+1(B) on same UUID must load cleanly");
    assert_eq!(loaded_v2.snapshot.version, 2, "must preserve v2 version");
    assert_eq!(loaded_v2.snapshot.records.len(), MAX_LOOPS_PER_TAB + 1);
    assert!(
        loaded_v2.corrupt_backup.is_none(),
        "valid 21-record v2 file must NOT be backed up as corrupt"
    );
    assert_eq!(
        fs::read(&path_v2).expect("read v2 after"),
        bytes_v2,
        "valid v2 file bytes must stay untouched"
    );
    let mut engine_v2 = LoopEngine::new();
    engine_v2
        .recover_after_restart(loaded_v2.snapshot)
        .expect("recover_after_restart must accept 20(A)+1(B) v2 snapshot");
    assert_eq!(engine_v2.list().len(), MAX_LOOPS_PER_TAB + 1);
}

#[test]
fn ambiguous_on_tab_closed_leaves_both_profiles_and_b_in_flight_intact() {
    let mut engine = LoopEngine::new();
    let store = MemoryStore::default();
    let rec_a = engine
        .add(&caller(PROFILE_A), spec(PROFILE_A, "conv-a", "a"), 0)
        .expect("add A");
    let rec_b = engine
        .add(&caller(PROFILE_B), spec(PROFILE_B, "conv-b", "b"), 0)
        .expect("add B");

    let obs_b = obs(PROFILE_B, 2, "conv-b", 9);
    let ticket_b = engine
        .begin_delivery(
            &rec_b.id,
            AttemptSource::Scheduled,
            &obs_b,
            MIN_INTERVAL_MS,
            &store,
        )
        .expect("begin delivery B");

    // Ambiguous close (no profile parameter) sharing SHARED_TAB must NOT drop either record.
    let closed = engine.on_tab_closed(SHARED_TAB);
    assert!(
        closed.is_empty(),
        "ambiguous on_tab_closed without profile must NOT remove records sharing UUID across profiles (got {closed:?})"
    );
    assert!(engine.get(&rec_a.id).is_some(), "Profile A must remain");
    assert!(engine.get(&rec_b.id).is_some(), "Profile B must remain");

    let out_b = engine
        .finish_delivery_with_confirm(
            ticket_b,
            &pre_enter(PROFILE_B, "conv-b", obs_b.live_job.expect("job_b")),
            true,
            Vec::new(),
            MIN_INTERVAL_MS,
            &store,
            || EnterConfirm::Confirmed,
        )
        .expect("B in-flight ticket must still complete after ambiguous close");
    assert_eq!(out_b.attempt.outcome, AttemptOutcome::Delivered);

    // Single-scope control: closing a UUID owned by only one profile still closes it.
    let single_tab = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let mut single_spec = spec(PROFILE_A, "conv-single", "single");
    single_spec.binding.tab_id = single_tab.into();
    let rec_single = engine
        .add(&caller(PROFILE_A), single_spec, 0)
        .expect("add single-scope record");
    let closed_single = engine.on_tab_closed(single_tab);
    assert_eq!(closed_single.len(), 1);
    assert_eq!(closed_single[0].id, rec_single.id);
    assert!(engine.get(&rec_single.id).is_none());
}
