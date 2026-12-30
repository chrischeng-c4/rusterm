//! Reusable store handle with pre-open guards, busy retries, in-lock commit
//! reconciliation, and atomic post-commit bell reporting.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::engine::{open_engine, EngineCapabilities, EngineKind, SqlEngine, SqlValue};
use super::error::StoreError;
use super::fs::{
    ensure_private_dir, ensure_private_file, ensure_private_side_files, exclude_from_backup,
    random_id, refuse_existing_store_files, touch_bell, FormatMarker, FormatStage,
};
use super::lock::{LockWait, StoreLock};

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

/// Optional foreground commit observer invoked ONLY on the user operation
/// transaction (never on maintenance/retention pre-steps).
pub struct CommitObserver<'a> {
    /// Called atomically right after the final pre-`COMMIT` cancel check and
    /// immediately before `COMMIT` executes. Returning `false` rolls back.
    pub before_commit: &'a dyn Fn() -> bool,
    /// Called once `COMMIT` (or uncertain-commit reconciliation) confirms the
    /// transaction is durably committed, before post-commit permission checks
    /// and bell notification.
    pub on_committed: &'a dyn Fn(),
}

#[cfg(test)]
pub(crate) type CommitBarrierHook = dyn Fn() + Send + Sync;

#[cfg(test)]
std::thread_local! {
    static COMMIT_BARRIER_HOOK: std::cell::RefCell<Option<Arc<CommitBarrierHook>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn current_commit_barrier_hook() -> Option<Arc<CommitBarrierHook>> {
    COMMIT_BARRIER_HOOK.with(|slot| slot.borrow().clone())
}

#[cfg(test)]
pub(crate) struct CommitBarrierGuard(Option<Arc<CommitBarrierHook>>);

#[cfg(test)]
impl CommitBarrierGuard {
    pub(crate) fn install(hook: Arc<CommitBarrierHook>) -> Self {
        let prev = COMMIT_BARRIER_HOOK.with(|slot| slot.borrow_mut().replace(hook));
        Self(prev)
    }
}

#[cfg(test)]
impl Drop for CommitBarrierGuard {
    fn drop(&mut self) {
        COMMIT_BARRIER_HOOK.with(|slot| {
            *slot.borrow_mut() = self.0.take();
        });
    }
}

#[cfg(test)]
fn fire_commit_barrier_hook() {
    if let Some(hook) = current_commit_barrier_hook() {
        hook();
    }
}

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

/// Holds one acquired `StoreLock`, one request deadline, and one clock snapshot
/// so that an optional maintenance pre-step and the requested operation share the
/// exact same lock acquisition and timestamp without re-locking.
pub struct LockedStoreSession<'a> {
    handle: &'a StoreHandle,
    wait: &'a LockWait,
    deadline: Instant,
    now_ms: i64,
    marker: FormatMarker,
    db_path: PathBuf,
    _lock: StoreLock,
}

impl<'a> LockedStoreSession<'a> {
    pub fn now_ms(&self) -> i64 {
        self.now_ms
    }

    pub fn inspect<T, V, F>(&self, verify_meta: V, op: F) -> Result<T, StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
        F: FnOnce(&mut dyn SqlEngine) -> Result<T, StoreError>,
    {
        self.wait.check_cancelled()?;
        if Instant::now() >= self.deadline {
            return Err(StoreError::Busy("store deadline elapsed".into()));
        }
        let mut engine = self.handle.open_and_verify_with_wait(
            self.wait,
            self.deadline,
            &self.marker,
            &self.db_path,
            &verify_meta,
        )?;
        self.wait.check_cancelled()?;
        if Instant::now() >= self.deadline {
            return Err(StoreError::Busy("store deadline elapsed".into()));
        }
        op(&mut *engine)
    }

    pub fn run_tx_reconcile<T, V, F, R>(
        &self,
        verify_meta: V,
        op: F,
        reconcile: R,
    ) -> Result<TxOutcome<T>, StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
        F: Fn(&mut dyn SqlEngine, i64) -> Result<(T, bool), StoreError>,
        R: FnOnce(&mut dyn SqlEngine) -> Result<Option<(T, bool)>, StoreError>,
    {
        self.run_tx_reconcile_with_observer(verify_meta, None, op, reconcile)
    }

