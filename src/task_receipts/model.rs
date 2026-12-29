//! Shared multi-agent task, evidence, review, and retention types (#503).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Maximum length for short single-line labels and summaries.
pub const MAX_TEXT_LEN: usize = 512;
/// Maximum length for identifier tokens.
pub const MAX_ID_LEN: usize = 128;
/// Soft-close undo pool capacity limit.
pub const UNDO_POOL_LIMIT: usize = 20;

/// Supported worker agent types sharing the exact same receipt schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    Claude,
    Codex,
    Agy,
}

impl AgentKind {
    /// Returns documented resume evidence without inferring unsupported capability.
    pub const fn resume_support(self) -> ResumeSupport {
        match self {
            Self::Claude => ResumeSupport::SupportedWithCaveat,
            Self::Agy => ResumeSupport::LocalOnly,
            Self::Codex => ResumeSupport::NotSupported,
        }
    }
}

/// Verified conversation resume capability (independent of live instance identity).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResumeSupport {
    SupportedWithCaveat,
    LocalOnly,
    NotSupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkKind {
    CodeChange,
    NonCode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportKind {
    Delivery,
    Blocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    Accept,
    Return,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Assigned,
    Submitted,
    Blocked,
    Returned,
    Accepted,
    Invalidated,
}

/// Explicit live agent instance identity (distinct from conversation resumability).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveAgentInstance {
    pub shell_pid: u32,
    pub shell_started_us: u64,
    pub agent_pid: u32,
    pub agent_started_us: u64,
    pub agent_kind: AgentKind,
    pub conversation_id: Option<String>,
}

/// Server-derived binding tying a task to a specific tab lifecycle and input counter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabBinding {
    pub tab_id: String,
    pub tab_reopen_epoch: u64,
    pub task_generation: u64,
    pub instance: LiveAgentInstance,
    pub input_seq: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallerRole {
    Worker,
    Console,
}

