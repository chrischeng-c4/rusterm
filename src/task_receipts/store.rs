//! Storage abstraction and restart-capable in-memory test store (#503).
//!
//! Production persistence will share the RSQLite layer finalized in #502 while
//! keeping separate tables and lifecycle from the mailbox.

use super::model::{DecisionRecord, DeliveryRecord, ReceiptError, TaskRecord};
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
    pub op_kind: String,
    pub key: String,
    pub entry: IdempotencyEntry,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StoreSnapshot {
    pub schema_version: u32,
    pub tasks: BTreeMap<String, TaskRecord>,
    pub deliveries: BTreeMap<String, DeliveryRecord>,
    pub decisions: BTreeMap<String, DecisionRecord>,
    pub latest_task_by_tab: Vec<TabLatestEntry>,
    pub tasks_by_tab: Vec<TabTasksEntry>,
    pub idempotency: Vec<IdempotencyRecord>,
}

/// Backend-agnostic persistence contract for task receipts.
pub trait ReceiptStore {
    fn health_check(&self) -> Result<(), ReceiptError>;

    fn check_idempotency(
        &self,
        profile_id: &str,
        op_kind: &str,
        key: &str,
        fingerprint: &str,
    ) -> Result<Option<String>, ReceiptError>;

    fn record_idempotency(
        &self,
        profile_id: &str,
        op_kind: &str,
        key: &str,
        fingerprint: &str,
        response_json: &str,
    ) -> Result<(), ReceiptError>;

