//! Storage abstraction and restart-capable in-memory test store (#503).
//!
//! Production persistence will share the RSQLite layer finalized in #502 while
//! keeping separate tables and lifecycle from the mailbox.

use super::model::{
    bindings_match_lifecycle, strict_ids_equal, validate_binding, validate_hex_digest, validate_id,
    work_kind_matches_revision, AssignRequest, DecisionRecord, DeliveryRecord, ReceiptError,
    ReportKind, ReviewRequest, ReviewVerdict, SubmitReportRequest, TaskRecord, TaskState,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdempotencyEntry {
    pub fingerprint: String,
    pub response_json: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabLatestEntry {
    pub profile_id: String,
    pub tab_id: String,
    pub task_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabTasksEntry {
    pub profile_id: String,
    pub tab_id: String,
    pub task_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdempotencyRecord {
    pub profile_id: String,
    pub workspace_key: String,
    pub caller_tab_id: String,
    pub op_kind: String,
    pub key: String,
    pub entry: IdempotencyEntry,
}

/// Profile-partitioned snapshot enabling restart testing and consistency checks.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StoreSnapshot {
    pub schema_version: u32,
    pub store_revision: u64,
    /// Outer key: `profile_id`, inner key: `task_id`.
    pub tasks: BTreeMap<String, BTreeMap<String, TaskRecord>>,
    /// Outer key: `profile_id`, inner key: `assignment_id` -> `task_id`.
    pub assignments: BTreeMap<String, BTreeMap<String, String>>,
    /// Outer key: `profile_id`, inner key: `delivery_id`.
    pub deliveries: BTreeMap<String, BTreeMap<String, DeliveryRecord>>,
    /// Outer key: `profile_id`, inner key: `decision_id`.
    pub decisions: BTreeMap<String, BTreeMap<String, DecisionRecord>>,
    pub latest_task_by_tab: Vec<TabLatestEntry>,
    pub tasks_by_tab: Vec<TabTasksEntry>,
    pub idempotency: Vec<IdempotencyRecord>,
}

impl StoreSnapshot {
    pub fn check_idempotency(
        &self,
        profile_id: &str,
        workspace_key: &str,
        caller_tab_id: &str,
        op_kind: &str,
        key: &str,
        fingerprint: &str,
    ) -> Result<Option<String>, ReceiptError> {
        match self.idempotency.iter().find(|r| {
            r.profile_id == profile_id
                && r.workspace_key == workspace_key
                && r.caller_tab_id == caller_tab_id
                && r.op_kind == op_kind
                && r.key == key
        }) {
            Some(rec) if rec.entry.fingerprint == fingerprint => {
                Ok(Some(rec.entry.response_json.clone()))
            }
            Some(_) => Err(ReceiptError::IdempotencyConflict),
            None => Ok(None),
        }
    }

    pub fn record_idempotency(&mut self, record: IdempotencyRecord) -> Result<(), ReceiptError> {
        if let Some(existing) = self.idempotency.iter().find(|r| {
            r.profile_id == record.profile_id
                && r.workspace_key == record.workspace_key
                && r.caller_tab_id == record.caller_tab_id
                && r.op_kind == record.op_kind
                && r.key == record.key
        }) {
            if existing.entry.fingerprint != record.entry.fingerprint {
                return Err(ReceiptError::IdempotencyConflict);
            }
            return Ok(());
        }
        self.idempotency.push(record);
        Ok(())
    }

    pub fn get_task(&self, profile_id: &str, task_id: &str) -> Option<&TaskRecord> {
        self.tasks.get(profile_id)?.get(task_id)
    }

    pub fn get_delivery(&self, profile_id: &str, delivery_id: &str) -> Option<&DeliveryRecord> {
        self.deliveries.get(profile_id)?.get(delivery_id)
    }

    pub fn get_decision(&self, profile_id: &str, decision_id: &str) -> Option<&DecisionRecord> {
        self.decisions.get(profile_id)?.get(decision_id)
    }

    pub fn latest_task_for_tab(&self, profile_id: &str, tab_id: &str) -> Option<&TaskRecord> {
        self.latest_task_by_tab
            .iter()
            .find(|e| e.profile_id == profile_id && e.tab_id == tab_id)
            .and_then(|e| self.get_task(profile_id, &e.task_id))
    }

    pub fn tasks_for_tab(&self, profile_id: &str, tab_id: &str) -> Vec<&TaskRecord> {
        let Some(entry) = self
            .tasks_by_tab
            .iter()
            .find(|e| e.profile_id == profile_id && e.tab_id == tab_id)
        else {
            return Vec::new();
        };
        entry
            .task_ids
            .iter()
            .filter_map(|id| self.get_task(profile_id, id))
            .collect()
    }

    /// Computes a deterministic SHA-256 digest covering all tasks, latest pointer,
    /// deliveries, and decisions for `(profile_id, tab_id)`.
    pub fn tab_receipt_digest(
        &self,
        profile_id: &str,
        tab_id: &str,
    ) -> Result<String, ReceiptError> {
        #[derive(Serialize)]
        struct TabDigestPayload<'a> {
            profile_id: &'a str,
            tab_id: &'a str,
            latest_task_id: Option<&'a str>,
            tasks: Vec<TaskDigestItem<'a>>,
        }

        #[derive(Serialize)]
        struct TaskDigestItem<'a> {
            task: &'a TaskRecord,
            latest_delivery: Option<&'a DeliveryRecord>,
            latest_decision: Option<&'a DecisionRecord>,
        }

        let latest_task_id = self
            .latest_task_by_tab
            .iter()
            .find(|e| e.profile_id == profile_id && e.tab_id == tab_id)
            .map(|e| e.task_id.as_str());

        let mut tasks = self.tasks_for_tab(profile_id, tab_id);
        tasks.sort_by(|a, b| a.task_id.cmp(&b.task_id));

        let items = tasks
            .into_iter()
            .map(|task| TaskDigestItem {
                latest_delivery: task
                    .latest_delivery_id
                    .as_deref()
                    .and_then(|id| self.get_delivery(profile_id, id)),
                latest_decision: task
                    .latest_decision_id
                    .as_deref()
                    .and_then(|id| self.get_decision(profile_id, id)),
                task,
            })
            .collect();

        let payload = TabDigestPayload {
            profile_id,
            tab_id,
            latest_task_id,
            tasks: items,
        };
        let bytes = serde_json::to_vec(&payload).map_err(|_| ReceiptError::StoreCorrupt)?;
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let digest = hasher.finalize();
        let mut out = String::with_capacity(64);
        for byte in digest {
            out.push_str(&format!("{byte:02x}"));
        }
        Ok(out)
    }

    pub fn insert_assignment(&mut self, task: TaskRecord) -> Result<(), ReceiptError> {
        let profile = task.profile_id.clone();
        let task_id = task.task_id.clone();
        let asgn_id = task.assignment_id.clone();
        let tab_id = task.worker_tab_id.clone();

        if self
            .tasks
            .get(&profile)
            .is_some_and(|m| m.contains_key(&task_id))
        {
            return Err(ReceiptError::DuplicateId);
        }
        if self
            .assignments
            .get(&profile)
            .is_some_and(|m| m.contains_key(&asgn_id))
        {
            return Err(ReceiptError::DuplicateId);
        }

        self.tasks
            .entry(profile.clone())
            .or_default()
            .insert(task_id.clone(), task);
        self.assignments
            .entry(profile.clone())
            .or_default()
            .insert(asgn_id, task_id.clone());

        if let Some(latest) = self
            .latest_task_by_tab
            .iter_mut()
            .find(|e| e.profile_id == profile && e.tab_id == tab_id)
        {
            latest.task_id = task_id.clone();
        } else {
            self.latest_task_by_tab.push(TabLatestEntry {
                profile_id: profile.clone(),
                tab_id: tab_id.clone(),
                task_id: task_id.clone(),
            });
        }
        if let Some(list) = self
            .tasks_by_tab
            .iter_mut()
            .find(|e| e.profile_id == profile && e.tab_id == tab_id)
        {
            if !list.task_ids.contains(&task_id) {
                list.task_ids.push(task_id);
            }
        } else {
            self.tasks_by_tab.push(TabTasksEntry {
                profile_id: profile,
                tab_id,
                task_ids: vec![task_id],
            });
        }
        self.store_revision = self.store_revision.saturating_add(1);
        Ok(())
    }

    pub fn insert_delivery(
        &mut self,
        profile_id: &str,
        delivery: DeliveryRecord,
        updated_task: TaskRecord,
        expected_version: u64,
    ) -> Result<(), ReceiptError> {
        let Some(current) = self.get_task(profile_id, &updated_task.task_id) else {
            return Err(ReceiptError::NotFound);
        };
        if current.version != expected_version {
            return Err(ReceiptError::VersionConflict);
        }
        if self
            .deliveries
            .get(profile_id)
            .is_some_and(|m| m.contains_key(&delivery.delivery_id))
        {
            return Err(ReceiptError::DuplicateId);
        }

        self.deliveries
            .entry(profile_id.to_owned())
            .or_default()
            .insert(delivery.delivery_id.clone(), delivery);
        self.tasks
            .entry(profile_id.to_owned())
            .or_default()
            .insert(updated_task.task_id.clone(), updated_task);
        self.store_revision = self.store_revision.saturating_add(1);
        Ok(())
    }

    pub fn insert_decision(
        &mut self,
        profile_id: &str,
        decision: DecisionRecord,
        updated_delivery: Option<DeliveryRecord>,
        updated_task: TaskRecord,
        expected_version: u64,
    ) -> Result<(), ReceiptError> {
        let Some(current) = self.get_task(profile_id, &updated_task.task_id) else {
            return Err(ReceiptError::NotFound);
        };
        if current.version != expected_version {
            return Err(ReceiptError::VersionConflict);
        }
        if self
            .decisions
            .get(profile_id)
            .is_some_and(|m| m.contains_key(&decision.decision_id))
        {
            return Err(ReceiptError::DuplicateId);
        }

        self.decisions
            .entry(profile_id.to_owned())
            .or_default()
            .insert(decision.decision_id.clone(), decision);
        if let Some(delivery) = updated_delivery {
            self.deliveries
                .entry(profile_id.to_owned())
                .or_default()
                .insert(delivery.delivery_id.clone(), delivery);
        }
        self.tasks
            .entry(profile_id.to_owned())
            .or_default()
            .insert(updated_task.task_id.clone(), updated_task);
        self.store_revision = self.store_revision.saturating_add(1);
        Ok(())
    }

    /// Verifies full bidirectional relational integrity across tasks, assignments,
    /// deliveries, decisions, and per-tab index tables.
    pub fn validate_consistency(&self) -> Result<(), ReceiptError> {
        if self.schema_version != 1 {
            return Err(ReceiptError::StoreCorrupt);
        }

        // 1. Validate latest_task_by_tab uniqueness and forward refs.
        let mut latest_keys: BTreeMap<(&str, &str), &str> = BTreeMap::new();
        for latest in &self.latest_task_by_tab {
            let key = (latest.profile_id.as_str(), latest.tab_id.as_str());
            if latest_keys.insert(key, latest.task_id.as_str()).is_some() {
                return Err(ReceiptError::StoreCorrupt);
            }
            let Some(task) = self.get_task(&latest.profile_id, &latest.task_id) else {
                return Err(ReceiptError::StoreCorrupt);
            };
            if task.profile_id != latest.profile_id || task.worker_tab_id != latest.tab_id {
                return Err(ReceiptError::StoreCorrupt);
            }
        }

        // 2. Validate tasks_by_tab uniqueness, non-empty lists, and reverse match with latest.
        let mut tab_task_sets: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
        for list in &self.tasks_by_tab {
            let key = (list.profile_id.as_str(), list.tab_id.as_str());
            if list.task_ids.is_empty() {
                return Err(ReceiptError::StoreCorrupt);
            }
            let mut seen = BTreeSet::new();
            for tid in &list.task_ids {
                if !seen.insert(tid.as_str()) {
                    return Err(ReceiptError::StoreCorrupt);
                }
                let Some(task) = self.get_task(&list.profile_id, tid) else {
                    return Err(ReceiptError::StoreCorrupt);
                };
                if task.profile_id != list.profile_id || task.worker_tab_id != list.tab_id {
                    return Err(ReceiptError::StoreCorrupt);
                }
            }
            let Some(latest_tid) = latest_keys.get(&key).copied() else {
                return Err(ReceiptError::StoreCorrupt);
            };
            if !seen.contains(latest_tid) {
                return Err(ReceiptError::StoreCorrupt);
            }
            if tab_task_sets.insert(key, seen).is_some() {
                return Err(ReceiptError::StoreCorrupt);
            }
        }
        for key in latest_keys.keys() {
            if !tab_task_sets.contains_key(key) {
                return Err(ReceiptError::StoreCorrupt);
            }
        }

        // 3. Forward check every task and its state/delivery/decision matrix.
        for (profile, map) in &self.tasks {
            for (tid, task) in map {
                if task.profile_id != *profile || task.task_id != *tid {
                    return Err(ReceiptError::StoreCorrupt);
                }
                if validate_id(&task.profile_id).is_err()
                    || validate_id(&task.workspace_key).is_err()
                    || validate_id(&task.task_id).is_err()
                    || validate_id(&task.assignment_id).is_err()
                    || validate_id(&task.worker_tab_id).is_err()
                    || validate_id(&task.intended_console_tab_id).is_err()
                    || task.version == 0
                    || task.server_work_root.as_os_str().is_empty()
                    || validate_binding(&task.binding).is_err()
                    || task.binding.tab_id != task.worker_tab_id
                {
                    return Err(ReceiptError::StoreCorrupt);
                }

                let Some(mapped_tid) = self
                    .assignments
                    .get(profile)
                    .and_then(|m| m.get(&task.assignment_id))
                else {
                    return Err(ReceiptError::StoreCorrupt);
                };
                if mapped_tid != tid {
                    return Err(ReceiptError::StoreCorrupt);
                }

                let tab_key = (profile.as_str(), task.worker_tab_id.as_str());
                if !tab_task_sets
                    .get(&tab_key)
                    .is_some_and(|set| set.contains(tid.as_str()))
                    || !latest_keys.contains_key(&tab_key)
                {
                    return Err(ReceiptError::StoreCorrupt);
                }

                let delivery = match task.latest_delivery_id.as_deref() {
                    Some(did) => {
                        let Some(d) = self.get_delivery(profile, did) else {
                            return Err(ReceiptError::StoreCorrupt);
                        };
                        if d.delivery_id != did
                            || d.task_id != task.task_id
                            || d.assignment_id != task.assignment_id
                            || d.worker_tab_id != task.worker_tab_id
                            || d.author_agent != d.binding.instance.agent_kind
                            || validate_binding(&d.binding).is_err()
                            || !bindings_match_lifecycle(&d.binding, &task.binding)
                            || !work_kind_matches_revision(task.work_kind, &d.checked_revision)
                        {
                            return Err(ReceiptError::StoreCorrupt);
                        }
                        Some(d)
                    }
                    None => None,
                };

                let decision = match task.latest_decision_id.as_deref() {
                    Some(dec_id) => {
                        let Some(dec) = self.get_decision(profile, dec_id) else {
                            return Err(ReceiptError::StoreCorrupt);
                        };
                        let Some(d) = delivery else {
                            return Err(ReceiptError::StoreCorrupt);
                        };
                        if dec.decision_id != dec_id
                            || dec.task_id != task.task_id
                            || dec.assignment_id != task.assignment_id
                            || dec.delivery_id != d.delivery_id
                            || dec.reviewed_revision_key != d.checked_revision.key()
                            || !strict_ids_equal(
                                Some(&dec.reviewer_tab_id),
                                Some(&task.intended_console_tab_id),
                            )
                        {
                            return Err(ReceiptError::StoreCorrupt);
                        }
                        Some(dec)
                    }
                    None => None,
                };

                match task.state {
                    TaskState::Assigned => {
                        if delivery.is_some() || decision.is_some() {
                            return Err(ReceiptError::StoreCorrupt);
                        }
                    }
                    TaskState::Blocked => {
                        if !matches!(
                            delivery,
                            Some(d) if d.report_kind == ReportKind::Blocked && !d.returned_terminal
                        ) || decision.is_some()
                        {
                            return Err(ReceiptError::StoreCorrupt);
                        }
                    }
                    TaskState::Submitted => {
                        if !matches!(
                            delivery,
                            Some(d) if d.report_kind == ReportKind::Delivery && !d.returned_terminal
                        ) || decision.is_some()
                        {
                            return Err(ReceiptError::StoreCorrupt);
                        }
                    }
                    TaskState::Accepted => {
                        if !matches!(
                            delivery,
                            Some(d) if d.report_kind == ReportKind::Delivery && !d.returned_terminal
                        ) || !matches!(decision, Some(dec) if dec.verdict == ReviewVerdict::Accept)
                        {
                            return Err(ReceiptError::StoreCorrupt);
                        }
                    }
                    TaskState::Returned => {
                        if !matches!(
                            delivery,
                            Some(d) if d.report_kind == ReportKind::Delivery && d.returned_terminal
                        ) || !matches!(decision, Some(dec) if dec.verdict == ReviewVerdict::Return)
                        {
                            return Err(ReceiptError::StoreCorrupt);
                        }
                    }
                    TaskState::Invalidated => {}
                }
            }
        }

        // 4. Reverse check every assignment, delivery, and decision has valid targets.
        for (profile, map) in &self.assignments {
            for (asgn_id, tid) in map {
                let Some(task) = self.get_task(profile, tid) else {
                    return Err(ReceiptError::StoreCorrupt);
                };
                if task.assignment_id != *asgn_id {
                    return Err(ReceiptError::StoreCorrupt);
                }
            }
        }
        for (profile, map) in &self.deliveries {
            for (did, d) in map {
                if d.delivery_id != *did {
                    return Err(ReceiptError::StoreCorrupt);
                }
                let Some(task) = self.get_task(profile, &d.task_id) else {
                    return Err(ReceiptError::StoreCorrupt);
                };
                if d.assignment_id != task.assignment_id
                    || d.worker_tab_id != task.worker_tab_id
                    || d.author_agent != d.binding.instance.agent_kind
                    || validate_binding(&d.binding).is_err()
                    || !bindings_match_lifecycle(&d.binding, &task.binding)
                    || !work_kind_matches_revision(task.work_kind, &d.checked_revision)
                {
                    return Err(ReceiptError::StoreCorrupt);
                }
            }
        }
        for (profile, map) in &self.decisions {
            for (dec_id, dec) in map {
                if dec.decision_id != *dec_id {
                    return Err(ReceiptError::StoreCorrupt);
                }
                let Some(task) = self.get_task(profile, &dec.task_id) else {
                    return Err(ReceiptError::StoreCorrupt);
                };
                let Some(d) = self.get_delivery(profile, &dec.delivery_id) else {
                    return Err(ReceiptError::StoreCorrupt);
                };
                if d.report_kind != ReportKind::Delivery
                    || d.task_id != task.task_id
                    || dec.assignment_id != task.assignment_id
                    || dec.reviewed_revision_key != d.checked_revision.key()
                    || !strict_ids_equal(
                        Some(&dec.reviewer_tab_id),
                        Some(&task.intended_console_tab_id),
                    )
                {
                    return Err(ReceiptError::StoreCorrupt);
                }
                match dec.verdict {
                    ReviewVerdict::Accept if d.returned_terminal => {
                        return Err(ReceiptError::StoreCorrupt);
                    }
                    ReviewVerdict::Return if !d.returned_terminal => {
                        return Err(ReceiptError::StoreCorrupt);
                    }
                    _ => {}
                }
            }
        }

        // 5. Validate every idempotency record: uniqueness, scope, op_kind, immutable
        //    entity bindings, and exact canonical request fingerprint match.
        let mut seen_idem: BTreeSet<(&str, &str, &str, &str, &str)> = BTreeSet::new();
        for rec in &self.idempotency {
            if validate_id(&rec.profile_id).is_err()
                || validate_id(&rec.workspace_key).is_err()
                || validate_id(&rec.caller_tab_id).is_err()
                || validate_id(&rec.key).is_err()
                || validate_hex_digest(&rec.entry.fingerprint, Some(64)).is_err()
            {
                return Err(ReceiptError::StoreCorrupt);
            }
            let scope_key = (
                rec.profile_id.as_str(),
                rec.workspace_key.as_str(),
                rec.caller_tab_id.as_str(),
                rec.op_kind.as_str(),
                rec.key.as_str(),
            );
            if !seen_idem.insert(scope_key) {
                return Err(ReceiptError::StoreCorrupt);
            }

            match rec.op_kind.as_str() {
                "assign" => {
                    let resp: TaskRecord = serde_json::from_str(&rec.entry.response_json)
                        .map_err(|_| ReceiptError::StoreCorrupt)?;
                    if resp.profile_id != rec.profile_id
                        || resp.workspace_key != rec.workspace_key
                        || resp.intended_console_tab_id != rec.caller_tab_id
                        || resp.state != TaskState::Assigned
                        || resp.version != 1
                        || resp.latest_delivery_id.is_some()
                        || resp.latest_decision_id.is_some()
                    {
                        return Err(ReceiptError::StoreCorrupt);
                    }
                    let Some(task) = self.get_task(&rec.profile_id, &resp.task_id) else {
                        return Err(ReceiptError::StoreCorrupt);
                    };
                    if task.assignment_id != resp.assignment_id
                        || task.profile_id != resp.profile_id
                        || task.workspace_key != resp.workspace_key
                        || task.worker_tab_id != resp.worker_tab_id
                        || task.intended_console_tab_id != resp.intended_console_tab_id
                        || task.server_work_root != resp.server_work_root
                        || task.work_kind != resp.work_kind
                        || task.binding != resp.binding
                        || task.summary != resp.summary
                        || task.created_at_ms != resp.created_at_ms
                    {
                        return Err(ReceiptError::StoreCorrupt);
                    }
                    let fp_ok =
                        [None, Some(rec.caller_tab_id.clone())]
                            .into_iter()
                            .any(|claimed| {
                                let req = AssignRequest {
                                    idempotency_key: rec.key.clone(),
                                    task_id: resp.task_id.clone(),
                                    assignment_id: resp.assignment_id.clone(),
                                    worker_tab_id: resp.worker_tab_id.clone(),
                                    work_kind: resp.work_kind,
                                    summary: resp.summary.clone(),
                                    claimed_caller_tab_id: claimed,
                                    now_ms: resp.created_at_ms,
                                };
                                canonical_fingerprint_hex(&(
                                    &req,
                                    &resp.server_work_root,
                                    &resp.binding,
                                ))
                                .is_ok_and(|fp| fp.eq_ignore_ascii_case(&rec.entry.fingerprint))
                            });
                    if !fp_ok {
                        return Err(ReceiptError::StoreCorrupt);
                    }
                }
                "submit" => {
                    let resp: DeliveryRecord = serde_json::from_str(&rec.entry.response_json)
                        .map_err(|_| ReceiptError::StoreCorrupt)?;
                    if resp.returned_terminal || resp.worker_tab_id != rec.caller_tab_id {
                        return Err(ReceiptError::StoreCorrupt);
                    }
                    let Some(task) = self.get_task(&rec.profile_id, &resp.task_id) else {
                        return Err(ReceiptError::StoreCorrupt);
                    };
                    let Some(stored_d) = self.get_delivery(&rec.profile_id, &resp.delivery_id)
                    else {
                        return Err(ReceiptError::StoreCorrupt);
                    };
                    if task.workspace_key != rec.workspace_key
                        || stored_d.task_id != resp.task_id
                        || stored_d.assignment_id != resp.assignment_id
                        || stored_d.report_kind != resp.report_kind
                        || stored_d.author_agent != resp.author_agent
                        || stored_d.worker_tab_id != resp.worker_tab_id
                        || stored_d.binding != resp.binding
                        || stored_d.checked_revision != resp.checked_revision
                        || stored_d.pr_hint != resp.pr_hint
                        || stored_d.checks != resp.checks
                        || stored_d.evidence_refs != resp.evidence_refs
                        || stored_d.unverified_parts != resp.unverified_parts
                        || stored_d.summary != resp.summary
                        || stored_d.reported_at_ms != resp.reported_at_ms
                    {
                        return Err(ReceiptError::StoreCorrupt);
                    }
                    let fp_ok =
                        [None, Some(rec.caller_tab_id.clone())]
                            .into_iter()
                            .any(|claimed| {
                                let req = SubmitReportRequest {
                                    idempotency_key: rec.key.clone(),
                                    task_id: resp.task_id.clone(),
                                    assignment_id: resp.assignment_id.clone(),
                                    delivery_id: resp.delivery_id.clone(),
                                    report_kind: resp.report_kind,
                                    checked_revision: resp.checked_revision.clone(),
                                    pr_hint: resp.pr_hint.clone(),
                                    checks: resp.checks.clone(),
                                    evidence_refs: resp.evidence_refs.clone(),
                                    unverified_parts: resp.unverified_parts.clone(),
                                    summary: resp.summary.clone(),
                                    claimed_caller_tab_id: claimed,
                                    now_ms: resp.reported_at_ms,
                                };
                                canonical_fingerprint_hex(&req)
                                    .is_ok_and(|fp| fp.eq_ignore_ascii_case(&rec.entry.fingerprint))
                            });
                    if !fp_ok {
                        return Err(ReceiptError::StoreCorrupt);
                    }
                }
                "review" => {
                    let resp: DecisionRecord = serde_json::from_str(&rec.entry.response_json)
                        .map_err(|_| ReceiptError::StoreCorrupt)?;
                    if resp.reviewer_tab_id != rec.caller_tab_id {
                        return Err(ReceiptError::StoreCorrupt);
                    }
                    let Some(task) = self.get_task(&rec.profile_id, &resp.task_id) else {
                        return Err(ReceiptError::StoreCorrupt);
                    };
                    let Some(stored_dec) = self.get_decision(&rec.profile_id, &resp.decision_id)
                    else {
                        return Err(ReceiptError::StoreCorrupt);
                    };
                    if task.workspace_key != rec.workspace_key || stored_dec != &resp {
                        return Err(ReceiptError::StoreCorrupt);
                    }
                    let fp_ok =
                        [None, Some(rec.caller_tab_id.clone())]
                            .into_iter()
                            .any(|claimed| {
                                let req = ReviewRequest {
                                    idempotency_key: rec.key.clone(),
                                    decision_id: resp.decision_id.clone(),
                                    task_id: resp.task_id.clone(),
                                    assignment_id: resp.assignment_id.clone(),
                                    delivery_id: resp.delivery_id.clone(),
                                    reviewed_revision_key: resp.reviewed_revision_key.clone(),
                                    verdict: resp.verdict,
                                    reason_code: resp.reason_code.clone(),
                                    note: resp.note.clone(),
                                    current_workspace_console_tab_id: Some(
                                        resp.reviewer_tab_id.clone(),
                                    ),
                                    claimed_caller_tab_id: claimed,
                                    now_ms: resp.decided_at_ms,
                                };
                                canonical_fingerprint_hex(&req)
                                    .is_ok_and(|fp| fp.eq_ignore_ascii_case(&rec.entry.fingerprint))
                            });
                    if !fp_ok {
                        return Err(ReceiptError::StoreCorrupt);
                    }
                }
                _ => return Err(ReceiptError::StoreCorrupt),
            }
        }
        Ok(())
    }
}

fn canonical_fingerprint_hex<T: Serialize>(value: &T) -> Result<String, ReceiptError> {
    let bytes = serde_json::to_vec(value).map_err(|_| ReceiptError::StoreCorrupt)?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    Ok(out)
}

/// Backend-agnostic transactional persistence contract for task receipts.
pub trait ReceiptStore {
    fn health_check(&self) -> Result<(), ReceiptError>;
    fn validate_consistency(&self) -> Result<(), ReceiptError>;
    fn read_consistent_snapshot(&self) -> Result<StoreSnapshot, ReceiptError>;

    /// Runs `f` against a validated snapshot while holding the same serialization lock
    /// as all store writes so verification-to-action cannot race with concurrent mutations.
    fn with_serialized_read<T, F>(&self, f: F) -> Result<T, ReceiptError>
    where
        F: FnOnce(&StoreSnapshot) -> Result<T, ReceiptError>;

    /// Executes reads, checks, idempotency, and writes inside ONE atomic transaction.
    /// Returning `Err` rolls back any staged mutations.
    fn with_write_tx<T, F>(&self, f: F) -> Result<T, ReceiptError>
    where
        F: FnOnce(&mut StoreSnapshot) -> Result<T, ReceiptError>;

    /// Executes staging and pre-commit owner locking/rechecking inside `with_write_tx`,
    /// holding the returned owner guard `G` strictly until after `with_write_tx` returns
    /// (covering commit and rollback). `stage` runs at most once; `T` need not be `Clone`.
    fn with_write_tx_checked<T, E, G, S, R>(&self, stage: S, recheck: R) -> Result<T, ReceiptError>
    where
        S: FnOnce(&mut StoreSnapshot) -> Result<(T, E), ReceiptError>,
        R: FnOnce(E) -> Result<G, ReceiptError>,
    {
        let mut lease: Option<G> = None;
        let result = self.with_write_tx(|snap| {
            let (value, evidence) = stage(snap)?;
            lease = Some(recheck(evidence)?);
            Ok(value)
        });
        drop(lease);
        result
    }

    fn get_task(&self, profile_id: &str, task_id: &str)
        -> Result<Option<TaskRecord>, ReceiptError>;
    fn get_delivery(
        &self,
        profile_id: &str,
        delivery_id: &str,
    ) -> Result<Option<DeliveryRecord>, ReceiptError>;
    fn get_decision(
        &self,
        profile_id: &str,
        decision_id: &str,
    ) -> Result<Option<DecisionRecord>, ReceiptError>;

    fn latest_task_for_tab(
        &self,
        profile_id: &str,
        tab_id: &str,
    ) -> Result<Option<TaskRecord>, ReceiptError>;

    fn tasks_for_tab(
        &self,
        profile_id: &str,
        tab_id: &str,
    ) -> Result<Vec<TaskRecord>, ReceiptError>;

    fn list_tasks_for_workspace(
        &self,
        profile_id: &str,
        workspace_key: &str,
    ) -> Result<Vec<TaskRecord>, ReceiptError>;
}

/// Thread-safe in-memory store with atomic tx rollback, restart snapshots, and fault injection.
pub struct MemoryStore {
    inner: Mutex<StoreSnapshot>,
    unavailable: AtomicBool,
    corrupt: AtomicBool,
}

impl Default for MemoryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(StoreSnapshot {
                schema_version: 1,
                ..StoreSnapshot::default()
            }),
            unavailable: AtomicBool::new(false),
            corrupt: AtomicBool::new(false),
        }
    }

    pub fn set_unavailable(&self, unavailable: bool) {
        self.unavailable.store(unavailable, Ordering::SeqCst);
    }

    pub fn set_corrupt(&self, corrupt: bool) {
        self.corrupt.store(corrupt, Ordering::SeqCst);
    }

    fn healthy_guard(&self) -> Result<MutexGuard<'_, StoreSnapshot>, ReceiptError> {
        if self.corrupt.load(Ordering::SeqCst) {
            return Err(ReceiptError::StoreCorrupt);
        }
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(ReceiptError::StoreUnavailable);
        }
        let guard = self
            .inner
            .lock()
            .map_err(|_| ReceiptError::StoreUnavailable)?;
        if self.corrupt.load(Ordering::SeqCst) {
            return Err(ReceiptError::StoreCorrupt);
        }
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(ReceiptError::StoreUnavailable);
        }
        Ok(guard)
    }

    pub fn snapshot_json(&self) -> Result<String, ReceiptError> {
        let guard = self.healthy_guard()?;
        serde_json::to_string(&*guard).map_err(|_| ReceiptError::StoreCorrupt)
    }

    pub fn mutate_snapshot_for_test(&self, f: impl FnOnce(&mut StoreSnapshot)) {
        let mut guard = self.inner.lock().expect("memory store lock");
        f(&mut guard);
    }

    pub fn restore_from_json(raw: &str) -> Result<Self, ReceiptError> {
        let snapshot: StoreSnapshot =
            serde_json::from_str(raw).map_err(|_| ReceiptError::StoreCorrupt)?;
        snapshot.validate_consistency()?;
        Ok(Self {
            inner: Mutex::new(snapshot),
            unavailable: AtomicBool::new(false),
            corrupt: AtomicBool::new(false),
        })
    }
}

