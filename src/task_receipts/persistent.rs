//! Persistent `ReceiptStore` adapter backed by `rusterm::local_store` (#503 / #502).
//!
//! Uses a completely separate DB, lock file, format marker, schema, and bell from
//! the mailbox while reusing the shared local_store locking and reconciliation layer.

use crate::local_store::handle::CommitObserver;
use crate::local_store::{
    domain_fingerprint, random_id, Clock, EngineKind, FaultHook, FormatMarker, LockWait, SqlEngine,
    SqlValue, StoreError, StoreHandle, StoreSpec, SystemClock,
};
use crate::task_receipts::model::{DecisionRecord, DeliveryRecord, ReceiptError, TaskRecord};
use crate::task_receipts::store::{
    IdempotencyRecord, ReceiptStore, StoreSnapshot, TabLatestEntry, TabTasksEntry,
};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub const DB_FILE: &str = "task-receipts.db";
pub const LOCK_FILE: &str = "task-receipts.lock";
pub const MARKER_FILE: &str = "task-receipts.marker.json";
pub const BELL_FILE: &str = "task-receipts.bell";
pub const CHANNEL: &str = "task_receipts";
pub const SCHEMA_VERSION: u32 = 1;
pub const MIN_WRITER_VERSION: u32 = 1;

const KIND_TASK: &str = "task";
const KIND_ASSIGNMENT: &str = "assignment";
const KIND_DELIVERY: &str = "delivery";
const KIND_DECISION: &str = "decision";
const KIND_TAB_LATEST: &str = "tab_latest";
const KIND_TAB_TASKS: &str = "tab_tasks";
const KIND_IDEMPOTENCY: &str = "idempotency";

const META_DB_ID: &str = "db_id";
const META_SCHEMA_VERSION: &str = "schema_version";
const META_STORE_REVISION: &str = "store_revision";
const META_SNAPSHOT_DIGEST: &str = "snapshot_digest";
const META_CREATED_AT_MS: &str = "created_at_ms";

/// Preflight safety bounds for the snapshot-based first version.
const MAX_RECORD_ROWS: i64 = 100_000;
const MAX_SINGLE_ROW_BYTES: i64 = 1_048_576;
const MAX_TOTAL_PAYLOAD_BYTES: i64 = 64 * 1024 * 1024;

const DEFAULT_BUSY_RETRY_ATTEMPTS: usize = 3;
const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

const SCHEMA_DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS receipt_meta (
        meta_key TEXT PRIMARY KEY NOT NULL,
        meta_value TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS receipt_records (
        profile_id TEXT NOT NULL,
        record_kind TEXT NOT NULL,
        record_id TEXT NOT NULL,
        seq_order INTEGER NOT NULL,
        payload_json TEXT NOT NULL,
        PRIMARY KEY (profile_id, record_kind, record_id)
    )",
    "CREATE TABLE IF NOT EXISTS receipt_mutations (
        mutation_marker TEXT PRIMARY KEY NOT NULL,
        base_digest TEXT NOT NULL,
        staged_digest TEXT NOT NULL,
        applied_at_ms INTEGER NOT NULL
    )",
];

type RecordKey = (String, String, String);
type RecordVal = (i64, String);
type RecordMap = BTreeMap<RecordKey, RecordVal>;

struct StagedPlan {
    base_digest: String,
    staged_digest: String,
    mutation_marker: String,
    store_revision: u64,
    is_noop: bool,
    deletes: Vec<RecordKey>,
    upserts: Vec<(RecordKey, RecordVal)>,
}

/// Builds the dedicated #503 `StoreSpec` inside `dir`.
pub fn default_store_spec(dir: PathBuf) -> StoreSpec {
    StoreSpec {
        dir,
        db_file: DB_FILE.to_owned(),
        lock_file: LOCK_FILE.to_owned(),
        marker_file: MARKER_FILE.to_owned(),
        bell_file: BELL_FILE.to_owned(),
        channel: CHANNEL.to_owned(),
        engine: EngineKind::Rsqlite,
        schema_version: SCHEMA_VERSION,
        min_writer_version: MIN_WRITER_VERSION,
        required_tables: vec![
            "receipt_meta".to_owned(),
            "receipt_records".to_owned(),
            "receipt_mutations".to_owned(),
        ],
        rusqlite_secure_delete: true,
        busy_retry_attempts: DEFAULT_BUSY_RETRY_ATTEMPTS,
        lock_timeout: DEFAULT_LOCK_TIMEOUT,
    }
}

/// Persistent `ReceiptStore` implementation backed by `rusterm::local_store`.
pub struct PersistentReceiptStore {
    handle: StoreHandle,
    wait: LockWait,
}

impl PersistentReceiptStore {
    /// Initializes a brand-new task receipt database inside `dir`.
    pub fn init_new(dir: PathBuf) -> Result<Self, ReceiptError> {
        Self::init_new_with_options(
            dir,
            Arc::new(SystemClock),
            LockWait::with_timeout(DEFAULT_LOCK_TIMEOUT),
            None,
        )
    }

