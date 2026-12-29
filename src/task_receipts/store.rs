//! Storage abstraction and restart-capable in-memory test store (#503).
//!
//! Production persistence will share the RSQLite layer finalized in #502 while
//! keeping separate tables and lifecycle from the mailbox.

use super::model::{
    DecisionRecord, DeliveryRecord, ReceiptError, TaskRecord,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdempotencyEntry {
    pub fingerprint: String,
    pub response_json: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StoreSnapshot {
    pub schema_version: u32,
    pub tasks: BTreeMap<String, TaskRecord>,
    pub deliveries: BTreeMap<String, DeliveryRecord>,
    pub decisions: BTreeMap<String, DecisionRecord>,
    pub latest_task_by_tab: BTreeMap<(String, String), String>,
    pub tasks_by_tab: BTreeMap<(String, String), Vec<String>>,
    pub idempotency: BTreeMap<(String, String, String), IdempotencyEntry>,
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

    fn get_task(&self, profile_id: &str, task_id: &str) -> Result<Option<TaskRecord>, ReceiptError>;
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

    pub fn snapshot_json(&self) -> Result<String, ReceiptError> {
        unimplemented!("batch 1 TDD stub: MemoryStore::snapshot_json")
    }

    pub fn restore_from_json(raw: &str) -> Result<Self, ReceiptError> {
        let _ = raw;
        unimplemented!("batch 1 TDD stub: MemoryStore::restore_from_json")
    }
}

impl ReceiptStore for MemoryStore {
    fn health_check(&self) -> Result<(), ReceiptError> {
        unimplemented!("batch 1 TDD stub: MemoryStore::health_check")
    }

    fn check_idempotency(
        &self,
        _profile_id: &str,
        _op_kind: &str,
        _key: &str,
        _fingerprint: &str,
    ) -> Result<Option<String>, ReceiptError> {
        unimplemented!("batch 1 TDD stub: MemoryStore::check_idempotency")
    }

    fn record_idempotency(
        &self,
        _profile_id: &str,
        _op_kind: &str,
        _key: &str,
        _fingerprint: &str,
        _response_json: &str,
    ) -> Result<(), ReceiptError> {
        unimplemented!("batch 1 TDD stub: MemoryStore::record_idempotency")
    }

    fn save_assignment(&self, _task: TaskRecord) -> Result<(), ReceiptError> {
        unimplemented!("batch 1 TDD stub: MemoryStore::save_assignment")
    }

    fn save_delivery(
        &self,
        _delivery: DeliveryRecord,
        _updated_task: TaskRecord,
    ) -> Result<(), ReceiptError> {
        unimplemented!("batch 1 TDD stub: MemoryStore::save_delivery")
    }

    fn save_decision(
        &self,
        _decision: DecisionRecord,
        _updated_delivery: Option<DeliveryRecord>,
        _updated_task: TaskRecord,
    ) -> Result<(), ReceiptError> {
        unimplemented!("batch 1 TDD stub: MemoryStore::save_decision")
    }

    fn get_task(
        &self,
        _profile_id: &str,
        _task_id: &str,
    ) -> Result<Option<TaskRecord>, ReceiptError> {
        unimplemented!("batch 1 TDD stub: MemoryStore::get_task")
    }

    fn get_delivery(
        &self,
        _profile_id: &str,
        _delivery_id: &str,
    ) -> Result<Option<DeliveryRecord>, ReceiptError> {
        unimplemented!("batch 1 TDD stub: MemoryStore::get_delivery")
    }

    fn get_decision(
        &self,
        _profile_id: &str,
        _decision_id: &str,
    ) -> Result<Option<DecisionRecord>, ReceiptError> {
        unimplemented!("batch 1 TDD stub: MemoryStore::get_decision")
    }

    fn latest_task_for_tab(
        &self,
        _profile_id: &str,
        _tab_id: &str,
    ) -> Result<Option<TaskRecord>, ReceiptError> {
        unimplemented!("batch 1 TDD stub: MemoryStore::latest_task_for_tab")
    }

    fn tasks_for_tab(
        &self,
        _profile_id: &str,
        _tab_id: &str,
    ) -> Result<Vec<TaskRecord>, ReceiptError> {
        unimplemented!("batch 1 TDD stub: MemoryStore::tasks_for_tab")
    }

    fn list_tasks_for_workspace(
        &self,
        _profile_id: &str,
        _workspace_key: &str,
    ) -> Result<Vec<TaskRecord>, ReceiptError> {
        unimplemented!("batch 1 TDD stub: MemoryStore::list_tasks_for_workspace")
    }
}