    pub fn run_tx_reconcile_with_observer<T, V, F, R>(
        &self,
        verify_meta: V,
        observer: Option<&CommitObserver<'_>>,
        op: F,
        reconcile: R,
    ) -> Result<TxOutcome<T>, StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
        F: Fn(&mut dyn SqlEngine, i64) -> Result<(T, bool), StoreError>,
        R: FnOnce(&mut dyn SqlEngine) -> Result<Option<(T, bool)>, StoreError>,
    {
        self.handle.run_tx_reconcile_locked(
            self.wait,
            self.deadline,
            Some(self.now_ms),
            &self.marker,
            &self.db_path,
            observer,
            verify_meta,
            op,
            reconcile,
        )
    }
}

impl StoreHandle {
    pub fn init_new(
        spec: StoreSpec,
        clock: Arc<dyn Clock>,
        schema_statements: &[&str],
        init_meta: impl FnOnce(&mut dyn SqlEngine, &FormatMarker, i64) -> Result<(), StoreError>,
        fault: Option<FaultHook>,
    ) -> Result<Self, StoreError> {
        let wait = LockWait::with_timeout(spec.lock_timeout);
        Self::init_new_with_wait(spec, clock, &wait, schema_statements, init_meta, fault)
    }

    pub fn init_new_with_wait(
        spec: StoreSpec,
        clock: Arc<dyn Clock>,
        wait: &LockWait,
        schema_statements: &[&str],
        init_meta: impl FnOnce(&mut dyn SqlEngine, &FormatMarker, i64) -> Result<(), StoreError>,
        fault: Option<FaultHook>,
    ) -> Result<Self, StoreError> {
        let deadline = Instant::now() + wait.timeout;
        Self::init_new_until(
            spec,
            clock,
            wait,
            deadline,
            schema_statements,
            init_meta,
            fault,
        )
    }

    pub fn init_new_until(
        spec: StoreSpec,
        clock: Arc<dyn Clock>,
        wait: &LockWait,
        deadline: Instant,
        schema_statements: &[&str],
        init_meta: impl FnOnce(&mut dyn SqlEngine, &FormatMarker, i64) -> Result<(), StoreError>,
        fault: Option<FaultHook>,
    ) -> Result<Self, StoreError> {
        if spec.channel.trim().is_empty() || spec.channel.contains('\0') {
            return Err(StoreError::InvalidInput(
                "channel must be non-empty and contain no NUL".into(),
            ));
        }
        wait.check_cancelled()?;
        if Instant::now() >= deadline {
            return Err(StoreError::Busy("store lock wait timed out".into()));
        }
        ensure_private_dir(&spec.dir)?;
        let _lock = StoreLock::acquire_until(&spec.dir, &spec.lock_file, wait, deadline)?;
        refuse_existing_store_files(&spec.dir, &spec.marker_file, &spec.db_file)?;

        let db_path = spec.dir.join(&spec.db_file);
        let db_id = random_id("db");
        let mut marker = FormatMarker {
            channel: spec.channel.clone(),
            engine: spec.engine,
            db_id,
            schema_version: spec.schema_version,
            min_writer_version: spec.min_writer_version,
            stage: FormatStage::Initializing,
        };
        marker.write_atomic(&spec.dir, &spec.marker_file)?;
        if let Some(ref f) = fault {
            f(FaultPoint::DuringInitAfterMarker)?;
        }

        let mut engine = open_engine(spec.engine, &db_path, spec.rusqlite_secure_delete)?;
        let now_ms = clock.now_ms();
        engine.execute("BEGIN", &[])?;
        let init_res = (|| -> Result<(), StoreError> {
            for stmt in schema_statements {
                engine.execute(stmt, &[])?;
            }
            verify_required_tables_in(&spec.required_tables, &mut *engine)?;
            init_meta(&mut *engine, &marker, now_ms)?;
            Ok(())
        })();
        if let Err(err) = init_res {
            let _ = engine.execute("ROLLBACK", &[]);
            return Err(err);
        }
        engine.execute("COMMIT", &[])?;
        drop(engine);

        ensure_private_file(&db_path)?;
        ensure_private_side_files(&spec.dir, &spec.db_file)?;
        let _ = touch_bell(&spec.dir, &spec.bell_file)?;
        exclude_from_backup(&spec.dir)?;
        marker.stage = FormatStage::Ready;
        marker.write_atomic(&spec.dir, &spec.marker_file)?;

        Ok(Self { spec, clock, fault })
    }

    pub fn open_existing(
        spec: StoreSpec,
        clock: Arc<dyn Clock>,
        verify_meta: impl Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
    ) -> Result<Self, StoreError> {
        let wait = LockWait::with_timeout(spec.lock_timeout);
        Self::open_existing_with_wait(spec, clock, &wait, verify_meta)
    }