    /// Initializes a brand-new task receipt database with explicit clock, lock wait, and fault hook.
    pub fn init_new_with_options(
        dir: PathBuf,
        clock: Arc<dyn Clock>,
        wait: LockWait,
        fault: Option<FaultHook>,
    ) -> Result<Self, ReceiptError> {
        let spec = default_store_spec(dir);
        let handle =
            StoreHandle::init_new_with_wait(spec, clock, &wait, SCHEMA_DDL, init_meta, fault)
                .map_err(map_store_error)?;
        Ok(Self { handle, wait })
    }

    /// Opens an existing task receipt database inside `dir` and verifies metadata integrity.
    pub fn open_existing(dir: PathBuf) -> Result<Self, ReceiptError> {
        Self::open_existing_with_options(
            dir,
            Arc::new(SystemClock),
            LockWait::with_timeout(DEFAULT_LOCK_TIMEOUT),
        )
    }

    /// Opens an existing task receipt database with explicit clock and lock wait.
    pub fn open_existing_with_options(
        dir: PathBuf,
        clock: Arc<dyn Clock>,
        wait: LockWait,
    ) -> Result<Self, ReceiptError> {
        let spec = default_store_spec(dir);
        let handle = StoreHandle::open_existing_with_wait(spec, clock, &wait, verify_meta)
            .map_err(map_store_error)?;
        Ok(Self { handle, wait })
    }

    /// Returns a read-only reference to the underlying `StoreHandle` for diagnostics/testing.
    pub fn handle(&self) -> &StoreHandle {
        &self.handle
    }

    fn inspect_snapshot<T>(
        &self,
        f: impl FnOnce(&StoreSnapshot) -> Result<T, ReceiptError>,
    ) -> Result<T, ReceiptError> {
        let domain_err: RefCell<Option<ReceiptError>> = RefCell::new(None);
        let ok_val: RefCell<Option<T>> = RefCell::new(None);
        let lock_res = self.handle.with_lock_and_deadline(&self.wait, |locked| {
            locked.inspect(verify_meta, |engine| {
                let (snap, _) = match load_and_validate_snapshot(engine) {
                    Ok(pair) => pair,
                    Err(err) => {
                        *domain_err.borrow_mut() = Some(err);
                        return Ok(());
                    }
                };
                match f(&snap) {
                    Ok(val) => {
                        *ok_val.borrow_mut() = Some(val);
                    }
                    Err(err) => {
                        *domain_err.borrow_mut() = Some(err);
                    }
                }
                Ok(())
            })
        });
        if let Some(err) = domain_err.into_inner() {
            return Err(err);
        }
        lock_res.map_err(map_store_error)?;
        ok_val.into_inner().ok_or(ReceiptError::StoreUnavailable)
    }
}

impl ReceiptStore for PersistentReceiptStore {
    fn health_check(&self) -> Result<(), ReceiptError> {
        self.inspect_snapshot(|_| Ok(()))
    }

    fn validate_consistency(&self) -> Result<(), ReceiptError> {
        self.inspect_snapshot(|_| Ok(()))
    }

    fn read_consistent_snapshot(&self) -> Result<StoreSnapshot, ReceiptError> {
        self.inspect_snapshot(|snap| Ok(snap.clone()))
    }

    fn with_serialized_read<T, F>(&self, f: F) -> Result<T, ReceiptError>
    where
        F: FnOnce(&StoreSnapshot) -> Result<T, ReceiptError>,
    {
        // All fallible reads and consistency checks complete inside `locked.inspect`
        // before invoking `f` exactly once; no fallible storage step follows `f`.
        self.inspect_snapshot(f)
    }

    fn with_write_tx<T, F>(&self, f: F) -> Result<T, ReceiptError>
    where
        F: FnOnce(&mut StoreSnapshot) -> Result<T, ReceiptError>,
    {
        self.with_write_tx_checked(|snap| Ok((f(snap)?, ())), |()| Ok(()))
    }

