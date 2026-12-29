//! Storage abstraction and restart-capable in-memory test store (#503).
//!
//! Production persistence will share the RSQLite layer finalized in #502 while
//! keeping separate tables and lifecycle from the mailbox.

use super::model::{
    strict_ids_equal, DecisionRecord, DeliveryRecord, ReceiptError, ReviewVerdict, TaskRecord,
    TaskState,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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
        Ok(())
    }

    /// Verifies relational integrity across tasks, assignments, deliveries, and decisions.
    pub fn validate_consistency(&self) -> Result<(), ReceiptError> {
        if self.schema_version != 1 {
            return Err(ReceiptError::StoreCorrupt);
        }
        for (profile, map) in &self.tasks {
            for (tid, task) in map {
                if task.profile_id != *profile || task.task_id != *tid {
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
                if let Some(did) = task.latest_delivery_id.as_deref() {
                    let Some(delivery) = self.get_delivery(profile, did) else {
                        return Err(ReceiptError::StoreCorrupt);
                    };
                    if delivery.task_id != task.task_id
                        || delivery.assignment_id != task.assignment_id
                        || delivery.worker_tab_id != task.worker_tab_id
                    {
                        return Err(ReceiptError::StoreCorrupt);
                    }
                }
                if let Some(dec_id) = task.latest_decision_id.as_deref() {
                    let Some(dec) = self.get_decision(profile, dec_id) else {
                        return Err(ReceiptError::StoreCorrupt);
                    };
                    let Some(did) = task.latest_delivery_id.as_deref() else {
                        return Err(ReceiptError::StoreCorrupt);
                    };
                    let Some(delivery) = self.get_delivery(profile, did) else {
                        return Err(ReceiptError::StoreCorrupt);
                    };
                    if dec.task_id != task.task_id
                        || dec.assignment_id != task.assignment_id
                        || dec.delivery_id != delivery.delivery_id
                        || dec.reviewed_revision_key != delivery.checked_revision.key()
                        || !strict_ids_equal(
                            Some(&dec.reviewer_tab_id),
                            Some(&task.intended_console_tab_id),
                        )
                    {
                        return Err(ReceiptError::StoreCorrupt);
                    }
                    match task.state {
                        TaskState::Accepted if dec.verdict != ReviewVerdict::Accept => {
                            return Err(ReceiptError::StoreCorrupt);
                        }
                        TaskState::Returned
                            if dec.verdict != ReviewVerdict::Return
                                || !delivery.returned_terminal =>
                        {
                            return Err(ReceiptError::StoreCorrupt);
                        }
                        _ => {}
                    }
                } else if matches!(task.state, TaskState::Accepted | TaskState::Returned) {
                    return Err(ReceiptError::StoreCorrupt);
                }
            }
        }
        for latest in &self.latest_task_by_tab {
            let Some(task) = self.get_task(&latest.profile_id, &latest.task_id) else {
                return Err(ReceiptError::StoreCorrupt);
            };
            if task.worker_tab_id != latest.tab_id {
                return Err(ReceiptError::StoreCorrupt);
            }
        }
        for list in &self.tasks_by_tab {
            for tid in &list.task_ids {
                let Some(task) = self.get_task(&list.profile_id, tid) else {
                    return Err(ReceiptError::StoreCorrupt);
                };
                if task.worker_tab_id != list.tab_id {
                    return Err(ReceiptError::StoreCorrupt);
                }
            }
        }
        Ok(())
    }
}

/// Backend-agnostic transactional persistence contract for task receipts.
pub trait ReceiptStore {
    fn health_check(&self) -> Result<(), ReceiptError>;
    fn validate_consistency(&self) -> Result<(), ReceiptError>;
    fn read_consistent_snapshot(&self) -> Result<StoreSnapshot, ReceiptError>;

    /// Executes reads, checks, idempotency, and writes inside ONE atomic transaction.
    /// Returning `Err` rolls back any staged mutations.
    fn with_write_tx<T, F>(&self, f: F) -> Result<T, ReceiptError>
    where
        F: FnOnce(&mut StoreSnapshot) -> Result<T, ReceiptError>;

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
    inner: Mutex<MemoryInner>,
}

struct MemoryInner {
    snapshot: StoreSnapshot,
    unavailable: bool,
    corrupt: bool,
}

