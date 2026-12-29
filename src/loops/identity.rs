//! Trusted live `conversation_id` resolver contract for same-conversation loops (#507).
//!
//! Resolves the single trusted active `conversation_id` for a foreground
//! `(PGID, generation)` from a read-only [`LiveConversationSource`], failing
//! closed (`None`) on any ambiguity, background helper, shared server, or
//! generation mismatch. Never caches IDs across calls and never scans real
//! processes, directories, files, or live conversations on its own.

use std::sync::Arc;

use super::JobIdentity;

/// Supported foreground agent types whose active conversation can be verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentKind {
    Agy,
    Claude,
    Codex,
}

/// Synthetic snapshot of one process/metadata entry inspected for a tab's
/// foreground job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntheticAgentRecord {
    pub kind: AgentKind,
    pub pgid: u32,
    pub pid: u32,
    pub born_us: u64,
    pub is_foreground: bool,
    pub is_background_helper: bool,
    pub shared_server: bool,
    pub no_daemon: bool,
    pub presence_locks: Vec<String>,
    pub claude_session_id: Option<String>,
    pub claude_background: bool,
    pub claude_headless: bool,
    pub claude_spare: bool,
    pub codex_writer_locks: Vec<String>,
}

/// Read-only boundary supplying synthetic (or future daemon-owned) process and
/// metadata entries for a tab's foreground `(PGID, generation)`.
pub trait LiveConversationSource: Send + Sync {
    fn inspect(&self, pgid: u32, generation: u64) -> Vec<SyntheticAgentRecord>;
}

/// Resolves the single trusted active `conversation_id` for a live foreground
/// job, failing closed (`None`) on any ambiguity, helper, shared server, or
/// mismatch.
#[derive(Clone)]
pub struct ConversationResolver {
    source: Arc<dyn LiveConversationSource>,
}

impl ConversationResolver {
    pub fn new(source: Arc<dyn LiveConversationSource>) -> Self {
        Self { source }
    }

    /// Freshly resolves the single trusted conversation ID for `live_job`.
    /// Never caches previous results across calls or generations.
    pub fn resolve(&self, live_job: JobIdentity) -> Option<String> {
        let records = self.source.inspect(live_job.job_id, live_job.generation);
        let mut found: Vec<String> = Vec::new();

        for rec in &records {
            if rec.pgid != live_job.job_id
                || rec.born_us != live_job.generation
                || !rec.is_foreground
                || rec.is_background_helper
                || rec.shared_server
            {
                continue;
            }
            let Some(id) = resolve_single_record(rec) else {
                continue;
            };
            found.push(id);
        }

        found.sort_unstable();
        found.dedup();
        if found.len() == 1 {
            found.pop()
        } else {
            None
        }
    }
}

fn resolve_single_record(rec: &SyntheticAgentRecord) -> Option<String> {
    match rec.kind {
        AgentKind::Agy => single_unique_non_empty(&rec.presence_locks),
        AgentKind::Claude => {
            if rec.claude_background || rec.claude_headless || rec.claude_spare {
                return None;
            }
            rec.claude_session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        }
        AgentKind::Codex => {
            if !rec.no_daemon {
                return None;
            }
            single_unique_non_empty(&rec.codex_writer_locks)
        }
    }
}

fn single_unique_non_empty(raw: &[String]) -> Option<String> {
    let mut ids: Vec<&str> = raw
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.len() == 1 {
        Some(ids[0].to_owned())
    } else {
        None
    }
}