    fn with_write_tx_checked<T, E, G, S, R>(&self, stage: S, recheck: R) -> Result<T, ReceiptError>
    where
        S: FnOnce(&mut StoreSnapshot) -> Result<(T, E), ReceiptError>,
        R: FnOnce(E) -> Result<G, ReceiptError>,
    {
        let stage_opt: RefCell<Option<S>> = RefCell::new(Some(stage));
        let recheck_opt: RefCell<Option<R>> = RefCell::new(Some(recheck));
        let pending_evidence: RefCell<Option<E>> = RefCell::new(None);
        let result_slot: RefCell<Option<T>> = RefCell::new(None);
        let lease_slot: RefCell<Option<G>> = RefCell::new(None);
        let domain_err: RefCell<Option<ReceiptError>> = RefCell::new(None);
        let recheck_err: RefCell<Option<ReceiptError>> = RefCell::new(None);
        let staged_plan: RefCell<Option<StagedPlan>> = RefCell::new(None);
        let committed_flag = Cell::new(false);

        let before_commit = || -> bool {
            // If already acquired before an earlier commit attempt, keep holding the lease.
            if lease_slot.borrow().is_some() {
                return true;
            }
            let (Some(recheck_fn), Some(evidence)) = (
                recheck_opt.borrow_mut().take(),
                pending_evidence.borrow_mut().take(),
            ) else {
                *recheck_err.borrow_mut() = Some(ReceiptError::StoreUnavailable);
                return false;
            };
            match recheck_fn(evidence) {
                Ok(guard) => {
                    *lease_slot.borrow_mut() = Some(guard);
                    true
                }
                Err(err) => {
                    *recheck_err.borrow_mut() = Some(err);
                    false
                }
            }
        };
        let on_committed = || {
            committed_flag.set(true);
        };
        let observer = CommitObserver {
            before_commit: &before_commit,
            on_committed: &on_committed,
        };

        let tx_res = self.handle.with_lock_and_deadline(&self.wait, |locked| {
            locked.run_tx_reconcile_with_observer(
                verify_meta,
                Some(&observer),
                |engine, now_ms| {
                    #[cfg(test)]
                    let mut test_engine = TestBusyEngine { inner: engine };
                    #[cfg(test)]
                    let engine: &mut dyn SqlEngine = &mut test_engine;

                    let (base_snap, base_digest) =
                        load_and_validate_snapshot(engine).map_err(receipt_to_store_error)?;

                    let mut plan_ref = staged_plan.borrow_mut();
                    if let Some(plan) = plan_ref.as_ref() {
                        // Busy retry after staging: verify base digest matches and replay
                        // ONLY the staged DB mutations (never re-run `stage`).
                        if plan.base_digest != base_digest {
                            return Err(StoreError::Corrupt(
                                "receipt base snapshot changed during busy retry".to_owned(),
                            ));
                        }
                        if plan.is_noop {
                            return Ok(((), false));
                        }
                        apply_staged_plan(engine, plan, now_ms)?;
                        return Ok(((), true));
                    }

                    // First successful entry into the SQL transaction callback: run `stage` once.
                    let stage_fn = stage_opt.borrow_mut().take().ok_or_else(|| {
                        StoreError::Corrupt("receipt stage closure already consumed".to_owned())
                    })?;
                    let mut staged_snap = base_snap.clone();
                    let (val, evidence) = match stage_fn(&mut staged_snap) {
                        Ok(pair) => pair,
                        Err(err) => {
                            *domain_err.borrow_mut() = Some(err);
                            return Err(StoreError::InvalidInput("domain rejected".to_owned()));
                        }
                    };
                    if let Err(err) = staged_snap.validate_consistency() {
                        *domain_err.borrow_mut() = Some(err);
                        return Err(StoreError::Corrupt(
                            "staged receipt snapshot failed consistency check".to_owned(),
                        ));
                    }

                    let plan = match build_staged_plan(&base_snap, &base_digest, &staged_snap) {
                        Ok(plan) => plan,
                        Err(err) => {
                            *domain_err.borrow_mut() = Some(err.clone());
                            return Err(receipt_to_store_error(err));
                        }
                    };
                    if plan.is_noop {
                        // Still run final owner recheck under store -> owner lock order and hold
                        // the lease until the transaction finishes, without any physical writes.
                        let recheck_fn = recheck_opt.borrow_mut().take().ok_or_else(|| {
                            *recheck_err.borrow_mut() = Some(ReceiptError::StoreUnavailable);
                            StoreError::Storage("receipt recheck already consumed".to_owned())
                        })?;
                        match recheck_fn(evidence) {
                            Ok(guard) => {
                                *lease_slot.borrow_mut() = Some(guard);
                            }
                            Err(err) => {
                                *recheck_err.borrow_mut() = Some(err);
                                return Err(StoreError::InvalidInput(
                                    "receipt recheck rejected".to_owned(),
                                ));
                            }
                        }
                        *result_slot.borrow_mut() = Some(val);
                        *plan_ref = Some(plan);
                        return Ok(((), false));
                    }
                    apply_staged_plan(engine, &plan, now_ms)?;

                    *result_slot.borrow_mut() = Some(val);
                    *pending_evidence.borrow_mut() = Some(evidence);
                    *plan_ref = Some(plan);
                    Ok(((), true))
                },
                |engine| {
                    let plan_ref = staged_plan.borrow();
                    let Some(plan) = plan_ref.as_ref() else {
                        return Ok(None);
                    };
                    if plan.is_noop {
                        return Ok(None);
                    }
                    reconcile_mutation(engine, plan)
                },
            )
        });

        // Explicitly hold `lease_slot` until after commit/rollback/reconcile finishes.
        let outcome = if let Some(err) = domain_err.into_inner() {
            Err(err)
        } else if let Some(err) = recheck_err.into_inner() {
            Err(err)
        } else {
            match tx_res {
                Ok(tx_outcome) => {
                    if tx_outcome.bell_error.is_some() {
                        Err(ReceiptError::StorePostCommitFailure)
                    } else {
                        result_slot
                            .into_inner()
                            .ok_or(ReceiptError::StoreOutcomeUnknown)
                    }
                }
                Err(store_err) => {
                    if committed_flag.get() {
                        Err(ReceiptError::StorePostCommitFailure)
                    } else {
                        Err(map_store_error(store_err))
                    }
                }
            }
        };
        drop(lease_slot);
        outcome
    }