    pub fn open_existing_with_wait(
        spec: StoreSpec,
        clock: Arc<dyn Clock>,
        wait: &LockWait,
        verify_meta: impl Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
    ) -> Result<Self, StoreError> {
        let deadline = Instant::now() + wait.timeout;
        Self::open_existing_until(spec, clock, wait, deadline, verify_meta)
    }

    pub fn open_existing_until(
        spec: StoreSpec,
        clock: Arc<dyn Clock>,
        wait: &LockWait,
        deadline: Instant,
        verify_meta: impl Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
    ) -> Result<Self, StoreError> {
        if spec.channel.trim().is_empty() || spec.channel.contains('\0') {
            return Err(StoreError::InvalidInput(
                "channel must be non-empty and contain no NUL".into(),
            ));
        }
        wait.check_cancelled()?;
        if Instant::now() >= deadline {
            return Err(StoreError::Busy("store lock wait timed out".into()));
        }
        let handle = Self {
            spec,
            clock,
            fault: None,
        };
        let _lock = handle.acquire_lock_until(wait, deadline)?;
        let (marker, db_path) = handle.validate_pre_open()?;
        let engine =
            handle.open_and_verify_with_wait(wait, deadline, &marker, &db_path, &verify_meta)?;
        drop(engine);
        ensure_private_file(&db_path)?;
        ensure_private_side_files(&handle.spec.dir, &handle.spec.db_file)?;
        Ok(handle)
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

    fn default_wait(&self) -> LockWait {
        LockWait::with_timeout(self.spec.lock_timeout)
    }

    fn acquire_lock_until(
        &self,
        wait: &LockWait,
        deadline: Instant,
    ) -> Result<StoreLock, StoreError> {
        StoreLock::acquire_until(&self.spec.dir, &self.spec.lock_file, wait, deadline)
    }

    fn open_and_verify_with_wait<V>(
        &self,
        wait: &LockWait,
        deadline: Instant,
        marker: &FormatMarker,
        db_path: &Path,
        verify_meta: &V,
    ) -> Result<Box<dyn SqlEngine>, StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
    {
        let max_attempts = self.spec.busy_retry_attempts.max(1);
        let mut last_busy: Option<String> = None;
        for attempt in 0..max_attempts {
            wait.check_cancelled()?;
            if attempt > 0 && Instant::now() >= deadline {
                return Err(StoreError::Busy(
                    last_busy.unwrap_or_else(|| "open deadline elapsed".into()),
                ));
            }
            let res = (|| -> Result<Box<dyn SqlEngine>, StoreError> {
                if let Some(ref f) = self.fault {
                    f(FaultPoint::DuringOpenBusy)?;
                }
                let mut engine =
                    open_engine(self.spec.engine, db_path, self.spec.rusqlite_secure_delete)?;
                if let Some(ref f) = self.fault {
                    f(FaultPoint::DuringVerifyTablesBusy)?;
                }
                self.verify_required_tables(&mut *engine)?;
                verify_meta(&mut *engine, marker)?;
                Ok(engine)
            })();
            match res {
                Ok(engine) => return Ok(engine),
                Err(StoreError::Busy(message)) => {
                    last_busy = Some(message);
                    if attempt + 1 < max_attempts {
                        let delay = Duration::from_millis((2 + (attempt as u64 % 11)).min(20));
                        if sleep_cancellable(delay, deadline, wait).is_err() {
                            wait.check_cancelled()?;
                            return Err(StoreError::Busy(
                                last_busy.unwrap_or_else(|| "open deadline elapsed".into()),
                            ));
                        }
                    }
                }
                Err(err) => return Err(err),
            }
        }
        Err(StoreError::Busy(
            last_busy.unwrap_or_else(|| "open busy retries exhausted".into()),
        ))
    }

    fn validate_pre_open(&self) -> Result<(FormatMarker, PathBuf), StoreError> {
        ensure_private_dir(&self.spec.dir)?;
        let marker = FormatMarker::read(&self.spec.dir, &self.spec.marker_file)?;
        if marker.stage != FormatStage::Ready {
            return Err(StoreError::IncompatibleFormat(format!(
                "store stage is {:?}, not ready",
                marker.stage
            )));
        }
        if marker.channel != self.spec.channel {
            return Err(StoreError::IncompatibleFormat(format!(
                "store channel mismatch: expected '{}', found '{}'",
                self.spec.channel, marker.channel
            )));
        }
        if marker.engine != self.spec.engine {
            return Err(StoreError::IncompatibleFormat(format!(
                "store engine mismatch: expected '{}', found '{}'",
                self.spec.engine.as_str(),
                marker.engine.as_str()
            )));
        }
        if marker.schema_version != self.spec.schema_version {
            return Err(StoreError::IncompatibleFormat(format!(
                "incompatible store schema version {}, expected {}",
                marker.schema_version, self.spec.schema_version
            )));
        }
        if marker.min_writer_version > self.spec.min_writer_version {
            return Err(StoreError::IncompatibleFormat(format!(
                "store requires writer version >= {}, current is {}",
                marker.min_writer_version, self.spec.min_writer_version
            )));
        }
        let db_path = self.spec.dir.join(&self.spec.db_file);
        let meta = match fs::symlink_metadata(&db_path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(StoreError::Corrupt(
                    "store database file missing while format marker is ready".into(),
                ));
            }
            Err(err) => {
                return Err(StoreError::Io(format!("inspect store database: {err}")));
            }
        };
        if meta.file_type().is_symlink() {
            return Err(StoreError::Forbidden(
                "store database file must not be a symlink".into(),
            ));
        }
        if !meta.file_type().is_file() || meta.len() == 0 {
            return Err(StoreError::Corrupt(
                "store database file is empty or invalid".into(),
            ));
        }
        ensure_private_file(&db_path)?;
        ensure_private_side_files(&self.spec.dir, &self.spec.db_file)?;
        Ok((marker, db_path))
    }