    fn save_assignment(&self, task: TaskRecord) -> Result<(), ReceiptError>;
    fn save_delivery(
        &self,
        delivery: DeliveryRecord,
        updated_task: TaskRecord,
    ) -> Result<(), ReceiptError>;
    fn save_decision(
        &self,
        decision: DecisionRecord,
        updated_delivery: Option<DeliveryRecord>,
        updated_task: TaskRecord,
    ) -> Result<(), ReceiptError>;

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

/// Thread-safe in-memory store with restart snapshot and fault-injection support.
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
        if snapshot.schema_version != 1 {
            return Err(ReceiptError::StoreCorrupt);
        }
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
        drop(self.healthy_guard()?);
        Ok(())
    }

    fn check_idempotency(
        &self,
        profile_id: &str,
        op_kind: &str,
        key: &str,
        fingerprint: &str,
    ) -> Result<Option<String>, ReceiptError> {
        let guard = self.healthy_guard()?;
        match guard
            .snapshot
            .idempotency
            .iter()
            .find(|r| r.profile_id == profile_id && r.op_kind == op_kind && r.key == key)
        {
            Some(rec) if rec.entry.fingerprint == fingerprint => {
                Ok(Some(rec.entry.response_json.clone()))
            }
            Some(_) => Err(ReceiptError::IdempotencyConflict),
            None => Ok(None),
        }
    }

    fn record_idempotency(
        &self,
        profile_id: &str,
        op_kind: &str,
        key: &str,
        fingerprint: &str,
        response_json: &str,
    ) -> Result<(), ReceiptError> {
        let mut guard = self.healthy_guard()?;
        if let Some(existing) = guard
            .snapshot
            .idempotency
            .iter()
            .find(|r| r.profile_id == profile_id && r.op_kind == op_kind && r.key == key)
        {
            if existing.entry.fingerprint != fingerprint {
                return Err(ReceiptError::IdempotencyConflict);
            }
            return Ok(());
        }
        guard.snapshot.idempotency.push(IdempotencyRecord {
            profile_id: profile_id.to_owned(),
            op_kind: op_kind.to_owned(),
            key: key.to_owned(),
            entry: IdempotencyEntry {
                fingerprint: fingerprint.to_owned(),
                response_json: response_json.to_owned(),
            },
        });
        Ok(())
    }

    fn save_assignment(&self, task: TaskRecord) -> Result<(), ReceiptError> {
        let mut guard = self.healthy_guard()?;
        let profile_id = task.profile_id.clone();
        let tab_id = task.worker_tab_id.clone();
        let task_id = task.task_id.clone();
        guard.snapshot.tasks.insert(task_id.clone(), task);
        if let Some(latest) = guard
            .snapshot
            .latest_task_by_tab
            .iter_mut()
            .find(|e| e.profile_id == profile_id && e.tab_id == tab_id)
        {
            latest.task_id = task_id.clone();
        } else {
            guard.snapshot.latest_task_by_tab.push(TabLatestEntry {
                profile_id: profile_id.clone(),
                tab_id: tab_id.clone(),
                task_id: task_id.clone(),
            });
        }
        if let Some(list) = guard
            .snapshot
            .tasks_by_tab
            .iter_mut()
            .find(|e| e.profile_id == profile_id && e.tab_id == tab_id)
        {
            if !list.task_ids.contains(&task_id) {
                list.task_ids.push(task_id);
            }
        } else {
            guard.snapshot.tasks_by_tab.push(TabTasksEntry {
                profile_id,
                tab_id,
                task_ids: vec![task_id],
            });
        }
        Ok(())
    }

    fn save_delivery(
        &self,
        delivery: DeliveryRecord,
        updated_task: TaskRecord,
    ) -> Result<(), ReceiptError> {
        let mut guard = self.healthy_guard()?;
        guard
            .snapshot
            .deliveries
            .insert(delivery.delivery_id.clone(), delivery);
        guard
            .snapshot
            .tasks
            .insert(updated_task.task_id.clone(), updated_task);
        Ok(())
    }

    fn save_decision(
        &self,
        decision: DecisionRecord,
        updated_delivery: Option<DeliveryRecord>,
        updated_task: TaskRecord,
    ) -> Result<(), ReceiptError> {
        let mut guard = self.healthy_guard()?;
        guard
            .snapshot
            .decisions
            .insert(decision.decision_id.clone(), decision);
        if let Some(delivery) = updated_delivery {
            guard
                .snapshot
                .deliveries
                .insert(delivery.delivery_id.clone(), delivery);
        }
        guard
            .snapshot
            .tasks
            .insert(updated_task.task_id.clone(), updated_task);
        Ok(())
    }

    fn get_task(
        &self,
        profile_id: &str,
        task_id: &str,
    ) -> Result<Option<TaskRecord>, ReceiptError> {
        let guard = self.healthy_guard()?;
        Ok(guard
            .snapshot
            .tasks
            .get(task_id)
            .filter(|t| t.profile_id == profile_id)
            .cloned())
    }

    fn get_delivery(
        &self,
        profile_id: &str,
        delivery_id: &str,
    ) -> Result<Option<DeliveryRecord>, ReceiptError> {
        let guard = self.healthy_guard()?;
        let Some(delivery) = guard.snapshot.deliveries.get(delivery_id) else {
            return Ok(None);
        };
        let allowed = guard
            .snapshot
            .tasks
            .get(&delivery.task_id)
            .is_some_and(|t| t.profile_id == profile_id);
        Ok(allowed.then(|| delivery.clone()))
    }

    fn get_decision(
        &self,
        profile_id: &str,
        decision_id: &str,
    ) -> Result<Option<DecisionRecord>, ReceiptError> {
        let guard = self.healthy_guard()?;
        let Some(decision) = guard.snapshot.decisions.get(decision_id) else {
            return Ok(None);
        };
        let allowed = guard
            .snapshot
            .tasks
            .get(&decision.task_id)
            .is_some_and(|t| t.profile_id == profile_id);
        Ok(allowed.then(|| decision.clone()))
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
            .and_then(|e| guard.snapshot.tasks.get(&e.task_id))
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
            .filter_map(|id| guard.snapshot.tasks.get(&id).cloned())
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
            .values()
            .filter(|t| t.profile_id == profile_id && t.workspace_key == workspace_key)
            .cloned()
            .collect())
    }
}