    fn get_task(
        &self,
        profile_id: &str,
        task_id: &str,
    ) -> Result<Option<TaskRecord>, ReceiptError> {
        self.inspect_snapshot(|snap| Ok(snap.get_task(profile_id, task_id).cloned()))
    }

    fn get_delivery(
        &self,
        profile_id: &str,
        delivery_id: &str,
    ) -> Result<Option<DeliveryRecord>, ReceiptError> {
        self.inspect_snapshot(|snap| Ok(snap.get_delivery(profile_id, delivery_id).cloned()))
    }

    fn get_decision(
        &self,
        profile_id: &str,
        decision_id: &str,
    ) -> Result<Option<DecisionRecord>, ReceiptError> {
        self.inspect_snapshot(|snap| Ok(snap.get_decision(profile_id, decision_id).cloned()))
    }

    fn latest_task_for_tab(
        &self,
        profile_id: &str,
        tab_id: &str,
    ) -> Result<Option<TaskRecord>, ReceiptError> {
        self.inspect_snapshot(|snap| Ok(snap.latest_task_for_tab(profile_id, tab_id).cloned()))
    }

    fn tasks_for_tab(
        &self,
        profile_id: &str,
        tab_id: &str,
    ) -> Result<Vec<TaskRecord>, ReceiptError> {
        self.inspect_snapshot(|snap| {
            Ok(snap
                .tasks_for_tab(profile_id, tab_id)
                .into_iter()
                .cloned()
                .collect())
        })
    }

