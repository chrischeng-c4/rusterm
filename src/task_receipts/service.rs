//! Core task assignment, report submission, and console review service (#503).

use super::model::{
    bindings_match_lifecycle, canonical_work_root, strict_ids_equal, validate_binding,
    validate_hex_digest, validate_id, validate_text, AgentKind, AssignRequest, CallerContext,
    CallerRole, CheckedRevision, DecisionRecord, DeliveryRecord, LiveAgentInstance, ReceiptError,
    ReportKind, ReviewRequest, ReviewVerdict, SubmitReportRequest, TabBinding, TaskRecord,
    TaskState, WorkerTargetContext,
};
use super::store::{IdempotencyEntry, IdempotencyRecord, ReceiptStore};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::Path;

pub struct TaskReceiptService<S> {
    store: S,
}

fn canonical_fingerprint<T: Serialize>(value: &T) -> Result<String, ReceiptError> {
    let bytes = serde_json::to_vec(value).map_err(|_| ReceiptError::InvalidInput("serialize"))?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    Ok(out)
}

fn check_spoofed_caller(
    caller: &CallerContext,
    claimed_caller_tab_id: Option<&str>,
) -> Result<(), ReceiptError> {
    if let Some(claimed) = claimed_caller_tab_id {
        if !strict_ids_equal(Some(claimed), Some(&caller.tab_id)) {
            return Err(ReceiptError::CallerIdentityMismatch);
        }
    }
    Ok(())
}

fn validate_checked_revision(rev: &CheckedRevision) -> Result<(), ReceiptError> {
    match rev {
        CheckedRevision::Code {
            branch, commit_sha, ..
        } => {
            validate_text(branch, false)?;
            validate_hex_digest(commit_sha, None)?;
        }
        CheckedRevision::Artifact {
            relative_path,
            sha256,
            ..
        } => {
            if relative_path.as_os_str().is_empty() {
                return Err(ReceiptError::InvalidInput("empty artifact path"));
            }
            validate_hex_digest(sha256, Some(64))?;
        }
    }
    Ok(())
}

fn verify_revision_work_root(
    rev: &CheckedRevision,
    trusted_root: &Path,
) -> Result<(), ReceiptError> {
    let claimed = match rev {
        CheckedRevision::Code { repo_root, .. } => repo_root,
        CheckedRevision::Artifact { workspace_root, .. } => workspace_root,
    };
    let canon_trusted = canonical_work_root(trusted_root)?;
    let canon_claimed = canonical_work_root(claimed)?;
    if canon_claimed != canon_trusted {
        return Err(ReceiptError::UntrustedWorkRoot);
    }
    Ok(())
}

