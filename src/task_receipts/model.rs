//! Shared multi-agent task, evidence, review, and retention types (#503).

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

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
    /// Server-derived canonical working root for this tab (never trusted from client payload).
    pub work_root: Option<PathBuf>,
}

/// Server-derived identity, live instance binding, and working root of the target worker tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerTargetContext {
    pub profile_id: String,
    pub workspace_key: String,
    pub tab_id: String,
    /// Server-derived live tab binding of the worker tab (never taken from client payload or console).
    pub binding: Option<TabBinding>,
    /// Server-derived working root of the worker tab (never taken from the console caller).
    pub work_root: Option<PathBuf>,
}

/// Read-only server-owned snapshot of a target worker tab used to re-verify
/// liveness and identity while holding the receipt store lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveTargetState {
    pub profile_id: String,
    pub workspace_key: String,
    pub tab_id: String,
    pub work_root: PathBuf,
    pub daemon_reachable: bool,
    pub workspace_console_tab_id: Option<String>,
    pub tab_reopen_epoch: u64,
    pub active_task_generation: u64,
    pub input_seq: u64,
    pub live_instance: Option<LiveAgentInstance>,
}

/// Locked read-only view of the live target owner held across store commit/rollback.
/// Implementations MUST NOT call back into the receipt store while this guard is alive.
pub trait LiveTargetGuard {
    /// Returns `Some(state)` if the worker tab is currently open, or `None` if closed/absent.
    fn lookup_live_target(
        &self,
        profile_id: &str,
        workspace_key: &str,
        tab_id: &str,
    ) -> Option<LiveTargetState>;
}

/// Read-only server-owned live target resolver queried inside `with_write_tx_checked`
/// following the `store -> owner` lock order. Implementations MUST NOT call back
/// into the receipt store.
pub trait LiveTargetResolver: Send + Sync {
    /// Returns `Some(state)` if the worker tab is currently open, or `None` if closed/absent.
    fn lookup_live_target(
        &self,
        profile_id: &str,
        workspace_key: &str,
        tab_id: &str,
    ) -> Option<LiveTargetState>;

    /// Acquires the authoritative owner lock for the duration of store validation and commit.
    /// Default fails closed with `ReceiptError::UnknownIdentity` (never silently bypasses).
    fn lock_live_target(&self) -> Result<Box<dyn LiveTargetGuard + '_>, ReceiptError> {
        Err(ReceiptError::UnknownIdentity)
    }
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
        match self {
            Self::Code {
                branch, commit_sha, ..
            } => format!("code:{branch}:{}", commit_sha.to_ascii_lowercase()),
            Self::Artifact {
                relative_path,
                sha256,
                ..
            } => format!(
                "artifact:{}:{}",
                relative_path.to_string_lossy(),
                sha256.to_ascii_lowercase()
            ),
        }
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

/// Full binding token tying selection, Phase A evaluation, and Phase B close gate together.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseEligibilityToken {
    pub profile_id: String,
    pub workspace_key: String,
    pub tab_id: String,
    pub console_tab_id: String,
    pub server_work_root: PathBuf,
    pub tab_reopen_epoch: u64,
    pub task_generation: u64,
    pub instance: LiveAgentInstance,
    pub task_id: String,
    pub assignment_id: String,
    pub delivery_id: String,
    pub decision_id: String,
    pub reviewed_revision_key: String,
    pub tab_receipt_digest: String,
    pub input_seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub task_id: String,
    pub assignment_id: String,
    pub profile_id: String,
    pub workspace_key: String,
    pub worker_tab_id: String,
    pub intended_console_tab_id: String,
    pub server_work_root: PathBuf,
    pub work_kind: WorkKind,
    pub binding: TabBinding,
    pub state: TaskState,
    pub version: u64,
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
    UntrustedWorkRoot,
    NotLatestAssignment,
    NotLatestDelivery,
    DeliveryAlreadyReturned,
    BlockedReportNotReviewable,
    InvalidStateTransition,
    RevisionMismatch,
    UnknownIdentity,
    DuplicateId,
    VersionConflict,
    IdempotencyConflict,
    StoreUnavailable,
    StoreCorrupt,
    StorePostCommitFailure,
    StoreOutcomeUnknown,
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
    SelectionStale,
    UntrustedWorkRoot,
}

