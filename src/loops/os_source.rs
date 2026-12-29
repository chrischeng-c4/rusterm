//! Production read-only OS evidence adapter for live `conversation_id` resolution (#507).
//!
//! Batch 1 TDD RED scaffold: defines the minimal [`OsEvidenceQuery`] boundary
//! and fail-closed [`OsConversationAdapter`] returning `None` until GREEN.
//! Never scans personal directories, unrelated `argv`, or transcript bodies.

use std::sync::Arc;

use super::JobIdentity;

/// Minimal read-only process descriptor needed to verify a foreground agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OsProcessEntry {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub born_us: u64,
    pub name: String,
    pub is_foreground: bool,
    pub has_no_daemon_flag: bool,
    pub is_shared_server: bool,
}

/// Minimal Claude Code PID metadata read from `sessions/<pid>.json`
/// (never includes transcript or conversation body text).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudePidMeta {
    pub pid: u32,
    pub started_at_ms: u64,
    pub session_id: String,
    pub is_background: bool,
    pub is_headless: bool,
    pub is_spare: bool,
}

/// Minimal read-only OS evidence query boundary.
///
/// Production code supplies real process/open-file/PID-metadata queries on
/// demand only when a tab actually has a loop; tests supply 100% synthetic data.
pub trait OsEvidenceQuery: Send + Sync {
    /// Lists processes belonging to foreground process group `pgid`.
    fn list_processes(&self, pgid: u32) -> Vec<OsProcessEntry>;

    /// Lists open file paths/names for `pid` (names only; never reads file bodies).
    fn open_file_names(&self, pid: u32) -> Option<Vec<String>>;

    /// Reads minimal Claude `sessions/<pid>.json` metadata for `pid`.
    fn read_claude_pid_meta(&self, pid: u32) -> Option<ClaudePidMeta>;
}

/// Production adapter mapping minimal OS evidence to the single trusted active
/// `conversation_id` for a live foreground `(PGID, leader_born_us)`.
///
/// Stub returning `None` (fail-closed) during RED.
#[derive(Clone)]
pub struct OsConversationAdapter {
    #[allow(dead_code)]
    query: Arc<dyn OsEvidenceQuery>,
}

impl OsConversationAdapter {
    pub fn new(query: Arc<dyn OsEvidenceQuery>) -> Self {
        Self { query }
    }

    pub fn resolve_for_job(
        &self,
        _live_job: JobIdentity,
        _app_hint: Option<&str>,
    ) -> Option<String> {
        None
    }
}

/// Fail-closed default production query that performs zero OS scanning until
/// the real macOS adapter is wired in the live daemon slice.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopOsEvidenceQuery;

impl OsEvidenceQuery for NoopOsEvidenceQuery {
    fn list_processes(&self, _pgid: u32) -> Vec<OsProcessEntry> {
        Vec::new()
    }

    fn open_file_names(&self, _pid: u32) -> Option<Vec<String>> {
        None
    }

    fn read_claude_pid_meta(&self, _pid: u32) -> Option<ClaudePidMeta> {
        None
    }
}