impl ReceiptStore for MemoryStore {
    fn health_check(&self) -> Result<(), ReceiptError> {
        let guard = self.healthy_guard()?;
        guard.validate_consistency()
    }

    fn validate_consistency(&self) -> Result<(), ReceiptError> {
        let guard = self.healthy_guard()?;
        guard.validate_consistency()
    }

    fn read_consistent_snapshot(&self) -> Result<StoreSnapshot, ReceiptError> {
        let guard = self.healthy_guard()?;
        guard.validate_consistency()?;
        Ok(guard.clone())
    }

    fn with_serialized_read<T, F>(&self, f: F) -> Result<T, ReceiptError>
    where
        F: FnOnce(&StoreSnapshot) -> Result<T, ReceiptError>,
    {
        // Hold the exact same Mutex used by `with_write_tx` across check AND caller action.
        let guard = self.healthy_guard()?;
        guard.validate_consistency()?;
        f(&guard)
    }

    fn with_write_tx<T, F>(&self, f: F) -> Result<T, ReceiptError>
    where
        F: FnOnce(&mut StoreSnapshot) -> Result<T, ReceiptError>,
    {
        let mut guard = self.healthy_guard()?;
        guard.validate_consistency()?;
        let mut staged = guard.clone();
        let value = f(&mut staged)?;
        staged.validate_consistency()?;
        *guard = staged;
        Ok(value)
    }