impl RetentionReason {
    /// Concise Traditional Chinese reason suitable for the user-facing UI.
    pub fn plain_label(self) -> &'static str {
        match self {
            Self::IsConsole => "工作區主控分頁",
            Self::IsPinned => "已釘選分頁",
            Self::IsShell => "一般終端分頁",
            Self::IsPrivateTty => "暫時互動終端",
            Self::LazyOrResumingTab => "分頁尚未啟動或正在接回",
            Self::DefaultBranch => "目前位在主分支",
            Self::DetachedHead => "目前不在具名分支上",
            Self::NoReceipt => "尚未有已驗收的交件",
            Self::NotLatestAssignment => "不是此分頁最新的任務",
            Self::PendingReview => "等待主控確認",
            Self::ReturnedDelivery => "已退回修改",
            Self::BlockedReport => "目前卡住，等待協助",
            Self::MultiTaskOpen => "同一分頁還有另一項待驗收工作",
            Self::UnknownIdentity => "無法確認分頁與對話身分",
            Self::StaleInstance => "分頁狀態已變更，先前確認不再適用",
            Self::TabReopened => "分頁已重新開啟",
            Self::ConversationReplaced => "已開始新對話",
            Self::ConsoleChanged => "工作區主控已變更",
            Self::InputSeqChanged => "關閉前偵測到新的輸入",
            Self::DirtyWorktree => "還有未提交的變更",
            Self::WorktreeCheckFailed => "目前無法確認資料夾狀態",
            Self::NewCommitAfterReview => "驗收後又有新的提交",
            Self::PrNotMerged => "合併請求尚未合併",
            Self::RevisionNotInMergedPr => "已合併的請求未包含目前提交",
            Self::PrLookupFailed => "目前無法確認合併狀態",
            Self::ArtifactMissingOrUnverifiable => "沒有已保存的成品檔案",
            Self::ArtifactHashMismatch => "成品檔案內容與驗收時不一致",
            Self::AgentActive => "還在工作",
            Self::PendingAskUser => "有等待回答的問題",
            Self::PendingLoopOrCron => "有排程工作進行中",
            Self::BackgroundProcessActive => "還有背景工作執行中",
            Self::HeldTextPending => "有等待送出的訊息",
            Self::UnsentDraftOrInput => "有尚未送出的輸入",
            Self::InputBoxUnreadable => "目前無法確認輸入框狀態",
            Self::DaemonUnreachable => "目前無法連線取得分頁狀態",
            Self::StoreError => "目前無法讀取驗收紀錄",
            Self::UndoPoolLiveFull => "最近關閉的可復原分頁已達 20 個上限",
            Self::SelectionStale => "分頁任務已變更，請重新勾選",
            Self::UntrustedWorkRoot => "工作目錄與預期不符",
        }
    }
}

fn is_forbidden_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{2028}'
                | '\u{2029}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// Returns true iff `rev` matches the expected evidence category for `work_kind`.
pub const fn work_kind_matches_revision(work_kind: WorkKind, rev: &CheckedRevision) -> bool {
    matches!(
        (work_kind, rev),
        (WorkKind::CodeChange, CheckedRevision::Code { .. })
            | (WorkKind::NonCode, CheckedRevision::Artifact { .. })
    )
}

/// Validates and canonicalizes an explicit working root directory.
/// Empty, missing, or non-directory paths fail closed with `UntrustedWorkRoot`.
pub fn canonical_work_root(path: &Path) -> Result<PathBuf, ReceiptError> {
    if path.as_os_str().is_empty() {
        return Err(ReceiptError::UntrustedWorkRoot);
    }
    let canon = fs::canonicalize(path).map_err(|_| ReceiptError::UntrustedWorkRoot)?;
    if !canon.is_dir() {
        return Err(ReceiptError::UntrustedWorkRoot);
    }
    Ok(canon)
}

