//! Shared CLI and MCP command request/response layer for task receipts (#503).
//!
//! Supports assign, report, accept, return, and list operations using server-derived
//! caller and target contexts. Strictly forbids any command from closing tabs on
//! a human's behalf.

use super::model::{
    strict_ids_equal, validate_id, AgentKind, AssignRequest, CallerContext, CheckRecord,
    CheckedRevision, DecisionRecord, DeliveryRecord, EvidenceRef, PrHint, ReceiptError, ReportKind,
    ReviewRequest, ReviewVerdict, SubmitReportRequest, TaskRecord, TaskState, WorkKind,
    WorkerTargetContext,
};
use super::service::TaskReceiptService;
use super::store::ReceiptStore;
use serde::{Deserialize, Serialize};
use serde_json::Value;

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

fn is_forbidden_close_verb(raw: &str) -> bool {
    let normalized = raw.trim().to_ascii_lowercase().replace('-', "_");
    matches!(
        normalized.as_str(),
        "close"
            | "soft_close"
            | "force_close"
            | "close_tab"
            | "close_tabs"
            | "close_selected"
            | "execute_close"
            | "dismiss"
            | "kill"
            | "sleep"
    )
}

pub fn parse_cli_verb(verb: &str) -> Result<CommandVerb, CommandError> {
    if is_forbidden_close_verb(verb) {
        return Err(CommandError::CloseForbidden);
    }
    match verb.trim().to_ascii_lowercase().as_str() {
        "assign" => Ok(CommandVerb::Assign),
        "report" => Ok(CommandVerb::Report),
        "accept" => Ok(CommandVerb::Accept),
        "return" => Ok(CommandVerb::Return),
        "list" => Ok(CommandVerb::List),
        other => Err(CommandError::InvalidCommand(format!(
            "unsupported command verb: {other}"
        ))),
    }
}

pub fn parse_command_json(raw: &str) -> Result<TaskReceiptCommand, CommandError> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|err| CommandError::InvalidCommand(format!("invalid json: {err}")))?;
    let Some(obj) = value.as_object() else {
        return Err(CommandError::InvalidCommand(
            "command payload must be a json object".to_owned(),
        ));
    };
    let Some(action) = obj.get("action").and_then(Value::as_str) else {
        return Err(CommandError::InvalidCommand(
            "command payload missing action string".to_owned(),
        ));
    };
    if is_forbidden_close_verb(action) {
        return Err(CommandError::CloseForbidden);
    }
    serde_json::from_value(value)
        .map_err(|err| CommandError::InvalidCommand(format!("invalid command payload: {err}")))
}

fn task_summary_view(
    task: &TaskRecord,
    delivery: Option<&DeliveryRecord>,
    decision: Option<&DecisionRecord>,
) -> TaskSummaryView {
    TaskSummaryView {
        task_id: task.task_id.clone(),
        assignment_id: task.assignment_id.clone(),
        worker_tab_id: task.worker_tab_id.clone(),
        agent_kind: task.binding.instance.agent_kind,
        work_kind: task.work_kind,
        state: task.state,
        version: task.version,
        summary: task.summary.clone(),
        latest_delivery_id: task.latest_delivery_id.clone(),
        latest_decision_id: task.latest_decision_id.clone(),
        latest_verdict: decision.map(|d| d.verdict),
        latest_report_kind: delivery.map(|d| d.report_kind),
        updated_at_ms: task.updated_at_ms,
    }
}

fn delivery_summary_view(delivery: &DeliveryRecord) -> DeliverySummaryView {
    DeliverySummaryView {
        delivery_id: delivery.delivery_id.clone(),
        task_id: delivery.task_id.clone(),
        assignment_id: delivery.assignment_id.clone(),
        worker_tab_id: delivery.worker_tab_id.clone(),
        report_kind: delivery.report_kind,
        revision_key: delivery.checked_revision.key(),
        summary: delivery.summary.clone(),
        returned_terminal: delivery.returned_terminal,
        reported_at_ms: delivery.reported_at_ms,
    }
}

