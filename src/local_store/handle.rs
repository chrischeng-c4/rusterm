//! Reusable store handle with pre-open guards, busy retries, in-lock commit
//! reconciliation, and atomic post-commit bell reporting.

use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::engine::{EngineCapabilities, EngineKind, SqlEngine};
use super::error::StoreError;
use super::fs::FormatMarker;
use super::lock::LockWait;

/// Monotonic/injectable wall clock in milliseconds since Unix epoch.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
}

/// Real system clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(i64::MAX as u128) as i64
    }
}

/// Deterministic clock for retention and rate-limit tests.
#[derive(Debug)]
pub struct ManualClock {
    now_ms: AtomicI64,
}

impl ManualClock {
    pub fn new(initial_ms: i64) -> Self {
        Self {
            now_ms: AtomicI64::new(initial_ms),
        }
    }

    pub fn set_ms(&self, ms: i64) {
        self.now_ms.store(ms, Ordering::SeqCst);
    }

    pub fn advance_ms(&self, delta_ms: i64) {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

/// Deterministic fault injection points for interrupted-write qualification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultPoint {
    DuringInitAfterMarker,
    DuringOpenBusy,
    DuringVerifyTablesBusy,
    PreCommitBusy,
    MidTransactionBeforeCommit,
    DuringCommitUnknownOutcome,
    AfterCommitBeforeReplyUnknownOutcome,
    DuringReconcileReopen,
    PostCommitPermissionCheck,
    PostCommitBeforeBell,
}

pub type FaultHook = Arc<dyn Fn(FaultPoint) -> Result<(), StoreError> + Send + Sync>;

/// Specification identifying an isolated local store directory and its schema identity.
#[derive(Clone, Debug)]
pub struct StoreSpec {
    pub dir: PathBuf,
    pub db_file: String,
    pub lock_file: String,
    pub marker_file: String,
    pub bell_file: String,
    pub channel: String,
    pub engine: EngineKind,
    pub schema_version: u32,
    pub min_writer_version: u32,
    pub required_tables: Vec<String>,
    pub rusqlite_secure_delete: bool,
    pub busy_retry_attempts: usize,
    pub lock_timeout: Duration,
}

/// Result returned from [`StoreHandle::run_tx_reconcile`].
///
/// `bell_error` reports any post-commit bell persistence failure without
/// reversing or losing the committed database transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxOutcome<T> {
    pub value: T,
    pub bell_nonce: Option<u64>,
    pub bell_error: Option<String>,
}

/// Reusable handle encapsulating isolated storage lifecycle, locking, and recovery.
pub struct StoreHandle {
    spec: StoreSpec,
    clock: Arc<dyn Clock>,
    fault: Option<FaultHook>,
}

impl StoreHandle {
    pub fn init_new(
        _spec: StoreSpec,
        _clock: Arc<dyn Clock>,
        _schema_statements: &[&str],
        _init_meta: impl FnOnce(&mut dyn SqlEngine, &FormatMarker, i64) -> Result<(), StoreError>,
        _fault: Option<FaultHook>,
    ) -> Result<Self, StoreError> {
        Err(StoreError::unimplemented(
            "StoreHandle::init_new is not implemented yet",
        ))
    }

    pub fn open_existing(
        _spec: StoreSpec,
        _clock: Arc<dyn Clock>,
        _verify_meta: impl Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
    ) -> Result<Self, StoreError> {
        Err(StoreError::unimplemented(
            "StoreHandle::open_existing is not implemented yet",
        ))
    }

    pub fn open_existing_with_wait(
        _spec: StoreSpec,
        _clock: Arc<dyn Clock>,
        _wait: &LockWait,
        _verify_meta: impl Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
    ) -> Result<Self, StoreError> {
        Err(StoreError::unimplemented(
            "StoreHandle::open_existing_with_wait is not implemented yet",
        ))
    }

    pub fn with_fault(mut self, fault: FaultHook) -> Self {
        self.fault = Some(fault);
        self
    }

    pub fn spec(&self) -> &StoreSpec {
        &self.spec
    }

    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// Runs `op` inside a locked, rollback-journal transaction with bounded pre-commit
    /// `Busy` retries, per-request [`LockWait`] timeout/cancellation, and in-lock
    /// fresh-open reconciliation on uncertain commit outcomes.
    pub fn run_tx_reconcile_with_wait<T, V, F, R>(
        &self,
        _wait: &LockWait,
        _verify_meta: V,
        _op: F,
        _reconcile: R,
    ) -> Result<TxOutcome<T>, StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
        F: Fn(&mut dyn SqlEngine, i64) -> Result<(T, bool), StoreError>,
        R: FnOnce(&mut dyn SqlEngine) -> Result<Option<(T, bool)>, StoreError>,
    {
        Err(StoreError::unimplemented(
            "StoreHandle::run_tx_reconcile_with_wait is not implemented yet",
        ))
    }

    /// Runs `op` using the store's default lock timeout and no cancellation token.
    pub fn run_tx_reconcile<T, V, F, R>(
        &self,
        _verify_meta: V,
        _op: F,
        _reconcile: R,
    ) -> Result<TxOutcome<T>, StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
        F: Fn(&mut dyn SqlEngine, i64) -> Result<(T, bool), StoreError>,
        R: FnOnce(&mut dyn SqlEngine) -> Result<Option<(T, bool)>, StoreError>,
    {
        Err(StoreError::unimplemented(
            "StoreHandle::run_tx_reconcile is not implemented yet",
        ))
    }

    pub fn probe_capabilities<V>(&self, _verify_meta: V) -> Result<EngineCapabilities, StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
    {
        Err(StoreError::unimplemented(
            "StoreHandle::probe_capabilities is not implemented yet",
        ))
    }

    pub fn vacuum<V>(&self, _verify_meta: V) -> Result<(), StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
    {
        Err(StoreError::unimplemented(
            "StoreHandle::vacuum is not implemented yet",
        ))
    }

    pub fn with_engine_checked_with_wait<T, V, F>(
        &self,
        _wait: &LockWait,
        _verify_meta: V,
        _op: F,
    ) -> Result<T, StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
        F: FnOnce(&mut dyn SqlEngine) -> Result<T, StoreError>,
    {
        Err(StoreError::unimplemented(
            "StoreHandle::with_engine_checked_with_wait is not implemented yet",
        ))
    }

    pub fn with_engine_checked<T, V, F>(&self, _verify_meta: V, _op: F) -> Result<T, StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
        F: FnOnce(&mut dyn SqlEngine) -> Result<T, StoreError>,
    {
        Err(StoreError::unimplemented(
            "StoreHandle::with_engine_checked is not implemented yet",
        ))
    }
}