    fn list_tasks_for_workspace(
        &self,
        profile_id: &str,
        workspace_key: &str,
    ) -> Result<Vec<TaskRecord>, ReceiptError> {
        self.inspect_snapshot(|snap| {
            Ok(snap
                .tasks
                .get(profile_id)
                .map(|m| {
                    m.values()
                        .filter(|t| t.workspace_key == workspace_key)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default())
        })
    }
}

fn map_store_error(err: StoreError) -> ReceiptError {
    match err {
        StoreError::Corrupt(_) => ReceiptError::StoreCorrupt,
        StoreError::OutcomeUnknown(_) => ReceiptError::StoreOutcomeUnknown,
        StoreError::PostCommit { .. } => ReceiptError::StorePostCommitFailure,
        StoreError::InvalidInput(_)
        | StoreError::Storage(_)
        | StoreError::Busy(_)
        | StoreError::Cancelled(_) => ReceiptError::StoreUnavailable,
        _ => ReceiptError::StoreUnavailable,
    }
}

fn receipt_to_store_error(err: ReceiptError) -> StoreError {
    match err {
        ReceiptError::InvalidInput(_) => {
            StoreError::InvalidInput("task receipt payload rejected".to_owned())
        }
        ReceiptError::StoreCorrupt => {
            StoreError::Corrupt("task receipt store integrity error".to_owned())
        }
        ReceiptError::StoreOutcomeUnknown => {
            StoreError::OutcomeUnknown("task receipt outcome unknown".to_owned())
        }
        ReceiptError::StorePostCommitFailure => StoreError::PostCommit {
            cause: Box::new(StoreError::Storage(
                "task receipt post-commit failure".to_owned(),
            )),
        },
        _ => StoreError::Storage("task receipt store unavailable".to_owned()),
    }
}

fn init_meta(
    engine: &mut dyn SqlEngine,
    marker: &FormatMarker,
    now_ms: i64,
) -> Result<(), StoreError> {
    let empty_snap = StoreSnapshot {
        schema_version: marker.schema_version,
        ..StoreSnapshot::default()
    };
    let digest = snapshot_digest(&empty_snap).map_err(receipt_to_store_error)?;
    let schema_version_str = marker.schema_version.to_string();
    let created_at_str = now_ms.to_string();
    let entries = [
        (META_DB_ID, marker.db_id.as_str()),
        (META_SCHEMA_VERSION, schema_version_str.as_str()),
        (META_STORE_REVISION, "0"),
        (META_SNAPSHOT_DIGEST, digest.as_str()),
        (META_CREATED_AT_MS, created_at_str.as_str()),
    ];
    for (k, v) in entries {
        upsert_meta(engine, k, v)?;
    }
    Ok(())
}

fn verify_meta(engine: &mut dyn SqlEngine, marker: &FormatMarker) -> Result<(), StoreError> {
    if marker.channel != CHANNEL || marker.schema_version != SCHEMA_VERSION {
        return Err(StoreError::Corrupt(
            "task receipt marker channel or schema mismatch".to_owned(),
        ));
    }
    let db_id = get_meta(engine, META_DB_ID)?
        .ok_or_else(|| StoreError::Corrupt("missing receipt db_id metadata".to_owned()))?;
    if db_id != marker.db_id {
        return Err(StoreError::Corrupt(
            "receipt db_id does not match format marker".to_owned(),
        ));
    }
    let schema_str = get_meta(engine, META_SCHEMA_VERSION)?
        .ok_or_else(|| StoreError::Corrupt("missing receipt schema_version metadata".to_owned()))?;
    if schema_str != marker.schema_version.to_string() {
        return Err(StoreError::Corrupt(
            "receipt schema_version metadata mismatch".to_owned(),
        ));
    }
    Ok(())
}

fn get_meta(engine: &mut dyn SqlEngine, key: &str) -> Result<Option<String>, StoreError> {
    let rows = engine.query(
        "SELECT meta_value FROM receipt_meta WHERE meta_key = ?1",
        &[SqlValue::Text(key.to_owned())],
    )?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let val = row
        .first()
        .and_then(SqlValue::as_text)
        .ok_or_else(|| StoreError::Corrupt("receipt metadata value is not text".to_owned()))?;
    Ok(Some(val.to_owned()))
}

fn upsert_meta(engine: &mut dyn SqlEngine, key: &str, value: &str) -> Result<(), StoreError> {
    engine.execute(
        "INSERT OR REPLACE INTO receipt_meta (meta_key, meta_value) VALUES (?1, ?2)",
        &[
            SqlValue::Text(key.to_owned()),
            SqlValue::Text(value.to_owned()),
        ],
    )
}

fn snapshot_digest(snap: &StoreSnapshot) -> Result<String, ReceiptError> {
    let bytes = serde_json::to_vec(snap).map_err(|_| ReceiptError::StoreCorrupt)?;
    let rev = snap.store_revision.to_string();
    let ver = snap.schema_version.to_string();
    Ok(domain_fingerprint(
        "task_receipts_snapshot_v1",
        &[ver.as_str(), rev.as_str()],
        &bytes,
    ))
}

fn idempotency_record_id(rec: &IdempotencyRecord) -> String {
    domain_fingerprint(
        "task_receipts_idem_key_v1",
        &[
            rec.profile_id.as_str(),
            rec.workspace_key.as_str(),
            rec.caller_tab_id.as_str(),
            rec.op_kind.as_str(),
            rec.key.as_str(),
        ],
        &[],
    )
}

fn snapshot_to_records(snap: &StoreSnapshot) -> Result<RecordMap, ReceiptError> {
    let mut map = RecordMap::new();
    for (profile, tasks) in &snap.tasks {
        for (task_id, task) in tasks {
            let payload = serde_json::to_string(task).map_err(|_| ReceiptError::StoreCorrupt)?;
            map.insert(
                (profile.clone(), KIND_TASK.to_owned(), task_id.clone()),
                (0, payload),
            );
        }
    }
    for (profile, assigns) in &snap.assignments {
        for (asgn_id, task_id) in assigns {
            let payload = serde_json::to_string(task_id).map_err(|_| ReceiptError::StoreCorrupt)?;
            map.insert(
                (profile.clone(), KIND_ASSIGNMENT.to_owned(), asgn_id.clone()),
                (0, payload),
            );
        }
    }
    for (profile, deliveries) in &snap.deliveries {
        for (delivery_id, delivery) in deliveries {
            let payload =
                serde_json::to_string(delivery).map_err(|_| ReceiptError::StoreCorrupt)?;
            map.insert(
                (
                    profile.clone(),
                    KIND_DELIVERY.to_owned(),
                    delivery_id.clone(),
                ),
                (0, payload),
            );
        }
    }
    for (profile, decisions) in &snap.decisions {
        for (decision_id, decision) in decisions {
            let payload =
                serde_json::to_string(decision).map_err(|_| ReceiptError::StoreCorrupt)?;
            map.insert(
                (
                    profile.clone(),
                    KIND_DECISION.to_owned(),
                    decision_id.clone(),
                ),
                (0, payload),
            );
        }
    }
    for (idx, entry) in snap.latest_task_by_tab.iter().enumerate() {
        let payload = serde_json::to_string(entry).map_err(|_| ReceiptError::StoreCorrupt)?;
        let key = (
            entry.profile_id.clone(),
            KIND_TAB_LATEST.to_owned(),
            entry.tab_id.clone(),
        );
        if map.insert(key, (idx as i64, payload)).is_some() {
            return Err(ReceiptError::StoreCorrupt);
        }
    }
    for (idx, entry) in snap.tasks_by_tab.iter().enumerate() {
        let payload = serde_json::to_string(entry).map_err(|_| ReceiptError::StoreCorrupt)?;
        let key = (
            entry.profile_id.clone(),
            KIND_TAB_TASKS.to_owned(),
            entry.tab_id.clone(),
        );
        if map.insert(key, (idx as i64, payload)).is_some() {
            return Err(ReceiptError::StoreCorrupt);
        }
    }
    for (idx, rec) in snap.idempotency.iter().enumerate() {
        let payload = serde_json::to_string(rec).map_err(|_| ReceiptError::StoreCorrupt)?;
        let key = (
            rec.profile_id.clone(),
            KIND_IDEMPOTENCY.to_owned(),
            idempotency_record_id(rec),
        );
        if map.insert(key, (idx as i64, payload)).is_some() {
            return Err(ReceiptError::StoreCorrupt);
        }
    }
    Ok(map)
}

fn load_and_validate_snapshot(
    engine: &mut dyn SqlEngine,
) -> Result<(StoreSnapshot, String), ReceiptError> {
    let schema_str = get_meta(engine, META_SCHEMA_VERSION)
        .map_err(map_store_error)?
        .ok_or(ReceiptError::StoreCorrupt)?;
    let schema_version: u32 = schema_str.parse().map_err(|_| ReceiptError::StoreCorrupt)?;
    if schema_version != SCHEMA_VERSION {
        return Err(ReceiptError::StoreCorrupt);
    }

    let rev_str = get_meta(engine, META_STORE_REVISION)
        .map_err(map_store_error)?
        .ok_or(ReceiptError::StoreCorrupt)?;
    let store_revision: u64 = rev_str.parse().map_err(|_| ReceiptError::StoreCorrupt)?;

    let stored_digest = get_meta(engine, META_SNAPSHOT_DIGEST)
        .map_err(map_store_error)?
        .ok_or(ReceiptError::StoreCorrupt)?;

    // Preflight count and UTF-8 byte bounds before loading rows into memory.
    // `LENGTH(CAST(... AS BLOB))` measures exact UTF-8 bytes rather than character count.
    let bounds_rows = engine
        .query(
            "SELECT COUNT(*), COALESCE(MAX(LENGTH(CAST(payload_json AS BLOB))), 0), \
             COALESCE(SUM(LENGTH(CAST(payload_json AS BLOB))), 0) FROM receipt_records",
            &[],
        )
        .map_err(map_store_error)?;
    let bounds = bounds_rows.first().ok_or(ReceiptError::StoreCorrupt)?;
    let row_count = bounds
        .first()
        .and_then(SqlValue::as_i64)
        .ok_or(ReceiptError::StoreCorrupt)?;
    let max_row_bytes = bounds
        .get(1)
        .and_then(SqlValue::as_i64)
        .ok_or(ReceiptError::StoreCorrupt)?;
    let total_bytes = bounds
        .get(2)
        .and_then(SqlValue::as_i64)
        .ok_or(ReceiptError::StoreCorrupt)?;
    if row_count > MAX_RECORD_ROWS
        || max_row_bytes > MAX_SINGLE_ROW_BYTES
        || total_bytes > MAX_TOTAL_PAYLOAD_BYTES
    {
        return Err(ReceiptError::StoreCorrupt);
    }

    let rows = engine
        .query(
            "SELECT profile_id, record_kind, record_id, payload_json \
             FROM receipt_records \
             ORDER BY seq_order ASC, profile_id ASC, record_id ASC \
             LIMIT ?1",
            &[SqlValue::Integer(MAX_RECORD_ROWS)],
        )
        .map_err(map_store_error)?;

    let mut snap = StoreSnapshot {
        schema_version,
        store_revision,
        ..StoreSnapshot::default()
    };

    let mut loaded_rows: i64 = 0;
    let mut loaded_bytes: i64 = 0;
    for row in rows {
        loaded_rows = loaded_rows
            .checked_add(1)
            .ok_or(ReceiptError::StoreCorrupt)?;
        if loaded_rows > MAX_RECORD_ROWS {
            return Err(ReceiptError::StoreCorrupt);
        }
        let profile = row
            .first()
            .and_then(SqlValue::as_text)
            .ok_or(ReceiptError::StoreCorrupt)?;
        let kind = row
            .get(1)
            .and_then(SqlValue::as_text)
            .ok_or(ReceiptError::StoreCorrupt)?;
        let record_id = row
            .get(2)
            .and_then(SqlValue::as_text)
            .ok_or(ReceiptError::StoreCorrupt)?;
        let payload = row
            .get(3)
            .and_then(SqlValue::as_text)
            .ok_or(ReceiptError::StoreCorrupt)?;
        let payload_len = i64::try_from(payload.len()).map_err(|_| ReceiptError::StoreCorrupt)?;
        if payload_len > MAX_SINGLE_ROW_BYTES {
            return Err(ReceiptError::StoreCorrupt);
        }
        loaded_bytes = loaded_bytes
            .checked_add(payload_len)
            .ok_or(ReceiptError::StoreCorrupt)?;
        if loaded_bytes > MAX_TOTAL_PAYLOAD_BYTES {
            return Err(ReceiptError::StoreCorrupt);
        }

        match kind {
            KIND_TASK => {
                let task: TaskRecord =
                    serde_json::from_str(payload).map_err(|_| ReceiptError::StoreCorrupt)?;
                if task.profile_id != profile || task.task_id != record_id {
                    return Err(ReceiptError::StoreCorrupt);
                }
                if snap
                    .tasks
                    .entry(profile.to_owned())
                    .or_default()
                    .insert(record_id.to_owned(), task)
                    .is_some()
                {
                    return Err(ReceiptError::StoreCorrupt);
                }
            }
            KIND_ASSIGNMENT => {
                let task_id: String =
                    serde_json::from_str(payload).map_err(|_| ReceiptError::StoreCorrupt)?;
                if snap
                    .assignments
                    .entry(profile.to_owned())
                    .or_default()
                    .insert(record_id.to_owned(), task_id)
                    .is_some()
                {
                    return Err(ReceiptError::StoreCorrupt);
                }
            }
            KIND_DELIVERY => {
                let delivery: DeliveryRecord =
                    serde_json::from_str(payload).map_err(|_| ReceiptError::StoreCorrupt)?;
                if delivery.delivery_id != record_id {
                    return Err(ReceiptError::StoreCorrupt);
                }
                if snap
                    .deliveries
                    .entry(profile.to_owned())
                    .or_default()
                    .insert(record_id.to_owned(), delivery)
                    .is_some()
                {
                    return Err(ReceiptError::StoreCorrupt);
                }
            }
            KIND_DECISION => {
                let decision: DecisionRecord =
                    serde_json::from_str(payload).map_err(|_| ReceiptError::StoreCorrupt)?;
                if decision.decision_id != record_id {
                    return Err(ReceiptError::StoreCorrupt);
                }
                if snap
                    .decisions
                    .entry(profile.to_owned())
                    .or_default()
                    .insert(record_id.to_owned(), decision)
                    .is_some()
                {
                    return Err(ReceiptError::StoreCorrupt);
                }
            }
            KIND_TAB_LATEST => {
                let entry: TabLatestEntry =
                    serde_json::from_str(payload).map_err(|_| ReceiptError::StoreCorrupt)?;
                if entry.profile_id != profile || entry.tab_id != record_id {
                    return Err(ReceiptError::StoreCorrupt);
                }
                snap.latest_task_by_tab.push(entry);
            }
            KIND_TAB_TASKS => {
                let entry: TabTasksEntry =
                    serde_json::from_str(payload).map_err(|_| ReceiptError::StoreCorrupt)?;
                if entry.profile_id != profile || entry.tab_id != record_id {
                    return Err(ReceiptError::StoreCorrupt);
                }
                snap.tasks_by_tab.push(entry);
            }
            KIND_IDEMPOTENCY => {
                let rec: IdempotencyRecord =
                    serde_json::from_str(payload).map_err(|_| ReceiptError::StoreCorrupt)?;
                if rec.profile_id != profile || idempotency_record_id(&rec) != record_id {
                    return Err(ReceiptError::StoreCorrupt);
                }
                snap.idempotency.push(rec);
            }
            _ => return Err(ReceiptError::StoreCorrupt),
        }
    }

    snap.validate_consistency()?;
    let computed_digest = snapshot_digest(&snap)?;
    if computed_digest != stored_digest {
        return Err(ReceiptError::StoreCorrupt);
    }
    Ok((snap, computed_digest))
}

fn check_record_map_bounds(rows: &RecordMap) -> Result<(), ReceiptError> {
    let row_count = i64::try_from(rows.len())
        .map_err(|_| ReceiptError::InvalidInput("receipt row count exceeds limit"))?;
    if row_count > MAX_RECORD_ROWS {
        return Err(ReceiptError::InvalidInput(
            "receipt row count exceeds limit",
        ));
    }
    let mut total_bytes: i64 = 0;
    for (_, payload) in rows.values() {
        let row_bytes = i64::try_from(payload.len())
            .map_err(|_| ReceiptError::InvalidInput("receipt row exceeds byte limit"))?;
        if row_bytes > MAX_SINGLE_ROW_BYTES {
            return Err(ReceiptError::InvalidInput("receipt row exceeds byte limit"));
        }
        total_bytes = total_bytes
            .checked_add(row_bytes)
            .ok_or(ReceiptError::InvalidInput(
                "receipt snapshot exceeds byte limit",
            ))?;
        if total_bytes > MAX_TOTAL_PAYLOAD_BYTES {
            return Err(ReceiptError::InvalidInput(
                "receipt snapshot exceeds byte limit",
            ));
        }
    }
    Ok(())
}

fn build_staged_plan(
    base_snap: &StoreSnapshot,
    base_digest: &str,
    staged_snap: &StoreSnapshot,
) -> Result<StagedPlan, ReceiptError> {
    let base_rows = snapshot_to_records(base_snap)?;
    let staged_rows = snapshot_to_records(staged_snap)?;
    check_record_map_bounds(&staged_rows)?;

    let mut deletes = Vec::new();
    for key in base_rows.keys() {
        if !staged_rows.contains_key(key) {
            deletes.push(key.clone());
        }
    }
    let mut upserts = Vec::new();
    for (key, val) in &staged_rows {
        if base_rows.get(key) != Some(val) {
            upserts.push((key.clone(), val.clone()));
        }
    }

    let staged_digest = snapshot_digest(staged_snap)?;
    let is_noop = deletes.is_empty() && upserts.is_empty() && staged_digest == base_digest;
    Ok(StagedPlan {
        base_digest: base_digest.to_owned(),
        staged_digest,
        mutation_marker: random_id("rcpt-mut"),
        store_revision: staged_snap.store_revision,
        is_noop,
        deletes,
        upserts,
    })
}

fn apply_staged_plan(
    engine: &mut dyn SqlEngine,
    plan: &StagedPlan,
    now_ms: i64,
) -> Result<(), StoreError> {
    for (profile, kind, record_id) in &plan.deletes {
        engine.execute(
            "DELETE FROM receipt_records \
             WHERE profile_id = ?1 AND record_kind = ?2 AND record_id = ?3",
            &[
                SqlValue::Text(profile.clone()),
                SqlValue::Text(kind.clone()),
                SqlValue::Text(record_id.clone()),
            ],
        )?;
    }
    for ((profile, kind, record_id), (seq_order, payload_json)) in &plan.upserts {
        engine.execute(
            "INSERT OR REPLACE INTO receipt_records \
             (profile_id, record_kind, record_id, seq_order, payload_json) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            &[
                SqlValue::Text(profile.clone()),
                SqlValue::Text(kind.clone()),
                SqlValue::Text(record_id.clone()),
                SqlValue::Integer(*seq_order),
                SqlValue::Text(payload_json.clone()),
            ],
        )?;
    }
    upsert_meta(
        engine,
        META_STORE_REVISION,
        &plan.store_revision.to_string(),
    )?;
    upsert_meta(engine, META_SNAPSHOT_DIGEST, &plan.staged_digest)?;
    engine.execute(
        "INSERT INTO receipt_mutations \
         (mutation_marker, base_digest, staged_digest, applied_at_ms) \
         VALUES (?1, ?2, ?3, ?4)",
        &[
            SqlValue::Text(plan.mutation_marker.clone()),
            SqlValue::Text(plan.base_digest.clone()),
            SqlValue::Text(plan.staged_digest.clone()),
            SqlValue::Integer(now_ms),
        ],
    )?;
    Ok(())
}

fn reconcile_mutation(
    engine: &mut dyn SqlEngine,
    plan: &StagedPlan,
) -> Result<Option<((), bool)>, StoreError> {
    let rows = engine.query(
        "SELECT base_digest, staged_digest FROM receipt_mutations WHERE mutation_marker = ?1",
        &[SqlValue::Text(plan.mutation_marker.clone())],
    )?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let rec_base = row
        .first()
        .and_then(SqlValue::as_text)
        .ok_or_else(|| StoreError::Corrupt("mutation base_digest is not text".to_owned()))?;
    let rec_staged = row
        .get(1)
        .and_then(SqlValue::as_text)
        .ok_or_else(|| StoreError::Corrupt("mutation staged_digest is not text".to_owned()))?;
    if rec_base != plan.base_digest || rec_staged != plan.staged_digest {
        return Err(StoreError::Corrupt(
            "mutation marker digest mismatch".to_owned(),
        ));
    }
    let current_digest = get_meta(engine, META_SNAPSHOT_DIGEST)?.ok_or_else(|| {
        StoreError::Corrupt("missing snapshot digest during reconcile".to_owned())
    })?;
    if current_digest != plan.staged_digest {
        return Err(StoreError::Corrupt(
            "snapshot digest does not match committed mutation".to_owned(),
        ));
    }
    Ok(Some(((), true)))
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpBusyTarget {
    LoadQuery,
    ApplyWrite,
}

#[cfg(test)]
struct OpBusyState {
    target: OpBusyTarget,
    hits: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
thread_local! {
    static OP_BUSY_FAULT: RefCell<Option<OpBusyState>> = const { RefCell::new(None) };
}

#[cfg(test)]
pub struct OpBusyGuard {
    hits: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
impl OpBusyGuard {
    pub fn hits(&self) -> usize {
        self.hits.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(test)]
impl Drop for OpBusyGuard {
    fn drop(&mut self) {
        OP_BUSY_FAULT.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

#[cfg(test)]
pub fn arm_op_busy_fault_for_test(target: OpBusyTarget) -> OpBusyGuard {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    OP_BUSY_FAULT.with(|slot| {
        *slot.borrow_mut() = Some(OpBusyState {
            target,
            hits: Arc::clone(&hits),
        });
    });
    OpBusyGuard { hits }
}

#[cfg(test)]
fn take_op_busy_hit(expected: OpBusyTarget) -> bool {
    OP_BUSY_FAULT.with(|slot| {
        let borrow = slot.borrow();
        let Some(state) = borrow.as_ref() else {
            return false;
        };
        if state.target != expected {
            return false;
        }
        state
            .hits
            .compare_exchange(
                0,
                1,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
    })
}

#[cfg(test)]
struct TestBusyEngine<'a> {
    inner: &'a mut dyn SqlEngine,
}

#[cfg(test)]
impl SqlEngine for TestBusyEngine<'_> {
    fn kind(&self) -> EngineKind {
        self.inner.kind()
    }

    fn query(&mut self, sql: &str, params: &[SqlValue]) -> Result<Vec<Vec<SqlValue>>, StoreError> {
        if sql.contains("receipt_records") && take_op_busy_hit(OpBusyTarget::LoadQuery) {
            return Err(StoreError::Busy("injected load query busy".to_owned()));
        }
        self.inner.query(sql, params)
    }

    fn execute(&mut self, sql: &str, params: &[SqlValue]) -> Result<(), StoreError> {
        if (sql.contains("INSERT") || sql.contains("DELETE"))
            && sql.contains("receipt_records")
            && take_op_busy_hit(OpBusyTarget::ApplyWrite)
        {
            return Err(StoreError::Busy("injected apply write busy".to_owned()));
        }
        self.inner.execute(sql, params)
    }

    fn vacuum(&mut self) -> Result<(), StoreError> {
        self.inner.vacuum()
    }

    fn probe_capabilities(&mut self) -> crate::local_store::EngineCapabilities {
        self.inner.probe_capabilities()
    }
}