fn decision_summary_view(decision: &DecisionRecord) -> DecisionSummaryView {
    DecisionSummaryView {
        decision_id: decision.decision_id.clone(),
        task_id: decision.task_id.clone(),
        assignment_id: decision.assignment_id.clone(),
        delivery_id: decision.delivery_id.clone(),
        reviewed_revision_key: decision.reviewed_revision_key.clone(),
        verdict: decision.verdict,
        reason_code: decision.reason_code.clone(),
        note: decision.note.clone(),
        decided_at_ms: decision.decided_at_ms,
    }
}

pub fn execute_command<S: ReceiptStore>(
    service: &TaskReceiptService<S>,
    ctx: &CommandContext<'_>,
    cmd: TaskReceiptCommand,
) -> Result<TaskReceiptCommandOutput, CommandError> {
    match cmd {
        TaskReceiptCommand::Assign(input) => {
            let target = ctx.target_worker.ok_or(CommandError::MissingTargetWorker)?;
            let task = service.assign_task(
                ctx.caller,
                target,
                AssignRequest {
                    idempotency_key: input.idempotency_key,
                    task_id: input.task_id,
                    assignment_id: input.assignment_id,
                    worker_tab_id: input.worker_tab_id,
                    work_kind: input.work_kind,
                    summary: input.summary,
                    claimed_caller_tab_id: input.claimed_caller_tab_id,
                    now_ms: input.now_ms,
                },
            )?;
            Ok(TaskReceiptCommandOutput::Assigned(task_summary_view(
                &task, None, None,
            )))
        }
        TaskReceiptCommand::Report(input) => {
            let delivery = service.submit_report(
                ctx.caller,
                SubmitReportRequest {
                    idempotency_key: input.idempotency_key,
                    task_id: input.task_id,
                    assignment_id: input.assignment_id,
                    delivery_id: input.delivery_id,
                    report_kind: input.report_kind,
                    checked_revision: input.checked_revision,
                    pr_hint: input.pr_hint,
                    checks: input.checks,
                    evidence_refs: input.evidence_refs,
                    unverified_parts: input.unverified_parts,
                    summary: input.summary,
                    claimed_caller_tab_id: input.claimed_caller_tab_id,
                    now_ms: input.now_ms,
                },
            )?;
            Ok(TaskReceiptCommandOutput::Reported(delivery_summary_view(
                &delivery,
            )))
        }
        TaskReceiptCommand::Accept(input) => {
            let decision = service.review_delivery(
                ctx.caller,
                ReviewRequest {
                    idempotency_key: input.idempotency_key,
                    decision_id: input.decision_id,
                    task_id: input.task_id,
                    assignment_id: input.assignment_id,
                    delivery_id: input.delivery_id,
                    reviewed_revision_key: input.reviewed_revision_key,
                    verdict: ReviewVerdict::Accept,
                    reason_code: input.reason_code,
                    note: input.note,
                    current_workspace_console_tab_id: ctx
                        .current_workspace_console_tab_id
                        .map(str::to_owned),
                    claimed_caller_tab_id: input.claimed_caller_tab_id,
                    now_ms: input.now_ms,
                },
            )?;
            Ok(TaskReceiptCommandOutput::Accepted(decision_summary_view(
                &decision,
            )))
        }
        TaskReceiptCommand::Return(input) => {
            let decision = service.review_delivery(
                ctx.caller,
                ReviewRequest {
                    idempotency_key: input.idempotency_key,
                    decision_id: input.decision_id,
                    task_id: input.task_id,
                    assignment_id: input.assignment_id,
                    delivery_id: input.delivery_id,
                    reviewed_revision_key: input.reviewed_revision_key,
                    verdict: ReviewVerdict::Return,
                    reason_code: input.reason_code,
                    note: input.note,
                    current_workspace_console_tab_id: ctx
                        .current_workspace_console_tab_id
                        .map(str::to_owned),
                    claimed_caller_tab_id: input.claimed_caller_tab_id,
                    now_ms: input.now_ms,
                },
            )?;
            Ok(TaskReceiptCommandOutput::Returned(decision_summary_view(
                &decision,
            )))
        }
        TaskReceiptCommand::List(input) => {
            if let Some(claimed) = input.claimed_caller_tab_id.as_deref() {
                if !strict_ids_equal(Some(claimed), Some(&ctx.caller.tab_id)) {
                    return Err(CommandError::Service(ReceiptError::CallerIdentityMismatch));
                }
            }
            validate_id(&ctx.caller.profile_id)?;
            validate_id(&ctx.caller.workspace_key)?;
            validate_id(&ctx.caller.tab_id)?;
            if let Some(ref filter_tab) = input.worker_tab_id {
                validate_id(filter_tab)?;
            }

            let snap = service.store().read_consistent_snapshot()?;
            let mut tasks: Vec<TaskSummaryView> = snap
                .tasks
                .get(&ctx.caller.profile_id)
                .map(|map| {
                    map.values()
                        .filter(|t| t.workspace_key == ctx.caller.workspace_key)
                        .filter(|t| {
                            input
                                .worker_tab_id
                                .as_deref()
                                .is_none_or(|tab_id| t.worker_tab_id == tab_id)
                        })
                        .map(|t| {
                            let d = t
                                .latest_delivery_id
                                .as_deref()
                                .and_then(|id| snap.get_delivery(&ctx.caller.profile_id, id));
                            let dec = t
                                .latest_decision_id
                                .as_deref()
                                .and_then(|id| snap.get_decision(&ctx.caller.profile_id, id));
                            task_summary_view(t, d, dec)
                        })
                        .collect()
                })
                .unwrap_or_default();
            tasks.sort_by(|a, b| a.task_id.cmp(&b.task_id));

            Ok(TaskReceiptCommandOutput::Listed(ListTasksView {
                workspace_key: ctx.caller.workspace_key.clone(),
                tasks,
            }))
        }
    }
}