impl Default for MemoryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(MemoryInner {
                snapshot: StoreSnapshot {
                    schema_version: 1,
                    ..StoreSnapshot::default()
                },
                unavailable: false,
                corrupt: false,
            }),
        }
    }

    pub fn set_unavailable(&self, unavailable: bool) {
        let mut guard = self.inner.lock().expect("memory store lock");
        guard.unavailable = unavailable;
    }

    pub fn set_corrupt(&self, corrupt: bool) {
        let mut guard = self.inner.lock().expect("memory store lock");
        guard.corrupt = corrupt;
    }

    fn healthy_guard(&self) -> Result<MutexGuard<'_, MemoryInner>, ReceiptError> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| ReceiptError::StoreUnavailable)?;
        if guard.corrupt {
            return Err(ReceiptError::StoreCorrupt);
        }
        if guard.unavailable {
            return Err(ReceiptError::StoreUnavailable);
        }
        Ok(guard)
    }

    pub fn snapshot_json(&self) -> Result<String, ReceiptError> {
        let guard = self.healthy_guard()?;
        serde_json::to_string(&guard.snapshot).map_err(|_| ReceiptError::StoreCorrupt)
    }

    pub fn mutate_snapshot_for_test(&self, f: impl FnOnce(&mut StoreSnapshot)) {
        let mut guard = self.inner.lock().expect("memory store lock");
        f(&mut guard.snapshot);
    }

    pub fn restore_from_json(raw: &str) -> Result<Self, ReceiptError> {
        let snapshot: StoreSnapshot =
            serde_json::from_str(raw).map_err(|_| ReceiptError::StoreCorrupt)?;
        snapshot.validate_consistency()?;
        Ok(Self {
            inner: Mutex::new(MemoryInner {
                snapshot,
                unavailable: false,
                corrupt: false,
            }),
        })
    }
}

impl ReceiptStore for MemoryStore {
    fn health_check(&self) -> Result<(), ReceiptError> {
        let guard = self.healthy_guard()?;
        guard.snapshot.validate_consistency()
    }

    fn validate_consistency(&self) -> Result<(), ReceiptError> {
        let guard = self.healthy_guard()?;
        guard.snapshot.validate_consistency()
    }

    fn read_consistent_snapshot(&self) -> Result<StoreSnapshot, ReceiptError> {
        let guard = self.healthy_guard()?;
        guard.snapshot.validate_consistency()?;
        Ok(guard.snapshot.clone())
    }

    fn with_write_tx<T, F>(&self, f: F) -> Result<T, ReceiptError>
    where
        F: FnOnce(&mut StoreSnapshot) -> Result<T, ReceiptError>,
    {
        let mut guard = self.healthy_guard()?;
        let mut staged = guard.snapshot.clone();
        let value = f(&mut staged)?;
        staged.validate_consistency()?;
        guard.snapshot = staged;
        Ok(value)
    }

    fn get_task(
        &self,
        profile_id: &str,
        task_id: &str,
    ) -> Result<Option<TaskRecord>, ReceiptError> {
        let guard = self.healthy_guard()?;
        Ok(guard.snapshot.get_task(profile_id, task_id).cloned())
    }

    fn get_delivery(
        &self,
        profile_id: &str,
        delivery_id: &str,
    ) -> Result<Option<DeliveryRecord>, ReceiptError> {
        let guard = self.healthy_guard()?;
        Ok(guard
            .snapshot
            .get_delivery(profile_id, delivery_id)
            .cloned())
    }

    fn get_decision(
        &self,
        profile_id: &str,
        decision_id: &str,
    ) -> Result<Option<DecisionRecord>, ReceiptError> {
        let guard = self.healthy_guard()?;
        Ok(guard
            .snapshot
            .get_decision(profile_id, decision_id)
            .cloned())
    }

    fn latest_task_for_tab(
        &self,
        profile_id: &str,
        tab_id: &str,
    ) -> Result<Option<TaskRecord>, ReceiptError> {
        let guard = self.healthy_guard()?;
        Ok(guard
            .snapshot
            .latest_task_by_tab
            .iter()
            .find(|e| e.profile_id == profile_id && e.tab_id == tab_id)
            .and_then(|e| guard.snapshot.get_task(profile_id, &e.task_id))
            .cloned())
    }

    fn tasks_for_tab(
        &self,
        profile_id: &str,
        tab_id: &str,
    ) -> Result<Vec<TaskRecord>, ReceiptError> {
        let guard = self.healthy_guard()?;
        let ids = guard
            .snapshot
            .tasks_by_tab
            .iter()
            .find(|e| e.profile_id == profile_id && e.tab_id == tab_id)
            .map(|e| e.task_ids.clone())
            .unwrap_or_default();
        Ok(ids
            .into_iter()
            .filter_map(|id| guard.snapshot.get_task(profile_id, &id).cloned())
            .collect())
    }

    fn list_tasks_for_workspace(
        &self,
        profile_id: &str,
        workspace_key: &str,
    ) -> Result<Vec<TaskRecord>, ReceiptError> {
        let guard = self.healthy_guard()?;
        Ok(guard
            .snapshot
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