impl<S: ReceiptStore> TaskReceiptService<S> {
    pub fn new(store: S) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    pub fn assign_task(
        &self,
        caller: &CallerContext,
        target_worker: &WorkerTargetContext,
        req: AssignRequest,
    ) -> Result<TaskRecord, ReceiptError> {
        // Authenticate and authorize caller BEFORE any idempotency lookup.
        check_spoofed_caller(caller, req.claimed_caller_tab_id.as_deref())?;
        if caller.role != CallerRole::Console {
            return Err(ReceiptError::UnauthorizedReviewer);
        }
        validate_id(&caller.profile_id)?;
        validate_id(&caller.workspace_key)?;
        validate_id(&caller.tab_id)?;
        validate_id(&target_worker.profile_id)?;
        validate_id(&target_worker.workspace_key)?;
        validate_id(&target_worker.tab_id)?;
        validate_id(&req.idempotency_key)?;
        validate_id(&req.task_id)?;
        validate_id(&req.assignment_id)?;
        validate_id(&req.worker_tab_id)?;
        validate_text(&req.summary, false)?;
        if !strict_ids_equal(Some(&target_worker.profile_id), Some(&caller.profile_id))
            || !strict_ids_equal(
                Some(&target_worker.workspace_key),
                Some(&caller.workspace_key),
            )
            || !strict_ids_equal(Some(&target_worker.tab_id), Some(&req.worker_tab_id))
        {
            return Err(ReceiptError::CallerIdentityMismatch);
        }

        // RED stub: skips strict target_worker.binding validation to expose missing checks.
        let worker_binding = target_worker.binding.clone().unwrap_or_else(|| TabBinding {
            tab_id: req.worker_tab_id.clone(),
            tab_reopen_epoch: 1,
            task_generation: 1,
            instance: LiveAgentInstance {
                shell_pid: 1,
                shell_started_us: 1,
                agent_pid: 1,
                agent_started_us: 1,
                agent_kind: AgentKind::Claude,
                conversation_id: Some("placeholder-red".to_owned()),
            },
            input_seq: 0,
        });

        // Work root MUST come from the server-derived worker target, NEVER the console caller.
        let server_work_root = target_worker
            .work_root
            .as_deref()
            .ok_or(ReceiptError::UntrustedWorkRoot)
            .and_then(canonical_work_root)?;

        let fp = canonical_fingerprint(&(&req, &server_work_root))?;

        self.store.with_write_tx(|snap| {
            if let Some(cached) = snap.check_idempotency(
                &caller.profile_id,
                &caller.workspace_key,
                &caller.tab_id,
                "assign",
                &req.idempotency_key,
                &fp,
            )? {
                return serde_json::from_str(&cached).map_err(|_| ReceiptError::StoreCorrupt);
            }

            let task = TaskRecord {
                task_id: req.task_id,
                assignment_id: req.assignment_id,
                profile_id: caller.profile_id.clone(),
                workspace_key: caller.workspace_key.clone(),
                worker_tab_id: req.worker_tab_id,
                intended_console_tab_id: caller.tab_id.clone(),
                server_work_root,
                work_kind: req.work_kind,
                binding: worker_binding,
                state: TaskState::Assigned,
                version: 1,
                summary: req.summary,
                latest_delivery_id: None,
                latest_decision_id: None,
                created_at_ms: req.now_ms,
                updated_at_ms: req.now_ms,
            };
            let encoded = serde_json::to_string(&task).map_err(|_| ReceiptError::StoreCorrupt)?;
            snap.insert_assignment(task.clone())?;
            snap.record_idempotency(IdempotencyRecord {
                profile_id: caller.profile_id.clone(),
                workspace_key: caller.workspace_key.clone(),
                caller_tab_id: caller.tab_id.clone(),
                op_kind: "assign".to_owned(),
                key: req.idempotency_key,
                entry: IdempotencyEntry {
                    fingerprint: fp,
                    response_json: encoded,
                },
            })?;
            Ok(task)
        })
    }