fn state_label(state: TaskState) -> &'static str {
    match state {
        TaskState::Assigned => "已指派",
        TaskState::Submitted => "等待確認",
        TaskState::Blocked => "阻塞回報",
        TaskState::Returned => "已退回",
        TaskState::Accepted => "已驗收",
        TaskState::Invalidated => "已失效",
    }
}

fn agent_label(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Claude => "Claude",
        AgentKind::Codex => "Codex",
        AgentKind::Agy => "Antigravity",
    }
}

impl TaskReceiptCommandOutput {
    pub fn render_text(&self) -> String {
        match self {
            Self::Assigned(t) => format!(
                "已指派：{}（{} · {}）{}",
                t.task_id,
                t.worker_tab_id,
                agent_label(t.agent_kind),
                t.summary
            ),
            Self::Reported(d) => {
                let label = match d.report_kind {
                    ReportKind::Delivery => "交件回報",
                    ReportKind::Blocked => "阻塞回報",
                };
                format!("{label}：{}（{}）{}", d.task_id, d.delivery_id, d.summary)
            }
            Self::Accepted(dec) => format!(
                "已驗收：{}（交件 {} · {}）",
                dec.task_id, dec.delivery_id, dec.reason_code
            ),
            Self::Returned(dec) => format!(
                "已退回：{}（交件 {} · {}）",
                dec.task_id, dec.delivery_id, dec.reason_code
            ),
            Self::Listed(list) => {
                if list.tasks.is_empty() {
                    return "目前沒有任務紀錄。".to_owned();
                }
                let mut lines = Vec::with_capacity(list.tasks.len());
                for t in &list.tasks {
                    lines.push(format!(
                        "{} [{}] {} · {} — {}",
                        t.task_id,
                        state_label(t.state),
                        t.worker_tab_id,
                        agent_label(t.agent_kind),
                        t.summary
                    ));
                }
                lines.join("\n")
            }
        }
    }
}
