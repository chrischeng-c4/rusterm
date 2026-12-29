//! RED tests for trusted live `conversation_id` resolution (#507).
//!
//! Uses only synthetic [`LiveConversationSource`] data — never reads real
//! processes, directories, files, or live conversations.

#[path = "support/home.rs"]
mod home;

use rusterm::loops::{
    AgentKind, ConversationResolver, JobIdentity, LiveConversationSource, SyntheticAgentRecord,
};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct FakeSource {
    records: Arc<Mutex<Vec<SyntheticAgentRecord>>>,
}

impl FakeSource {
    fn set(&self, records: Vec<SyntheticAgentRecord>) {
        *self.records.lock().expect("lock") = records;
    }
}

impl LiveConversationSource for FakeSource {
    fn inspect(&self, _pgid: u32, _generation: u64) -> Vec<SyntheticAgentRecord> {
        self.records.lock().expect("lock").clone()
    }
}

fn base_record(kind: AgentKind, pgid: u32, pid: u32, born_us: u64) -> SyntheticAgentRecord {
    SyntheticAgentRecord {
        kind,
        pgid,
        pid,
        born_us,
        is_foreground: true,
        is_background_helper: false,
        shared_server: false,
        no_daemon: false,
        presence_locks: Vec::new(),
        claude_session_id: None,
        claude_background: false,
        claude_headless: false,
        claude_spare: false,
        codex_writer_locks: Vec::new(),
    }
}

fn job(job_id: u32, generation: u64) -> JobIdentity {
    JobIdentity { job_id, generation }
}

#[test]
fn agy_requires_single_foreground_presence_lock() {
    let source = Arc::new(FakeSource::default());
    let resolver =
        ConversationResolver::new(Arc::clone(&source) as Arc<dyn LiveConversationSource>);

    // Valid: single foreground agy holding exactly one presence lock.
    let mut ok = base_record(AgentKind::Agy, 7, 7, 1_000);
    ok.presence_locks = vec!["agy-conv-1".into()];
    source.set(vec![ok.clone()]);
    assert_eq!(
        resolver.resolve(job(7, 1_000)).as_deref(),
        Some("agy-conv-1")
    );

    // Reject 0 locks.
    let mut empty = ok.clone();
    empty.presence_locks.clear();
    source.set(vec![empty]);
    assert_eq!(resolver.resolve(job(7, 1_000)), None);

    // Reject multiple locks.
    let mut multi = ok.clone();
    multi.presence_locks = vec!["agy-conv-1".into(), "agy-conv-2".into()];
    source.set(vec![multi]);
    assert_eq!(resolver.resolve(job(7, 1_000)), None);

    // Reject background helper and shared server.
    let mut bg = ok.clone();
    bg.is_background_helper = true;
    source.set(vec![bg]);
    assert_eq!(resolver.resolve(job(7, 1_000)), None);

    let mut shared = ok;
    shared.shared_server = true;
    source.set(vec![shared]);
    assert_eq!(resolver.resolve(job(7, 1_000)), None);
}

#[test]
fn claude_requires_matching_interactive_pid_metadata() {
    let source = Arc::new(FakeSource::default());
    let resolver =
        ConversationResolver::new(Arc::clone(&source) as Arc<dyn LiveConversationSource>);

    let mut ok = base_record(AgentKind::Claude, 9, 9, 2_000);
    ok.claude_session_id = Some("claude-sess-1".into());
    source.set(vec![ok.clone()]);
    assert_eq!(
        resolver.resolve(job(9, 2_000)).as_deref(),
        Some("claude-sess-1")
    );

    // Reject mismatched generation (PID reuse).
    assert_eq!(resolver.resolve(job(9, 9_999)), None);

    // Reject background, headless (sdk), and spare metadata.
    let mut bg = ok.clone();
    bg.claude_background = true;
    source.set(vec![bg]);
    assert_eq!(resolver.resolve(job(9, 2_000)), None);

    let mut headless = ok.clone();
    headless.claude_headless = true;
    source.set(vec![headless]);
    assert_eq!(resolver.resolve(job(9, 2_000)), None);

    let mut spare = ok;
    spare.claude_spare = true;
    source.set(vec![spare]);
    assert_eq!(resolver.resolve(job(9, 2_000)), None);
}

#[test]
fn codex_requires_no_daemon_and_single_writer_lock() {
    let source = Arc::new(FakeSource::default());
    let resolver =
        ConversationResolver::new(Arc::clone(&source) as Arc<dyn LiveConversationSource>);

    let mut ok = base_record(AgentKind::Codex, 11, 11, 3_000);
    ok.no_daemon = true;
    ok.codex_writer_locks = vec!["codex-thread-1".into()];
    source.set(vec![ok.clone()]);
    assert_eq!(
        resolver.resolve(job(11, 3_000)).as_deref(),
        Some("codex-thread-1")
    );

    // Reject shared server (missing --no-daemon).
    let mut shared = ok.clone();
    shared.no_daemon = false;
    source.set(vec![shared]);
    assert_eq!(resolver.resolve(job(11, 3_000)), None);

    // Reject 0 or multiple writer locks.
    let mut none_lock = ok.clone();
    none_lock.codex_writer_locks.clear();
    source.set(vec![none_lock]);
    assert_eq!(resolver.resolve(job(11, 3_000)), None);

    let mut multi_lock = ok.clone();
    multi_lock.codex_writer_locks = vec!["t1".into(), "t2".into()];
    source.set(vec![multi_lock]);
    assert_eq!(resolver.resolve(job(11, 3_000)), None);

    // Reject background helper.
    let mut bg = ok;
    bg.is_background_helper = true;
    source.set(vec![bg]);
    assert_eq!(resolver.resolve(job(11, 3_000)), None);
}

#[test]
fn conversation_switch_same_pgid_same_gen_and_new_gen_reverify() {
    let source = Arc::new(FakeSource::default());
    let resolver =
        ConversationResolver::new(Arc::clone(&source) as Arc<dyn LiveConversationSource>);

    let mut first = base_record(AgentKind::Agy, 42, 42, 5_000);
    first.presence_locks = vec!["conv-a".into()];
    source.set(vec![first.clone()]);
    assert_eq!(resolver.resolve(job(42, 5_000)).as_deref(), Some("conv-a"));

    // Same PGID, same generation, conversation switched mid-flight -> must reflect conv-b.
    let mut switched = first;
    switched.presence_locks = vec!["conv-b".into()];
    source.set(vec![switched]);
    assert_eq!(resolver.resolve(job(42, 5_000)).as_deref(), Some("conv-b"));

    // New generation (6_000) with no matching record must return None (never reuse old ID).
    assert_eq!(resolver.resolve(job(42, 6_000)), None);
}