/// Caller identity derived strictly by the control plane / window host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallerContext {
    pub profile_id: String,
    pub workspace_key: String,
    pub tab_id: String,
    pub role: CallerRole,
    pub binding: Option<TabBinding>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrProvider {
    GitHub,
    GitLab,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrHint {
    pub provider: PrProvider,
    pub number: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CheckedRevision {
    Code {
        repo_root: PathBuf,
        branch: String,
        commit_sha: String,
    },
    Artifact {
        workspace_root: PathBuf,
        relative_path: PathBuf,
        sha256: String,
    },
}

impl CheckedRevision {
    /// Canonical revision key used for exact equality checks during review.
    pub fn key(&self) -> String {
        unimplemented!("batch 1 TDD stub: CheckedRevision::key")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    Passed,
    Failed,
    Skipped,
    NotRun,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRecord {
    pub name: String,
    pub kind: String,
    pub outcome: CheckOutcome,
    pub exit_code: Option<i32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceRef {
    pub kind: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub task_id: String,
    pub assignment_id: String,
    pub profile_id: String,
    pub workspace_key: String,
    pub worker_tab_id: String,
    pub intended_console_tab_id: String,
    pub work_kind: WorkKind,
    pub binding: TabBinding,
    pub state: TaskState,
    pub summary: String,
    pub latest_delivery_id: Option<String>,
    pub latest_decision_id: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryRecord {
    pub delivery_id: String,
    pub task_id: String,
    pub assignment_id: String,
    pub report_kind: ReportKind,
    pub author_agent: AgentKind,
    pub worker_tab_id: String,
    pub binding: TabBinding,
    pub checked_revision: CheckedRevision,
    pub pr_hint: Option<PrHint>,
    pub checks: Vec<CheckRecord>,
    pub evidence_refs: Vec<EvidenceRef>,
    pub unverified_parts: Vec<String>,
    pub summary: String,
    pub returned_terminal: bool,
    pub reported_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionRecord {
    pub decision_id: String,
    pub task_id: String,
    pub assignment_id: String,
    pub delivery_id: String,
    pub reviewed_revision_key: String,
    pub reviewer_tab_id: String,
    pub verdict: ReviewVerdict,
    pub reason_code: String,
    pub note: String,
    pub decided_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignRequest {
    pub idempotency_key: String,
    pub task_id: String,
    pub assignment_id: String,
    pub worker_tab_id: String,
    pub worker_binding: TabBinding,
    pub work_kind: WorkKind,
    pub summary: String,
    pub claimed_caller_tab_id: Option<String>,
    pub now_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitReportRequest {
    pub idempotency_key: String,
    pub task_id: String,
    pub assignment_id: String,
    pub delivery_id: String,
    pub report_kind: ReportKind,
    pub checked_revision: CheckedRevision,
    pub pr_hint: Option<PrHint>,
    pub checks: Vec<CheckRecord>,
    pub evidence_refs: Vec<EvidenceRef>,
    pub unverified_parts: Vec<String>,
    pub summary: String,
    pub claimed_caller_tab_id: Option<String>,
    pub now_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRequest {
    pub idempotency_key: String,
    pub decision_id: String,
    pub task_id: String,
    pub assignment_id: String,
    pub delivery_id: String,
    pub reviewed_revision_key: String,
    pub verdict: ReviewVerdict,
    pub reason_code: String,
    pub note: String,
    pub current_workspace_console_tab_id: Option<String>,
    pub claimed_caller_tab_id: Option<String>,
    pub now_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReceiptError {
    InvalidInput(&'static str),
    CallerIdentityMismatch,
    UnauthorizedReviewer,
    ConsoleChanged,
    NotLatestAssignment,
    NotLatestDelivery,
    DeliveryAlreadyReturned,
    BlockedReportNotReviewable,
    RevisionMismatch,
    UnknownIdentity,
    IdempotencyConflict,
    StoreUnavailable,
    StoreCorrupt,
    NotFound,
}

/// Non-leaking categorical retention reasons (never include user input or questions).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionReason {
    IsConsole,
    IsPinned,
    IsShell,
    IsPrivateTty,
    LazyOrResumingTab,
    DefaultBranch,
    DetachedHead,
    NoReceipt,
    NotLatestAssignment,
    PendingReview,
    ReturnedDelivery,
    BlockedReport,
    MultiTaskOpen,
    UnknownIdentity,
    StaleInstance,
    TabReopened,
    ConversationReplaced,
    ConsoleChanged,
    InputSeqChanged,
    DirtyWorktree,
    WorktreeCheckFailed,
    NewCommitAfterReview,
    PrNotMerged,
    RevisionNotInMergedPr,
    PrLookupFailed,
    ArtifactMissingOrUnverifiable,
    ArtifactHashMismatch,
    AgentActive,
    PendingAskUser,
    PendingLoopOrCron,
    BackgroundProcessActive,
    HeldTextPending,
    UnsentDraftOrInput,
    InputBoxUnreadable,
    DaemonUnreachable,
    StoreError,
    UndoPoolLiveFull,
}

impl RetentionReason {
    /// Concise Traditional Chinese reason suitable for the user-facing UI.
    pub fn plain_label(self) -> &'static str {
        unimplemented!("batch 1 TDD stub: RetentionReason::plain_label")
    }
}

/// Unknown, empty, or missing identifiers MUST NEVER compare equal.
pub fn strict_ids_equal(_left: Option<&str>, _right: Option<&str>) -> bool {
    unimplemented!("batch 1 TDD stub: strict_ids_equal")
}

/// Validates a non-empty bounded identifier with no control or bidi characters.
pub fn validate_id(_value: &str) -> Result<(), ReceiptError> {
    unimplemented!("batch 1 TDD stub: validate_id")
}

/// Validates user-facing bounded text with no control or bidi override characters.
pub fn validate_text(_value: &str, _allow_empty: bool) -> Result<(), ReceiptError> {
    unimplemented!("batch 1 TDD stub: validate_text")
}

/// Validates lowercase/uppercase hex SHA strings (7..=64 hex chars for git, 64 for sha256).
pub fn validate_hex_digest(_value: &str, _exact_len: Option<usize>) -> Result<(), ReceiptError> {
    unimplemented!("batch 1 TDD stub: validate_hex_digest")
}