    fn get_task(
        &self,
        profile_id: &str,
        task_id: &str,
    ) -> Result<Option<TaskRecord>, ReceiptError> {
        let guard = self.healthy_guard()?;
        Ok(guard.get_task(profile_id, task_id).cloned())
    }

    fn get_delivery(
        &self,
        profile_id: &str,
        delivery_id: &str,
    ) -> Result<Option<DeliveryRecord>, ReceiptError> {
        let guard = self.healthy_guard()?;
        Ok(guard.get_delivery(profile_id, delivery_id).cloned())
    }

    fn get_decision(
        &self,
        profile_id: &str,
        decision_id: &str,
    ) -> Result<Option<DecisionRecord>, ReceiptError> {
        let guard = self.healthy_guard()?;
        Ok(guard.get_decision(profile_id, decision_id).cloned())
    }

    fn latest_task_for_tab(
        &self,
        profile_id: &str,
        tab_id: &str,
    ) -> Result<Option<TaskRecord>, ReceiptError> {
        let guard = self.healthy_guard()?;
        Ok(guard
            .latest_task_by_tab
            .iter()
            .find(|e| e.profile_id == profile_id && e.tab_id == tab_id)
            .and_then(|e| guard.get_task(profile_id, &e.task_id))
            .cloned())
    }

    fn tasks_for_tab(
        &self,
        profile_id: &str,
        tab_id: &str,
    ) -> Result<Vec<TaskRecord>, ReceiptError> {
        let guard = self.healthy_guard()?;
        let ids = guard
            .tasks_by_tab
            .iter()
            .find(|e| e.profile_id == profile_id && e.tab_id == tab_id)
            .map(|e| e.task_ids.clone())
            .unwrap_or_default();
        Ok(ids
            .into_iter()
            .filter_map(|id| guard.get_task(profile_id, &id).cloned())
            .collect())
    }

    fn list_tasks_for_workspace(
        &self,
        profile_id: &str,
        workspace_key: &str,
    ) -> Result<Vec<TaskRecord>, ReceiptError> {
        let guard = self.healthy_guard()?;
        Ok(guard
            .tasks
            .get(profile_id)
            .map(|m| {
                m.values()
                    .filter(|t| t.workspace_key == workspace_key)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }
}