/// Compares two working root directories for equality after strict canonicalization.
/// Unknown, empty, missing, or non-directory roots NEVER compare equal.
pub fn work_roots_match(a: &Path, b: &Path) -> bool {
    match (canonical_work_root(a), canonical_work_root(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Validates a live tab binding has explicit non-zero lifecycle metadata and conversation ID.
pub fn validate_binding(binding: &TabBinding) -> Result<(), ReceiptError> {
    validate_id(&binding.tab_id)?;
    if binding.tab_reopen_epoch == 0
        || binding.task_generation == 0
        || binding.instance.shell_pid == 0
        || binding.instance.shell_started_us == 0
        || binding.instance.agent_pid == 0
        || binding.instance.agent_started_us == 0
    {
        return Err(ReceiptError::UnknownIdentity);
    }
    let Some(conv) = binding.instance.conversation_id.as_deref() else {
        return Err(ReceiptError::UnknownIdentity);
    };
    validate_id(conv)?;
    Ok(())
}

/// Compares two tab bindings across tab ID, lifecycle epoch/generation, and live instance.
/// Unknown/zero lifecycle values or missing conversation IDs never match.
pub fn bindings_match_lifecycle(a: &TabBinding, b: &TabBinding) -> bool {
    strict_ids_equal(Some(&a.tab_id), Some(&b.tab_id))
        && a.tab_reopen_epoch > 0
        && a.tab_reopen_epoch == b.tab_reopen_epoch
        && a.task_generation > 0
        && a.task_generation == b.task_generation
        && a.instance.shell_pid > 0
        && a.instance.shell_pid == b.instance.shell_pid
        && a.instance.shell_started_us > 0
        && a.instance.shell_started_us == b.instance.shell_started_us
        && a.instance.agent_pid > 0
        && a.instance.agent_pid == b.instance.agent_pid
        && a.instance.agent_started_us > 0
        && a.instance.agent_started_us == b.instance.agent_started_us
        && a.instance.agent_kind == b.instance.agent_kind
        && strict_ids_equal(
            a.instance.conversation_id.as_deref(),
            b.instance.conversation_id.as_deref(),
        )
}

/// Unknown, empty, or missing identifiers MUST NEVER compare equal.
pub fn strict_ids_equal(left: Option<&str>, right: Option<&str>) -> bool {
    match (left, right) {
        (Some(a), Some(b)) => {
            let a = a.trim();
            let b = b.trim();
            !a.is_empty() && !b.is_empty() && a == b
        }
        _ => false,
    }
}

/// Validates a non-empty bounded identifier with no control or bidi characters.
pub fn validate_id(value: &str) -> Result<(), ReceiptError> {
    if value.trim().is_empty() {
        return Err(ReceiptError::InvalidInput("empty identifier"));
    }
    if value.len() > MAX_ID_LEN {
        return Err(ReceiptError::InvalidInput("identifier too long"));
    }
    if value.chars().any(is_forbidden_char) {
        return Err(ReceiptError::InvalidInput(
            "identifier contains forbidden characters",
        ));
    }
    Ok(())
}

/// Validates user-facing bounded text with no control or bidi override characters.
pub fn validate_text(value: &str, allow_empty: bool) -> Result<(), ReceiptError> {
    if !allow_empty && value.trim().is_empty() {
        return Err(ReceiptError::InvalidInput("empty text"));
    }
    if value.len() > MAX_TEXT_LEN {
        return Err(ReceiptError::InvalidInput("text too long"));
    }
    if value.chars().any(is_forbidden_char) {
        return Err(ReceiptError::InvalidInput(
            "text contains forbidden characters",
        ));
    }
    Ok(())
}

/// Validates hex SHA strings (7..=64 hex chars for git, or exact length when provided).
pub fn validate_hex_digest(value: &str, exact_len: Option<usize>) -> Result<(), ReceiptError> {
    if let Some(expected) = exact_len {
        if value.len() != expected {
            return Err(ReceiptError::InvalidInput("digest length mismatch"));
        }
    } else if !(7..=64).contains(&value.len()) {
        return Err(ReceiptError::InvalidInput("digest length out of range"));
    }
    if !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ReceiptError::InvalidInput("digest is not hexadecimal"));
    }
    Ok(())
}
