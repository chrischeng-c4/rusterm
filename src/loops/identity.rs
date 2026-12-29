//! Trusted live `conversation_id` resolver contract for same-conversation loops (#507).
//!
//! Batch 1 TDD RED scaffold: defines the pure synthetic [`LiveConversationSource`]
//! boundary and fail-closed [`ConversationResolver`] returning `None` until GREEN.
//! Never scans real processes, directories, files, or live conversations.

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
/// mismatch. Stub returning `None` during RED.
#[derive(Clone)]
pub struct ConversationResolver {
    #[allow(dead_code)]
    source: Arc<dyn LiveConversationSource>,
}

impl ConversationResolver {
    pub fn new(source: Arc<dyn LiveConversationSource>) -> Self {
        Self { source }
    }

    pub fn resolve(&self, _live_job: JobIdentity) -> Option<String> {
        None
    }
}