    fn verify_required_tables(&self, engine: &mut dyn SqlEngine) -> Result<(), StoreError> {
        verify_required_tables_in(&self.spec.required_tables, engine)
    }

    /// Acquires the store lock once for `wait`, validates pre-open state, captures
    /// a single clock snapshot `now_ms`, and passes a [`LockedStoreSession`] to `f`.
    pub fn with_lock_and_deadline<T, F>(&self, wait: &LockWait, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&mut LockedStoreSession<'_>) -> Result<T, StoreError>,
    {
        let deadline = Instant::now() + wait.timeout;
        let lock = self.acquire_lock_until(wait, deadline)?;
        let (marker, db_path) = self.validate_pre_open()?;
        let now_ms = self.clock.now_ms();
        let mut session = LockedStoreSession {
            handle: self,
            wait,
            deadline,
            now_ms,
            marker,
            db_path,
            _lock: lock,
        };
        f(&mut session)
    }

    /// Runs `op` inside a locked, rollback-journal transaction with bounded pre-commit
    /// `Busy` retries, per-request [`LockWait`] timeout/cancellation, and in-lock
    /// fresh-open reconciliation on uncertain commit outcomes.
    ///
    /// Both `op` and `reconcile` return `(value, should_notify_bell)`.
    /// Any error during reopen/verification/reconciliation after an uncertain commit
    /// preserves [`StoreError::OutcomeUnknown`].
    pub fn run_tx_reconcile_with_wait<T, V, F, R>(
        &self,
        wait: &LockWait,
        verify_meta: V,
        op: F,
        reconcile: R,
    ) -> Result<TxOutcome<T>, StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
        F: Fn(&mut dyn SqlEngine, i64) -> Result<(T, bool), StoreError>,
        R: FnOnce(&mut dyn SqlEngine) -> Result<Option<(T, bool)>, StoreError>,
    {
        let max_attempts = self.spec.busy_retry_attempts.max(1);
        let _ = max_attempts;
        let deadline = Instant::now() + wait.timeout;
        let _lock = self.acquire_lock_until(wait, deadline)?;
        let (marker, db_path) = self.validate_pre_open()?;
        self.run_tx_reconcile_locked(
            wait,
            deadline,
            None,
            &marker,
            &db_path,
            None,
            verify_meta,
            op,
            reconcile,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_tx_reconcile_locked<T, V, F, R>(
        &self,
        wait: &LockWait,
        deadline: Instant,
        fixed_now_ms: Option<i64>,
        marker: &FormatMarker,
        db_path: &Path,
        observer: Option<&CommitObserver<'_>>,
        verify_meta: V,
        op: F,
        reconcile: R,
    ) -> Result<TxOutcome<T>, StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
        F: Fn(&mut dyn SqlEngine, i64) -> Result<(T, bool), StoreError>,
        R: FnOnce(&mut dyn SqlEngine) -> Result<Option<(T, bool)>, StoreError>,
    {
        let max_attempts = self.spec.busy_retry_attempts.max(1);
        let mut committed: Option<(T, bool)> = None;
        let mut uncertain_reason: Option<String> = None;
        let mut last_busy: Option<String> = None;

        for attempt in 0..max_attempts {
            wait.check_cancelled()?;
            if Instant::now() >= deadline {
                break;
            }
            let mut engine =
                self.open_and_verify_with_wait(wait, deadline, marker, db_path, &verify_meta)?;

            wait.check_cancelled()?;
            if Instant::now() >= deadline {
                break;
            }
            let now_ms = fixed_now_ms.unwrap_or_else(|| self.clock.now_ms());
            match engine.execute("BEGIN", &[]) {
                Ok(()) => {}
                Err(StoreError::Busy(message)) => {
                    last_busy = Some(message);
                    drop(engine);
                    if attempt + 1 < max_attempts {
                        let delay = Duration::from_millis((2 + (attempt as u64 % 11)).min(20));
                        if sleep_cancellable(delay, deadline, wait).is_err() {
                            wait.check_cancelled()?;
                            break;
                        }
                    }
                    continue;
                }
                Err(err) => return Err(err),
            }

            let result = (|| -> Result<(T, bool), StoreError> {
                if let Some(ref f) = self.fault {
                    f(FaultPoint::PreCommitBusy)?;
                }
                let out = op(&mut *engine, now_ms)?;
                if let Some(ref f) = self.fault {
                    f(FaultPoint::MidTransactionBeforeCommit)?;
                }
                Ok(out)
            })();

            let pair = match result {
                Ok(v) => v,
                Err(StoreError::Busy(message)) => {
                    let _ = engine.execute("ROLLBACK", &[]);
                    drop(engine);
                    last_busy = Some(message);
                    if attempt + 1 < max_attempts {
                        let delay = Duration::from_millis((2 + (attempt as u64 % 11)).min(20));
                        if sleep_cancellable(delay, deadline, wait).is_err() {
                            wait.check_cancelled()?;
                            break;
                        }
                    }
                    continue;
                }
                Err(err) => {
                    let _ = engine.execute("ROLLBACK", &[]);
                    return Err(err);
                }
            };

            if let Some(ref f) = self.fault {
                if let Err(err) = f(FaultPoint::DuringCommitUnknownOutcome) {
                    let _ = engine.execute("ROLLBACK", &[]);
                    drop(engine);
                    uncertain_reason = Some(format!("commit outcome uncertain: {err}"));
                    break;
                }
            }

            let mut commit_ok = false;
            let mut commit_busy = None;
            let mut commit_cancelled = None;
            let mut begun_notified = false;
            for c_attempt in 0..max_attempts {
                if let Err(err) = wait.check_cancelled() {
                    commit_cancelled = Some(err);
                    break;
                }
                if !begun_notified {
                    if let Some(obs) = observer {
                        if !(obs.before_commit)() {
                            commit_cancelled =
                                Some(StoreError::Cancelled("caller gave up before commit".into()));
                            break;
                        }
                        begun_notified = true;
                    }
                }
                #[cfg(test)]
                fire_commit_barrier_hook();
                match engine.execute("COMMIT", &[]) {
                    Ok(()) => {
                        commit_ok = true;
                        break;
                    }
                    Err(StoreError::Busy(message)) => {
                        commit_busy = Some(message);
                        if Instant::now() >= deadline {
                            break;
                        }
                        let delay = Duration::from_millis((2 + c_attempt as u64 * 4).min(50));
                        if let Err(err) = sleep_cancellable(delay, deadline, wait) {
                            if matches!(err, StoreError::Cancelled(_)) {
                                commit_cancelled = Some(err);
                            }
                            break;
                        }
                    }
                    Err(err) => {
                        uncertain_reason =
                            Some(format!("commit failed without confirmed rollback: {err}"));
                        break;
                    }
                }
            }
            if uncertain_reason.is_some() {
                drop(engine);
                break;
            }
            if let Some(cancel_err) = commit_cancelled {
                match engine.execute("ROLLBACK", &[]) {
                    Ok(()) => {
                        drop(engine);
                        return Err(cancel_err);
                    }
                    Err(rb_err) => {
                        drop(engine);
                        uncertain_reason = Some(format!(
                            "commit cancelled without confirmed rollback: {rb_err}"
                        ));
                        break;
                    }
                }
            }
            if !commit_ok {
                match engine.execute("ROLLBACK", &[]) {
                    Ok(()) => {
                        drop(engine);
                        return Err(StoreError::Busy(
                            commit_busy.unwrap_or_else(|| "commit busy".into()),
                        ));
                    }
                    Err(rb_err) => {
                        drop(engine);
                        uncertain_reason =
                            Some(format!("commit busy without confirmed rollback: {rb_err}"));
                        break;
                    }
                }
            }
            drop(engine);

            if let Some(ref f) = self.fault {
                if let Err(err) = f(FaultPoint::AfterCommitBeforeReplyUnknownOutcome) {
                    uncertain_reason = Some(format!("reply interrupted after commit: {err}"));
                    break;
                }
            }

            committed = Some(pair);
            break;
        }

        let (value, should_notify) = if let Some(pair) = committed {
            pair
        } else if let Some(reason) = uncertain_reason {
            let reconciled = (|| -> Result<Option<(T, bool)>, StoreError> {
                if let Some(ref f) = self.fault {
                    f(FaultPoint::DuringReconcileReopen)?;
                }
                let (fresh_marker, fresh_path) = self.validate_pre_open()?;
                let mut fresh = open_engine(
                    self.spec.engine,
                    &fresh_path,
                    self.spec.rusqlite_secure_delete,
                )?;
                self.verify_required_tables(&mut *fresh)?;
                verify_meta(&mut *fresh, &fresh_marker)?;
                let out = reconcile(&mut *fresh)?;
                drop(fresh);
                Ok(out)
            })();
            match reconciled {
                Ok(Some(pair)) => pair,
                Ok(None) => return Err(StoreError::OutcomeUnknown(reason)),
                Err(rec_err) => {
                    return Err(StoreError::OutcomeUnknown(format!(
                        "{reason}; reconcile failed: {rec_err}"
                    )));
                }
            }
        } else {
            return Err(StoreError::Busy(
                last_busy.unwrap_or_else(|| "pre-commit busy retries exhausted".into()),
            ));
        };

        if let Some(obs) = observer {
            (obs.on_committed)();
        }

        let post_commit_res = (|| -> Result<(), StoreError> {
            if let Some(ref f) = self.fault {
                f(FaultPoint::PostCommitPermissionCheck)?;
            }
            ensure_private_file(db_path)?;
            ensure_private_side_files(&self.spec.dir, &self.spec.db_file)?;
            Ok(())
        })();
        if let Err(err) = post_commit_res {
            return Err(StoreError::post_commit(err));
        }

        let (bell_nonce, bell_error) = if should_notify {
            let res = (|| -> Result<u64, StoreError> {
                if let Some(ref f) = self.fault {
                    f(FaultPoint::PostCommitBeforeBell)?;
                }
                touch_bell(&self.spec.dir, &self.spec.bell_file)
            })();
            match res {
                Ok(n) => (Some(n), None),
                Err(err) => (None, Some(err.to_string())),
            }
        } else {
            (None, None)
        };

        Ok(TxOutcome {
            value,
            bell_nonce,
            bell_error,
        })
    }

    /// Runs `op` using the store's default lock timeout and no cancellation token.
    pub fn run_tx_reconcile<T, V, F, R>(
        &self,
        verify_meta: V,
        op: F,
        reconcile: R,
    ) -> Result<TxOutcome<T>, StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
        F: Fn(&mut dyn SqlEngine, i64) -> Result<(T, bool), StoreError>,
        R: FnOnce(&mut dyn SqlEngine) -> Result<Option<(T, bool)>, StoreError>,
    {
        self.run_tx_reconcile_with_wait(&self.default_wait(), verify_meta, op, reconcile)
    }

    pub fn probe_capabilities<V>(&self, verify_meta: V) -> Result<EngineCapabilities, StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
    {
        self.with_engine_checked(verify_meta, |engine| Ok(engine.probe_capabilities()))
    }

    pub fn vacuum<V>(&self, verify_meta: V) -> Result<(), StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
    {
        self.with_engine_checked(verify_meta, |engine| engine.vacuum())
    }

    pub fn with_engine_checked_with_wait<T, V, F>(
        &self,
        wait: &LockWait,
        verify_meta: V,
        op: F,
    ) -> Result<T, StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
        F: FnOnce(&mut dyn SqlEngine) -> Result<T, StoreError>,
    {
        let deadline = Instant::now() + wait.timeout;
        let _lock = self.acquire_lock_until(wait, deadline)?;
        let (marker, db_path) = self.validate_pre_open()?;
        let mut engine =
            self.open_and_verify_with_wait(wait, deadline, &marker, &db_path, &verify_meta)?;
        let out = op(&mut *engine)?;
        drop(engine);
        ensure_private_file(&db_path)?;
        ensure_private_side_files(&self.spec.dir, &self.spec.db_file)?;
        Ok(out)
    }

    pub fn with_engine_checked<T, V, F>(&self, verify_meta: V, op: F) -> Result<T, StoreError>
    where
        V: Fn(&mut dyn SqlEngine, &FormatMarker) -> Result<(), StoreError>,
        F: FnOnce(&mut dyn SqlEngine) -> Result<T, StoreError>,
    {
        self.with_engine_checked_with_wait(&self.default_wait(), verify_meta, op)
    }
}

fn verify_required_tables_in(
    required_tables: &[String],
    engine: &mut dyn SqlEngine,
) -> Result<(), StoreError> {
    let rows = engine.query("SELECT name FROM sqlite_schema WHERE type = 'table'", &[])?;
    let present: BTreeSet<String> = rows
        .iter()
        .filter_map(|r| r.first().and_then(SqlValue::as_text).map(str::to_owned))
        .collect();
    for required in required_tables {
        if !present.contains(required) {
            return Err(StoreError::IncompatibleFormat(format!(
                "required store table '{required}' missing"
            )));
        }
    }
    Ok(())
}

fn sleep_cancellable(
    delay: Duration,
    deadline: Instant,
    wait: &LockWait,
) -> Result<(), StoreError> {
    let target = (Instant::now() + delay).min(deadline);
    loop {
        wait.check_cancelled()?;
        let now = Instant::now();
        if now >= deadline {
            return Err(StoreError::Busy("store deadline elapsed".into()));
        }
        if now >= target {
            return Ok(());
        }
        let slice = (target - now).min(Duration::from_millis(10));
        std::thread::sleep(slice);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let base = std::env::temp_dir();
            for _ in 0..1000 {
                let n = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
                let dir = base.join(format!("ls-hdl-{label}-{}-{n}", std::process::id()));
                match fs::create_dir(&dir) {
                    Ok(()) => {
                        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                            .expect("chmod 0700 temp dir");
                        return Self(dir);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(err) => panic!("atomic create_dir failed for {}: {err}", dir.display()),
                }
            }
            panic!("exhausted unique temp dir attempts for {label}");
        }

        fn sub_private(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir(&path).expect("mkdir private sub");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod 0700 sub");
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Ok(meta) = fs::symlink_metadata(&self.0) {
                if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                    let _ = fs::remove_dir_all(&self.0);
                }
            }
        }
    }

    const TEST_SCHEMA: &[&str] = &[
        "CREATE TABLE IF NOT EXISTS maint_log (id INTEGER PRIMARY KEY AUTOINCREMENT, tag TEXT NOT NULL)",
        "CREATE TABLE IF NOT EXISTS op_log (id INTEGER PRIMARY KEY AUTOINCREMENT, tag TEXT NOT NULL)",
    ];

    fn test_spec(dir: PathBuf, engine: EngineKind) -> StoreSpec {
        StoreSpec {
            dir,
            db_file: "store.sqlite3".into(),
            lock_file: "store.lock".into(),
            marker_file: "format.json".into(),
            bell_file: "bell".into(),
            channel: "locked-deadline-test".into(),
            engine,
            schema_version: 1,
            min_writer_version: 1,
            required_tables: vec!["maint_log".into(), "op_log".into()],
            rusqlite_secure_delete: true,
            busy_retry_attempts: 4,
            lock_timeout: Duration::from_secs(5),
        }
    }

    fn noop_verify(_engine: &mut dyn SqlEngine, _marker: &FormatMarker) -> Result<(), StoreError> {
        Ok(())
    }

    fn table_count(handle: &StoreHandle, table: &str) -> i64 {
        let rows = handle
            .with_engine_checked(noop_verify, |engine| {
                engine.query(&format!("SELECT COUNT(*) FROM {table}"), &[])
            })
            .expect("count rows");
        rows.first()
            .and_then(|r| r.first())
            .and_then(SqlValue::as_i64)
            .unwrap_or(0)
    }

    #[test]
    fn expired_session_deadline_after_maintenance_blocks_follow_up_op_and_inspect() {
        let temp = TempDir::new("deadline");
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_767_000_000_000));

        for engine in [EngineKind::Rsqlite, EngineKind::Rusqlite] {
            // 1. Expired deadline case: maintenance commits, then deadline elapses before op.
            let dir_exp = temp.sub_private(&format!("{}-exp", engine.as_str()));
            let handle_exp = StoreHandle::init_new(
                test_spec(dir_exp.clone(), engine),
                clock.clone(),
                TEST_SCHEMA,
                |_, _, _| Ok(()),
                None,
            )
            .expect("init expired store");

            let op_calls = AtomicUsize::new(0);
            let inspect_calls = AtomicUsize::new(0);
            let wait = LockWait::with_timeout(Duration::from_secs(5));

            let (op_res, inspect_res) = handle_exp
                .with_lock_and_deadline(&wait, |session| {
                    // First step: maintenance commits durably.
                    session.run_tx_reconcile(
                        noop_verify,
                        |engine, _| {
                            engine.execute(
                                "INSERT INTO maint_log (tag) VALUES ('expired-cleaned')",
                                &[],
                            )?;
                            Ok(((), false))
                        },
                        |_| Ok(None),
                    )?;

                    // Deterministically push the session deadline into the past (no sleep).
                    session.deadline = Instant::now() - Duration::from_secs(1);

                    let op_res = session.run_tx_reconcile(
                        noop_verify,
                        |engine, _| {
                            op_calls.fetch_add(1, Ordering::SeqCst);
                            engine.execute(
                                "INSERT INTO op_log (tag) VALUES ('should-not-run')",
                                &[],
                            )?;
                            Ok(((), false))
                        },
                        |_| Ok(None),
                    );
                    let inspect_res = session.inspect(noop_verify, |_engine| {
                        inspect_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    });
                    Ok((op_res, inspect_res))
                })
                .expect("outer session");

            assert!(
                matches!(op_res, Err(StoreError::Busy(_))),
                "{engine:?}: follow-up run_tx_reconcile past deadline must fail Busy, got {op_res:?}"
            );
            assert_eq!(
                op_calls.load(Ordering::SeqCst),
                0,
                "{engine:?}: follow-up op closure must not run after deadline expired"
            );
            assert!(
                matches!(inspect_res, Err(StoreError::Busy(_))),
                "{engine:?}: follow-up inspect past deadline must fail Busy, got {inspect_res:?}"
            );
            assert_eq!(
                inspect_calls.load(Ordering::SeqCst),
                0,
                "{engine:?}: follow-up inspect closure must not run after deadline expired"
            );

            // Reopen confirms maintenance survived and op never wrote.
            let reopened =
                StoreHandle::open_existing(test_spec(dir_exp, engine), clock.clone(), noop_verify)
                    .expect("reopen expired store");
            assert_eq!(
                table_count(&reopened, "maint_log"),
                1,
                "{engine:?}: maintenance row must stay committed"
            );
            assert_eq!(
                table_count(&reopened, "op_log"),
                0,
                "{engine:?}: op row must not be written after deadline expired"
            );

            // 2. Positive control: unexpired deadline executes both op and inspect cleanly.
            let dir_ok = temp.sub_private(&format!("{}-ok", engine.as_str()));
            let handle_ok = StoreHandle::init_new(
                test_spec(dir_ok.clone(), engine),
                clock.clone(),
                TEST_SCHEMA,
                |_, _, _| Ok(()),
                None,
            )
            .expect("init control store");

            let ok_op_calls = AtomicUsize::new(0);
            let ok_inspect_calls = AtomicUsize::new(0);
            handle_ok
                .with_lock_and_deadline(&wait, |session| {
                    session.run_tx_reconcile(
                        noop_verify,
                        |engine, _| {
                            engine.execute(
                                "INSERT INTO maint_log (tag) VALUES ('expired-cleaned')",
                                &[],
                            )?;
                            Ok(((), false))
                        },
                        |_| Ok(None),
                    )?;
                    session.deadline = Instant::now() + Duration::from_secs(5);
                    session.run_tx_reconcile(
                        noop_verify,
                        |engine, _| {
                            ok_op_calls.fetch_add(1, Ordering::SeqCst);
                            engine.execute("INSERT INTO op_log (tag) VALUES ('committed')", &[])?;
                            Ok(((), false))
                        },
                        |_| Ok(None),
                    )?;
                    session.inspect(noop_verify, |_engine| {
                        ok_inspect_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    })?;
                    Ok(())
                })
                .expect("control session succeeds");

            assert_eq!(ok_op_calls.load(Ordering::SeqCst), 1);
            assert_eq!(ok_inspect_calls.load(Ordering::SeqCst), 1);
            let reopened_ok =
                StoreHandle::open_existing(test_spec(dir_ok, engine), clock.clone(), noop_verify)
                    .expect("reopen control store");
            assert_eq!(table_count(&reopened_ok, "maint_log"), 1);
            assert_eq!(table_count(&reopened_ok, "op_log"), 1);
        }
    }
}
