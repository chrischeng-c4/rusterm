//! Shared CLI and MCP command request/response layer for task receipts (#503).
//!
//! Supports assign, report, accept, return, and list operations using server-derived
//! caller and target contexts. Strictly forbids any command from closing tabs on
//! a human's behalf.

use super::model::{
    AgentKind, CallerContext, CheckRecord, CheckedRevision, EvidenceRef, PrHint, ReceiptError,
    ReportKind, ReviewVerdict, TaskState, WorkKind, WorkerTargetContext,
};
use super::service::TaskReceiptService;
use super::store::ReceiptStore;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandVerb {
    Assign,
    Report,
    Accept,
    Return,
    List,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignCommandInput {
    pub idempotency_key: String,
    pub task_id: String,
    pub assignment_id: String,
    pub worker_tab_id: String,
    pub work_kind: WorkKind,
    pub summary: String,
    #[serde(default)]
    pub claimed_caller_tab_id: Option<String>,
    pub now_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportCommandInput {
    pub idempotency_key: String,
    pub task_id: String,
    pub assignment_id: String,
    pub delivery_id: String,
    pub report_kind: ReportKind,
    pub checked_revision: CheckedRevision,
    #[serde(default)]
    pub pr_hint: Option<PrHint>,
    #[serde(default)]
    pub checks: Vec<CheckRecord>,
    #[serde(default)]
    pub evidence_refs: Vec<EvidenceRef>,
    #[serde(default)]
    pub unverified_parts: Vec<String>,
    pub summary: String,
    #[serde(default)]
    pub claimed_caller_tab_id: Option<String>,
    pub now_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewCommandInput {
    pub idempotency_key: String,
    pub decision_id: String,
    pub task_id: String,
    pub assignment_id: String,
    pub delivery_id: String,
    pub reviewed_revision_key: String,
    pub reason_code: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub claimed_caller_tab_id: Option<String>,
    pub now_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListCommandInput {
    #[serde(default)]
    pub worker_tab_id: Option<String>,
    #[serde(default)]
    pub claimed_caller_tab_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TaskReceiptCommand {
    Assign(AssignCommandInput),
    Report(ReportCommandInput),
    Accept(ReviewCommandInput),
    Return(ReviewCommandInput),
    List(ListCommandInput),
}

/// Server-derived execution context supplied by the control plane / CLI / MCP host.
#[derive(Clone, Debug)]
pub struct CommandContext<'a> {
    pub caller: &'a CallerContext,
    pub target_worker: Option<&'a WorkerTargetContext>,
    pub current_workspace_console_tab_id: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandError {
    CloseForbidden,
    InvalidCommand(String),
    MissingTargetWorker,
    Service(ReceiptError),
}

impl From<ReceiptError> for CommandError {
    fn from(value: ReceiptError) -> Self {
        Self::Service(value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSummaryView {
    pub task_id: String,
    pub assignment_id: String,
    pub worker_tab_id: String,
    pub agent_kind: AgentKind,
    pub work_kind: WorkKind,
    pub state: TaskState,
    pub version: u64,
    pub summary: String,
    pub latest_delivery_id: Option<String>,
    pub latest_decision_id: Option<String>,
    pub latest_verdict: Option<ReviewVerdict>,
    pub latest_report_kind: Option<ReportKind>,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliverySummaryView {
    pub delivery_id: String,
    pub task_id: String,
    pub assignment_id: String,
    pub worker_tab_id: String,
    pub report_kind: ReportKind,
    pub revision_key: String,
    pub summary: String,
    pub returned_terminal: bool,
    pub reported_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionSummaryView {
    pub decision_id: String,
    pub task_id: String,
    pub assignment_id: String,
    pub delivery_id: String,
    pub reviewed_revision_key: String,
    pub verdict: ReviewVerdict,
    pub reason_code: String,
    pub note: String,
    pub decided_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListTasksView {
    pub workspace_key: String,
    pub tasks: Vec<TaskSummaryView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskReceiptCommandOutput {
    Assigned(TaskSummaryView),
    Reported(DeliverySummaryView),
    Accepted(DecisionSummaryView),
    Returned(DecisionSummaryView),
    Listed(ListTasksView),
}

pub fn parse_cli_verb(_verb: &str) -> Result<CommandVerb, CommandError> {
    unimplemented!("parse_cli_verb not yet implemented")
}

pub fn parse_command_json(_raw: &str) -> Result<TaskReceiptCommand, CommandError> {
    unimplemented!("parse_command_json not yet implemented")
}

pub fn execute_command<S: ReceiptStore>(
    _service: &TaskReceiptService<S>,
    _ctx: &CommandContext<'_>,
    _cmd: TaskReceiptCommand,
) -> Result<TaskReceiptCommandOutput, CommandError> {
    unimplemented!("execute_command not yet implemented")
}

impl TaskReceiptCommandOutput {
    pub fn render_text(&self) -> String {
        unimplemented!("TaskReceiptCommandOutput::render_text not yet implemented")
    }
}
