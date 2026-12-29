//! RED tests for production `OsConversationAdapter` (#507).
//!
//! Injects 100% synthetic [`OsEvidenceQuery`] entries — never reads real
//! processes, directories, files, or live conversations.

#[path = "support/home.rs"]
mod home;

use rusterm::loops::{
    ClaudePidMeta, JobIdentity, OsConversationAdapter, OsEvidenceQuery, OsProcessEntry,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct FakeOsState {
    processes: Vec<OsProcessEntry>,
    open_files: BTreeMap<u32, Vec<String>>,
    claude_meta: BTreeMap<u32, ClaudePidMeta>,
}

#[derive(Clone, Default)]
struct FakeOsQuery {
    state: Arc<Mutex<FakeOsState>>,
    queries: Arc<AtomicUsize>,
}

impl FakeOsQuery {
    fn set_processes(&self, processes: Vec<OsProcessEntry>) {
        self.state.lock().expect("lock").processes = processes;
    }

    fn set_open_files(&self, pid: u32, files: Vec<&str>) {
        self.state
            .lock()
            .expect("lock")
            .open_files
            .insert(pid, files.into_iter().map(str::to_owned).collect());
    }

    fn set_claude_meta(&self, pid: u32, meta: Option<ClaudePidMeta>) {
        let mut s = self.state.lock().expect("lock");
        match meta {
            Some(m) => {
                s.claude_meta.insert(pid, m);
            }
            None => {
                s.claude_meta.remove(&pid);
            }
        }
    }

    fn query_count(&self) -> usize {
        self.queries.load(Ordering::Relaxed)
    }
}

impl OsEvidenceQuery for FakeOsQuery {
    fn list_processes(&self, pgid: u32) -> Vec<OsProcessEntry> {
        self.queries.fetch_add(1, Ordering::Relaxed);
        self.state
            .lock()
            .expect("lock")
            .processes
            .iter()
            .filter(|p| p.pgid == pgid)
            .cloned()
            .collect()
    }

    fn open_file_names(&self, pid: u32) -> Option<Vec<String>> {
        self.queries.fetch_add(1, Ordering::Relaxed);
        self.state
            .lock()
            .expect("lock")
            .open_files
            .get(&pid)
            .cloned()
    }

    fn read_claude_pid_meta(&self, pid: u32) -> Option<ClaudePidMeta> {
        self.queries.fetch_add(1, Ordering::Relaxed);
        self.state
            .lock()
            .expect("lock")
            .claude_meta
            .get(&pid)
            .cloned()
    }
}

fn proc_entry(pid: u32, pgid: u32, born_us: u64, name: &str) -> OsProcessEntry {
    OsProcessEntry {
        pid,
        ppid: 1,
        pgid,
        born_us,
        name: name.into(),
        is_foreground: true,
        has_no_daemon_flag: false,
        is_shared_server: false,
    }
}

fn job(job_id: u32, generation: u64) -> JobIdentity {
    JobIdentity { job_id, generation }
}

#[test]
fn adapter_resolves_agy_presence_lock_and_rejects_switch_or_mismatch() {
    let query = Arc::new(FakeOsQuery::default());
    query.set_processes(vec![proc_entry(7, 7, 1_000, "agy")]);
    query.set_open_files(7, vec!["/fake/data/presence/agy-1.lock"]);

    let adapter = OsConversationAdapter::new(Arc::clone(&query) as Arc<dyn OsEvidenceQuery>);
    assert_eq!(
        adapter
            .resolve_for_job(job(7, 1_000), Some("antigravity"))
            .as_deref(),
        Some("agy-1")
    );

    // Same PGID, same generation, presence lock switched -> returns new ID.
    query.set_open_files(7, vec!["/fake/data/presence/agy-2.lock"]);
    assert_eq!(
        adapter
            .resolve_for_job(job(7, 1_000), Some("antigravity"))
            .as_deref(),
        Some("agy-2")
    );

    // Generation mismatch -> None.
    assert_eq!(
        adapter.resolve_for_job(job(7, 2_000), Some("antigravity")),
        None
    );

    // Ambiguous (two locks) -> None.
    query.set_open_files(
        7,
        vec![
            "/fake/data/presence/agy-1.lock",
            "/fake/data/presence/agy-2.lock",
        ],
    );
    assert_eq!(
        adapter.resolve_for_job(job(7, 1_000), Some("antigravity")),
        None
    );

    // Shared server -> None.
    let mut shared = proc_entry(7, 7, 1_000, "agy");
    shared.is_shared_server = true;
    query.set_processes(vec![shared]);
    query.set_open_files(7, vec!["/fake/data/presence/agy-1.lock"]);
    assert_eq!(
        adapter.resolve_for_job(job(7, 1_000), Some("antigravity")),
        None
    );
}

#[test]
fn adapter_resolves_codex_no_daemon_writer_lock_only() {
    let query = Arc::new(FakeOsQuery::default());
    let mut codex = proc_entry(11, 11, 3_000, "codex");
    codex.has_no_daemon_flag = true;
    query.set_processes(vec![codex.clone()]);
    query.set_open_files(11, vec!["/fake/codex/thread-writer-locks/cx-1.lock"]);

    let adapter = OsConversationAdapter::new(Arc::clone(&query) as Arc<dyn OsEvidenceQuery>);
    assert_eq!(
        adapter
            .resolve_for_job(job(11, 3_000), Some("codex"))
            .as_deref(),
        Some("cx-1")
    );

    // Reject shared server (missing --no-daemon).
    let mut shared = codex.clone();
    shared.has_no_daemon_flag = false;
    query.set_processes(vec![shared]);
    assert_eq!(adapter.resolve_for_job(job(11, 3_000), Some("codex")), None);

    // Reject 0 or 2 writer locks.
    query.set_processes(vec![codex]);
    query.set_open_files(11, vec![]);
    assert_eq!(adapter.resolve_for_job(job(11, 3_000), Some("codex")), None);

    query.set_open_files(
        11,
        vec![
            "/fake/codex/thread-writer-locks/cx-1.lock",
            "/fake/codex/thread-writer-locks/cx-2.lock",
        ],
    );
    assert_eq!(adapter.resolve_for_job(job(11, 3_000), Some("codex")), None);
}

#[test]
fn adapter_resolves_claude_pid_metadata_and_rejects_bg_headless_spare() {
    let query = Arc::new(FakeOsQuery::default());
    query.set_processes(vec![proc_entry(9, 9, 2_000, "claude")]);
    let ok_meta = ClaudePidMeta {
        pid: 9,
        started_at_ms: 100,
        session_id: "claude-1".into(),
        is_background: false,
        is_headless: false,
        is_spare: false,
    };
    query.set_claude_meta(9, Some(ok_meta.clone()));

    let adapter = OsConversationAdapter::new(Arc::clone(&query) as Arc<dyn OsEvidenceQuery>);
    assert_eq!(
        adapter
            .resolve_for_job(job(9, 2_000), Some("claude-code"))
            .as_deref(),
        Some("claude-1")
    );

    // Reject background, headless (sdk), spare, and unreadable metadata.
    let mut bg = ok_meta.clone();
    bg.is_background = true;
    query.set_claude_meta(9, Some(bg));
    assert_eq!(
        adapter.resolve_for_job(job(9, 2_000), Some("claude-code")),
        None
    );

    let mut headless = ok_meta.clone();
    headless.is_headless = true;
    query.set_claude_meta(9, Some(headless));
    assert_eq!(
        adapter.resolve_for_job(job(9, 2_000), Some("claude-code")),
        None
    );

    let mut spare = ok_meta;
    spare.is_spare = true;
    query.set_claude_meta(9, Some(spare));
    assert_eq!(
        adapter.resolve_for_job(job(9, 2_000), Some("claude-code")),
        None
    );

    query.set_claude_meta(9, None);
    assert_eq!(
        adapter.resolve_for_job(job(9, 2_000), Some("claude-code")),
        None
    );
}

#[test]
fn adapter_does_not_scan_when_not_queried() {
    let query = Arc::new(FakeOsQuery::default());
    let _adapter = OsConversationAdapter::new(Arc::clone(&query) as Arc<dyn OsEvidenceQuery>);
    assert_eq!(
        query.query_count(),
        0,
        "creating adapter for a tab with no loops must perform zero OS queries"
    );
}