    pub fn submit_report(
        &self,
        caller: &CallerContext,
        req: SubmitReportRequest,
    ) -> Result<DeliveryRecord, ReceiptError> {
        // Authenticate and authorize caller BEFORE any idempotency lookup.
        check_spoofed_caller(caller, req.claimed_caller_tab_id.as_deref())?;
        if caller.role != CallerRole::Worker {
            return Err(ReceiptError::CallerIdentityMismatch);
        }
        validate_id(&caller.profile_id)?;
        validate_id(&caller.workspace_key)?;
        validate_id(&caller.tab_id)?;
        validate_id(&req.idempotency_key)?;
        validate_id(&req.task_id)?;
        validate_id(&req.assignment_id)?;
        validate_id(&req.delivery_id)?;
        validate_text(&req.summary, false)?;
        validate_checked_revision(&req.checked_revision)?;

        let caller_binding = caller
            .binding
            .as_ref()
            .ok_or(ReceiptError::UnknownIdentity)?;
        validate_binding(caller_binding)?;
        if !strict_ids_equal(Some(&caller.tab_id), Some(&caller_binding.tab_id)) {
            return Err(ReceiptError::CallerIdentityMismatch);
        }

        let fp = canonical_fingerprint(&req)?;

        self.store.with_write_tx(|snap| {
            let mut task = snap
                .get_task(&caller.profile_id, &req.task_id)
                .cloned()
                .ok_or(ReceiptError::NotFound)?;

            if !strict_ids_equal(Some(&caller.workspace_key), Some(&task.workspace_key))
                || !strict_ids_equal(Some(&caller.tab_id), Some(&task.worker_tab_id))
            {
                return Err(ReceiptError::CallerIdentityMismatch);
            }
            if !strict_ids_equal(Some(&req.assignment_id), Some(&task.assignment_id)) {
                return Err(ReceiptError::NotLatestAssignment);
            }

            if let Some(cached) = snap.check_idempotency(
                &caller.profile_id,
                &caller.workspace_key,
                &caller.tab_id,
                "submit",
                &req.idempotency_key,
                &fp,
            )? {
                return serde_json::from_str(&cached).map_err(|_| ReceiptError::StoreCorrupt);
            }

            // Enforce trusted server work root strictly (missing/empty roots fail closed).
            let caller_root = caller
                .work_root
                .as_deref()
                .ok_or(ReceiptError::UntrustedWorkRoot)
                .and_then(canonical_work_root)?;
            let task_root = canonical_work_root(&task.server_work_root)?;
            if caller_root != task_root {
                return Err(ReceiptError::UntrustedWorkRoot);
            }
            verify_revision_work_root(&req.checked_revision, &task_root)?;

            // Strict state transitions: multiple independent tasks on the same tab may each submit.
            if !matches!(
                task.state,
                TaskState::Assigned | TaskState::Blocked | TaskState::Returned
            ) {
                return Err(ReceiptError::InvalidStateTransition);
            }

            if !bindings_match_lifecycle(caller_binding, &task.binding) {
                return Err(ReceiptError::UnknownIdentity);
            }

            if let Some(existing) = snap.get_delivery(&caller.profile_id, &req.delivery_id) {
                if existing.returned_terminal {
                    return Err(ReceiptError::DeliveryAlreadyReturned);
                }
                return Err(ReceiptError::DuplicateId);
            }

            let expected_version = task.version;
            let delivery = DeliveryRecord {
                delivery_id: req.delivery_id.clone(),
                task_id: task.task_id.clone(),
                assignment_id: task.assignment_id.clone(),
                report_kind: req.report_kind,
                author_agent: caller_binding.instance.agent_kind,
                worker_tab_id: task.worker_tab_id.clone(),
                binding: caller_binding.clone(),
                checked_revision: req.checked_revision,
                pr_hint: req.pr_hint,
                checks: req.checks,
                evidence_refs: req.evidence_refs,
                unverified_parts: req.unverified_parts,
                summary: req.summary,
                returned_terminal: false,
                reported_at_ms: req.now_ms,
            };

            task.state = match req.report_kind {
                ReportKind::Delivery => TaskState::Submitted,
                ReportKind::Blocked => TaskState::Blocked,
            };
            task.version += 1;
            task.latest_delivery_id = Some(req.delivery_id);
            task.latest_decision_id = None;
            task.updated_at_ms = req.now_ms;

            let encoded =
                serde_json::to_string(&delivery).map_err(|_| ReceiptError::StoreCorrupt)?;
            snap.insert_delivery(&caller.profile_id, delivery.clone(), task, expected_version)?;
            snap.record_idempotency(IdempotencyRecord {
                profile_id: caller.profile_id.clone(),
                workspace_key: caller.workspace_key.clone(),
                caller_tab_id: caller.tab_id.clone(),
                op_kind: "submit".to_owned(),
                key: req.idempotency_key,
                entry: IdempotencyEntry {
                    fingerprint: fp,
                    response_json: encoded,
                },
            })?;
            Ok(delivery)
        })
    }

    pub fn review_delivery(
        &self,
        caller: &CallerContext,
        req: ReviewRequest,
    ) -> Result<DecisionRecord, ReceiptError> {
        // Authenticate and authorize caller BEFORE any idempotency lookup.
        check_spoofed_caller(caller, req.claimed_caller_tab_id.as_deref())?;
        if caller.role != CallerRole::Console {
            return Err(ReceiptError::UnauthorizedReviewer);
        }
        validate_id(&caller.profile_id)?;
        validate_id(&caller.workspace_key)?;
        validate_id(&caller.tab_id)?;
        validate_id(&req.idempotency_key)?;
        validate_id(&req.decision_id)?;
        validate_id(&req.task_id)?;
        validate_id(&req.assignment_id)?;
        validate_id(&req.delivery_id)?;
        validate_text(&req.reviewed_revision_key, false)?;
        validate_text(&req.reason_code, false)?;
        validate_text(&req.note, true)?;

        let fp = canonical_fingerprint(&req)?;

        self.store.with_write_tx(|snap| {
            let mut task = snap
                .get_task(&caller.profile_id, &req.task_id)
                .cloned()
                .ok_or(ReceiptError::NotFound)?;

            if !strict_ids_equal(Some(&caller.tab_id), Some(&task.intended_console_tab_id))
                || !strict_ids_equal(Some(&caller.workspace_key), Some(&task.workspace_key))
            {
                return Err(ReceiptError::UnauthorizedReviewer);
            }
            if !strict_ids_equal(
                req.current_workspace_console_tab_id.as_deref(),
                Some(&task.intended_console_tab_id),
            ) {
                return Err(ReceiptError::ConsoleChanged);
            }
            if !strict_ids_equal(Some(&req.assignment_id), Some(&task.assignment_id)) {
                return Err(ReceiptError::NotLatestAssignment);
            }

            if let Some(cached) = snap.check_idempotency(
                &caller.profile_id,
                &caller.workspace_key,
                &caller.tab_id,
                "review",
                &req.idempotency_key,
                &fp,
            )? {
                return serde_json::from_str(&cached).map_err(|_| ReceiptError::StoreCorrupt);
            }

            // Check specific delivery conditions before generic state transition error.
            if let Some(existing) = snap.get_delivery(&caller.profile_id, &req.delivery_id) {
                if existing.report_kind == ReportKind::Blocked {
                    return Err(ReceiptError::BlockedReportNotReviewable);
                }
                if existing.returned_terminal {
                    return Err(ReceiptError::DeliveryAlreadyReturned);
                }
            }

            if task.state != TaskState::Submitted {
                return Err(ReceiptError::InvalidStateTransition);
            }

            let mut delivery = snap
                .get_delivery(&caller.profile_id, &req.delivery_id)
                .cloned()
                .ok_or(ReceiptError::NotFound)?;
            if delivery.task_id != task.task_id
                || delivery.assignment_id != task.assignment_id
                || delivery.worker_tab_id != task.worker_tab_id
            {
                return Err(ReceiptError::NotLatestDelivery);
            }
            if delivery.report_kind != ReportKind::Delivery {
                return Err(ReceiptError::BlockedReportNotReviewable);
            }
            if delivery.returned_terminal {
                return Err(ReceiptError::DeliveryAlreadyReturned);
            }
            if !strict_ids_equal(Some(&req.delivery_id), task.latest_delivery_id.as_deref()) {
                return Err(ReceiptError::NotLatestDelivery);
            }
            validate_binding(&delivery.binding)?;
            if delivery.author_agent != delivery.binding.instance.agent_kind
                || !bindings_match_lifecycle(&delivery.binding, &task.binding)
            {
                return Err(ReceiptError::UnknownIdentity);
            }
            verify_revision_work_root(&delivery.checked_revision, &task.server_work_root)?;
            if delivery.checked_revision.key() != req.reviewed_revision_key {
                return Err(ReceiptError::RevisionMismatch);
            }

            let expected_version = task.version;
            let decision = DecisionRecord {
                decision_id: req.decision_id.clone(),
                task_id: task.task_id.clone(),
                assignment_id: task.assignment_id.clone(),
                delivery_id: delivery.delivery_id.clone(),
                reviewed_revision_key: req.reviewed_revision_key,
                reviewer_tab_id: caller.tab_id.clone(),
                verdict: req.verdict,
                reason_code: req.reason_code,
                note: req.note,
                decided_at_ms: req.now_ms,
            };

            let updated_delivery = match req.verdict {
                ReviewVerdict::Accept => {
                    task.state = TaskState::Accepted;
                    None
                }
                ReviewVerdict::Return => {
                    delivery.returned_terminal = true;
                    task.state = TaskState::Returned;
                    Some(delivery)
                }
            };
            task.version += 1;
            task.latest_decision_id = Some(req.decision_id);
            task.updated_at_ms = req.now_ms;

            let encoded =
                serde_json::to_string(&decision).map_err(|_| ReceiptError::StoreCorrupt)?;
            snap.insert_decision(
                &caller.profile_id,
                decision.clone(),
                updated_delivery,
                task,
                expected_version,
            )?;
            snap.record_idempotency(IdempotencyRecord {
                profile_id: caller.profile_id.clone(),
                workspace_key: caller.workspace_key.clone(),
                caller_tab_id: caller.tab_id.clone(),
                op_kind: "review".to_owned(),
                key: req.idempotency_key,
                entry: IdempotencyEntry {
                    fingerprint: fp,
                    response_json: encoded,
                },
            })?;
            Ok(decision)
        })
    }

    pub fn get_task(&self, profile_id: &str, task_id: &str) -> Result<TaskRecord, ReceiptError> {
        self.store
            .get_task(profile_id, task_id)?
            .ok_or(ReceiptError::NotFound)
    }

    pub fn list_tasks_for_workspace(
        &self,
        profile_id: &str,
        workspace_key: &str,
    ) -> Result<Vec<TaskRecord>, ReceiptError> {
        self.store
            .list_tasks_for_workspace(profile_id, workspace_key)
    }
}
