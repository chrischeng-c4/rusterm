//! Authoritative mailbox store operations layered over `crate::local_store`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use crate::local_store::{
    self, CancelFlag, Clock, EngineCapabilities, FormatMarker as SharedFormatMarker, LockWait,
    SqlEngine, SqlValue, StoreError, StoreHandle, StoreSpec,
};

use super::foundation::{
    adapt_fault_hook, random_id, read_scope_digest, request_fingerprint, FaultHook, BELL_FILE,
    DB_FILE, FORMAT_FILE, LOCK_FILE,
};
use super::types::{
    AddressInfo, BodyStatus, CallerIdentity, CallerKind, LetterState, LetterSummary, LetterView,
    MailboxConfig, MailboxError, MailboxLimits, OpKind, ReadBatchResult, ReplyResult,
    RetentionPolicy, RouteInfo, RouteState, SendResult, StatusResult, WithdrawResult,
    CURRENT_SCHEMA_VERSION, CURRENT_WRITER_VERSION,
};

const REQUIRED_TABLES: &[&str] = &[
    "mail_meta",
    "mail_profiles",
    "mail_routes",
    "mail_messages",
    "mail_bodies",
    "mail_send_keys",
    "mail_read_batches",
];

const SCHEMA_STATEMENTS: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS mail_meta (
        id INTEGER PRIMARY KEY,
        channel TEXT NOT NULL,
        engine TEXT NOT NULL,
        db_id TEXT NOT NULL,
        schema_version INTEGER NOT NULL,
        min_writer_version INTEGER NOT NULL,
        created_at_ms INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS mail_profiles (
        profile_id TEXT PRIMARY KEY,
        active INTEGER NOT NULL,
        rev INTEGER NOT NULL,
        updated_at_ms INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS mail_routes (
        tab_id TEXT PRIMARY KEY,
        profile_id TEXT NOT NULL,
        workspace TEXT NOT NULL,
        name TEXT NOT NULL,
        numeric_session_id INTEGER,
        state TEXT NOT NULL,
        rev INTEGER NOT NULL,
        updated_at_ms INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS mail_messages (
        seq INTEGER PRIMARY KEY AUTOINCREMENT,
        message_id TEXT NOT NULL UNIQUE,
        thread_id TEXT NOT NULL,
        reply_to_id TEXT,
        profile_id TEXT NOT NULL,
        from_tab_id TEXT NOT NULL,
        to_tab_id TEXT NOT NULL,
        from_name_snapshot TEXT NOT NULL,
        to_name_snapshot TEXT NOT NULL,
        wants_answer INTEGER NOT NULL,
        state TEXT NOT NULL,
        created_at_ms INTEGER NOT NULL,
        read_at_ms INTEGER,
        withdrawn_at_ms INTEGER,
        expired_at_ms INTEGER,
        body_purged_at_ms INTEGER,
        metadata_expires_at_ms INTEGER
    )",
    "CREATE TABLE IF NOT EXISTS mail_bodies (
        message_id TEXT PRIMARY KEY,
        body_utf8 TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS mail_send_keys (
        from_tab_id TEXT NOT NULL,
        op_kind TEXT NOT NULL,
        idempotency_key TEXT NOT NULL,
        profile_id TEXT NOT NULL,
        target_raw TEXT NOT NULL,
        resolved_to_tab_id TEXT NOT NULL,
        reply_to_id TEXT,
        wants_answer INTEGER NOT NULL,
        message_id TEXT NOT NULL,
        request_fingerprint TEXT,
        created_at_ms INTEGER NOT NULL,
        expires_at_ms INTEGER,
        PRIMARY KEY (from_tab_id, op_kind, idempotency_key)
    )",
    "CREATE TABLE IF NOT EXISTS mail_read_batches (
        reader_tab_id TEXT NOT NULL,
        read_key TEXT NOT NULL,
        profile_id TEXT NOT NULL,
        scope_digest TEXT NOT NULL,
        request_limit INTEGER NOT NULL,
        ordered_message_ids_json TEXT NOT NULL,
        created_at_ms INTEGER NOT NULL,
        expires_at_ms INTEGER NOT NULL,
        PRIMARY KEY (reader_tab_id, read_key)
    )",
    "CREATE INDEX IF NOT EXISTS idx_messages_to_state_seq ON mail_messages (to_tab_id, state, seq)",
    "CREATE INDEX IF NOT EXISTS idx_messages_thread_seq ON mail_messages (thread_id, seq)",
    "CREATE INDEX IF NOT EXISTS idx_messages_sender_time ON mail_messages (profile_id, from_tab_id, created_at_ms)",
    "CREATE INDEX IF NOT EXISTS idx_routes_profile_name ON mail_routes (profile_id, name)",
];

fn store_spec(config: &MailboxConfig) -> StoreSpec {
    StoreSpec {
        dir: config.dir.clone(),
        db_file: DB_FILE.into(),
        lock_file: LOCK_FILE.into(),
        marker_file: FORMAT_FILE.into(),
        bell_file: BELL_FILE.into(),
        channel: config.channel.clone(),
        engine: config.engine,
        schema_version: CURRENT_SCHEMA_VERSION,
        min_writer_version: CURRENT_WRITER_VERSION,
        required_tables: REQUIRED_TABLES.iter().map(|s| (*s).to_owned()).collect(),
        rusqlite_secure_delete: config.rusqlite_secure_delete,
        busy_retry_attempts: config.busy_retry_attempts,
        lock_timeout: config.lock_timeout,
    }
}

fn init_mail_meta(
    engine: &mut dyn SqlEngine,
    marker: &SharedFormatMarker,
    now_ms: i64,
) -> Result<(), StoreError> {
    engine.execute(
        "INSERT INTO mail_meta (id, channel, engine, db_id, schema_version, min_writer_version, created_at_ms)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)",
        &[
            SqlValue::Text(marker.channel.clone()),
            SqlValue::Text(marker.engine.as_str().into()),
            SqlValue::Text(marker.db_id.clone()),
            SqlValue::Integer(marker.schema_version as i64),
            SqlValue::Integer(marker.min_writer_version as i64),
            SqlValue::Integer(now_ms),
        ],
    )
}

fn verify_mail_meta(
    engine: &mut dyn SqlEngine,
    marker: &SharedFormatMarker,
) -> Result<(), StoreError> {
    let rows = engine.query(
        "SELECT channel, engine, db_id, schema_version, min_writer_version FROM mail_meta WHERE id = 1",
        &[],
    )?;
    let Some(row) = rows.first() else {
        return Err(StoreError::Corrupt("mail_meta row missing".into()));
    };
    let channel = req_text_s(row, 0, "mail_meta")?;
    let eng = req_text_s(row, 1, "mail_meta")?;
    let db_id = req_text_s(row, 2, "mail_meta")?;
    let schema_v = req_i64_s(row, 3, "mail_meta")?;
    let min_v = req_i64_s(row, 4, "mail_meta")?;
    if schema_v != CURRENT_SCHEMA_VERSION as i64 || min_v > CURRENT_WRITER_VERSION as i64 {
        return Err(StoreError::IncompatibleFormat(format!(
            "incompatible mail_meta versions (schema={schema_v}, min_writer={min_v})"
        )));
    }
    if channel != marker.channel
        || eng != marker.engine.as_str()
        || db_id != marker.db_id
        || schema_v != marker.schema_version as i64
        || min_v != marker.min_writer_version as i64
    {
        return Err(StoreError::Corrupt(
            "mail_meta disagrees with format marker".into(),
        ));
    }
    Ok(())
}

fn req_text_s(row: &[SqlValue], idx: usize, ctx: &str) -> Result<String, StoreError> {
    row.get(idx)
        .and_then(SqlValue::as_text)
        .map(str::to_owned)
        .ok_or_else(|| StoreError::Corrupt(format!("missing text column {idx} in {ctx}")))
}

fn req_i64_s(row: &[SqlValue], idx: usize, ctx: &str) -> Result<i64, StoreError> {
    row.get(idx)
        .and_then(SqlValue::as_i64)
        .ok_or_else(|| StoreError::Corrupt(format!("missing integer column {idx} in {ctx}")))
}

fn opt_text(v: &SqlValue) -> Option<String> {
    match v {
        SqlValue::Text(s) => Some(s.clone()),
        _ => None,
    }
}

fn opt_i64(v: &SqlValue) -> Option<i64> {
    match v {
        SqlValue::Integer(n) => Some(*n),
        _ => None,
    }
}

fn req_text(row: &[SqlValue], idx: usize, ctx: &str) -> Result<String, MailboxError> {
    req_text_s(row, idx, ctx).map_err(Into::into)
}

fn req_i64(row: &[SqlValue], idx: usize, ctx: &str) -> Result<i64, MailboxError> {
    req_i64_s(row, idx, ctx).map_err(Into::into)
}

fn validate_non_empty(label: &str, value: &str) -> Result<(), MailboxError> {
    if value.trim().is_empty() || value.contains('\0') {
        return Err(MailboxError::InvalidInput {
            message: format!("{label} must be non-empty and contain no NUL"),
        });
    }
    Ok(())
}

fn looks_like_uuid(raw: &str) -> bool {
    raw.len() == 36
        && raw.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

fn normalize_tab_id(raw: &str) -> String {
    if looks_like_uuid(raw) {
        raw.to_ascii_lowercase()
    } else {
        raw.to_owned()
    }
}

struct SendKeyExpect<'a> {
    profile_id: &'a str,
    from_tab_id: &'a str,
    op_kind: OpKind,
    key: &'a str,
    target_raw: &'a str,
    reply_to_id: Option<&'a str>,
    wants_answer: bool,
    fingerprint: &'a str,
}

pub type CallerCheck<'a> = dyn Fn(&CallerIdentity) -> Result<(), MailboxError> + 'a;
pub type RecipientCheck<'a> = dyn Fn() -> Result<Option<String>, MailboxError> + 'a;
pub type RecipientClosedFn<'a> = dyn Fn(&str, &str) -> Option<bool> + 'a;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LifecycleRoute {
    pub profile_id: String,
    pub tab_id: String,
    pub workspace: String,
    pub name: String,
    pub numeric_session_id: Option<i64>,
    pub open: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct RequestCtx<'a> {
    wait: &'a LockWait,
    reverify: Option<&'a CallerCheck<'a>>,
    target_check: Option<&'a RecipientCheck<'a>>,
    recipient_closed: Option<&'a RecipientClosedFn<'a>>,
    commit_observer: Option<&'a local_store::handle::CommitObserver<'a>>,
}

pub struct ScopedMailboxStore<'a> {
    store: &'a MailboxStore,
    wait: LockWait,
    reverify: Option<&'a CallerCheck<'a>>,
    target_check: Option<&'a RecipientCheck<'a>>,
    recipient_closed: Option<&'a RecipientClosedFn<'a>>,
    commit_observer: Option<&'a local_store::handle::CommitObserver<'a>>,
}

impl<'a> ScopedMailboxStore<'a> {
    pub fn with_caller_check(mut self, check: &'a CallerCheck<'a>) -> Self {
        self.reverify = Some(check);
        self
    }

    pub fn with_target_check(mut self, check: &'a RecipientCheck<'a>) -> Self {
        self.target_check = Some(check);
        self
    }

    pub fn with_recipient_closed(mut self, check: &'a RecipientClosedFn<'a>) -> Self {
        self.recipient_closed = Some(check);
        self
    }

    pub fn with_commit_observer(
        mut self,
        observer: &'a local_store::handle::CommitObserver<'a>,
    ) -> Self {
        self.commit_observer = Some(observer);
        self
    }

    pub fn send(
        &self,
        caller: &CallerIdentity,
        to: &str,
        body_utf8: &str,
        wants_answer: bool,
        key: Option<&str>,
    ) -> Result<SendResult, MailboxError> {
        let ctx = RequestCtx {
            wait: &self.wait,
            reverify: self.reverify,
            target_check: self.target_check,
            recipient_closed: self.recipient_closed,
            commit_observer: self.commit_observer,
        };
        self.store
            .send_with_wait(ctx, caller, to, body_utf8, wants_answer, key)
    }

    pub fn reply(
        &self,
        caller: &CallerIdentity,
        reply_to_id: &str,
        body_utf8: &str,
        wants_answer: bool,
        key: Option<&str>,
    ) -> Result<ReplyResult, MailboxError> {
        let ctx = RequestCtx {
            wait: &self.wait,
            reverify: self.reverify,
            target_check: self.target_check,
            recipient_closed: self.recipient_closed,
            commit_observer: self.commit_observer,
        };
        self.store
            .reply_with_wait(ctx, caller, reply_to_id, body_utf8, wants_answer, key)
    }

    pub fn status(
        &self,
        caller: &CallerIdentity,
        message_id: &str,
    ) -> Result<StatusResult, MailboxError> {
        self.store
            .status_with_wait(&self.wait, self.reverify, caller, message_id)
    }

    pub fn withdraw(
        &self,
        caller: &CallerIdentity,
        message_id: &str,
    ) -> Result<WithdrawResult, MailboxError> {
        self.store.withdraw_with_wait(
            &self.wait,
            self.reverify,
            self.commit_observer,
            caller,
            message_id,
        )
    }

    pub fn list(
        &self,
        caller: &CallerIdentity,
        sent: bool,
        limit: Option<usize>,
    ) -> Result<Vec<LetterSummary>, MailboxError> {
        self.store
            .list_with_wait(&self.wait, self.reverify, caller, sent, limit)
    }

    pub fn list_with_bell(
        &self,
        caller: &CallerIdentity,
        sent: bool,
        limit: Option<usize>,
    ) -> Result<(Vec<LetterSummary>, Option<String>), MailboxError> {
        self.store
            .list_with_wait_and_bell(&self.wait, self.reverify, caller, sent, limit)
    }

    pub fn read(
        &self,
        caller: &CallerIdentity,
        limit: Option<usize>,
        key: Option<&str>,
    ) -> Result<ReadBatchResult, MailboxError> {
        self.store.read_with_wait(
            &self.wait,
            self.reverify,
            self.commit_observer,
            caller,
            limit,
            key,
        )
    }

    pub fn reopen(
        &self,
        caller: &CallerIdentity,
        message_id: &str,
    ) -> Result<LetterView, MailboxError> {
        self.store
            .reopen_with_wait(&self.wait, self.reverify, caller, message_id)
    }

    pub fn addresses(&self, caller: &CallerIdentity) -> Result<Vec<AddressInfo>, MailboxError> {
        self.store
            .addresses_with_wait(&self.wait, self.reverify, caller)
    }
}

pub struct MailboxStore {
    config: MailboxConfig,
    handle: StoreHandle,
    last_bell_error: Arc<Mutex<Option<String>>>,
}

impl MailboxStore {
    pub fn init_new(config: MailboxConfig, clock: Arc<dyn Clock>) -> Result<Self, MailboxError> {
        let wait = LockWait::with_timeout(config.lock_timeout);
        let deadline = std::time::Instant::now() + wait.timeout;
        Self::init_new_inner(config, clock, &wait, deadline, None)
    }

    pub fn init_new_with_wait(
        config: MailboxConfig,
        clock: Arc<dyn Clock>,
        wait: &LockWait,
    ) -> Result<Self, MailboxError> {
        let deadline = std::time::Instant::now() + wait.timeout;
        Self::init_new_until(config, clock, wait, deadline)
    }

    pub fn init_new_until(
        config: MailboxConfig,
        clock: Arc<dyn Clock>,
        wait: &LockWait,
        deadline: std::time::Instant,
    ) -> Result<Self, MailboxError> {
        Self::init_new_inner(config, clock, wait, deadline, None)
    }

    pub fn init_new_with_fault(
        config: MailboxConfig,
        clock: Arc<dyn Clock>,
        fault: FaultHook,
    ) -> Result<Self, MailboxError> {
        let wait = LockWait::with_timeout(config.lock_timeout);
        let deadline = std::time::Instant::now() + wait.timeout;
        Self::init_new_inner(
            config,
            clock,
            &wait,
            deadline,
            Some(adapt_fault_hook(fault)),
        )
    }

    fn init_new_inner(
        config: MailboxConfig,
        clock: Arc<dyn Clock>,
        wait: &LockWait,
        deadline: std::time::Instant,
        fault: Option<local_store::FaultHook>,
    ) -> Result<Self, MailboxError> {
        let spec = store_spec(&config);
        let handle = StoreHandle::init_new_until(
            spec,
            clock,
            wait,
            deadline,
            SCHEMA_STATEMENTS,
            init_mail_meta,
            fault,
        )?;
        Ok(Self {
            config,
            handle,
            last_bell_error: Arc::new(Mutex::new(None)),
        })
    }

    pub fn open_existing(
        config: MailboxConfig,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, MailboxError> {
        let spec = store_spec(&config);
        let handle = StoreHandle::open_existing(spec, clock, verify_mail_meta)?;
        Ok(Self {
            config,
            handle,
            last_bell_error: Arc::new(Mutex::new(None)),
        })
    }

    pub fn open_existing_with_wait(
        config: MailboxConfig,
        clock: Arc<dyn Clock>,
        wait: &LockWait,
    ) -> Result<Self, MailboxError> {
        let deadline = std::time::Instant::now() + wait.timeout;
        Self::open_existing_until(config, clock, wait, deadline)
    }

    pub fn open_existing_until(
        config: MailboxConfig,
        clock: Arc<dyn Clock>,
        wait: &LockWait,
        deadline: std::time::Instant,
    ) -> Result<Self, MailboxError> {
        let spec = store_spec(&config);
        let handle =
            StoreHandle::open_existing_until(spec, clock, wait, deadline, verify_mail_meta)?;
        Ok(Self {
            config,
            handle,
            last_bell_error: Arc::new(Mutex::new(None)),
        })
    }

    pub fn with_fault_hook(mut self, hook: FaultHook) -> Self {
        self.handle = self.handle.with_fault(adapt_fault_hook(hook));
        self
    }

    pub fn with_request_cancel(&self, cancel: CancelFlag) -> ScopedMailboxStore<'_> {
        ScopedMailboxStore {
            store: self,
            wait: LockWait::with_timeout(self.config.lock_timeout).with_cancel(cancel),
            reverify: None,
            target_check: None,
            recipient_closed: None,
            commit_observer: None,
        }
    }

    pub fn with_request_wait(&self, wait: LockWait) -> ScopedMailboxStore<'_> {
        ScopedMailboxStore {
            store: self,
            wait,
            reverify: None,
            target_check: None,
            recipient_closed: None,
            commit_observer: None,
        }
    }

    fn default_wait(&self) -> LockWait {
        LockWait::with_timeout(self.config.lock_timeout)
    }

    pub fn last_bell_error(&self) -> Option<String> {
        self.last_bell_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn record_bell_error(&self, err: Option<&String>) {
        *self
            .last_bell_error
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = err.cloned();
    }

    pub fn config(&self) -> &MailboxConfig {
        &self.config
    }

    fn run_tx<T, F>(
        &self,
        op_notify: impl Fn(&T) -> bool + Sync,
        op: F,
    ) -> Result<(T, Option<String>), MailboxError>
    where
        F: Fn(&mut dyn SqlEngine, i64) -> Result<T, MailboxError>,
    {
        self.run_tx_reconcile_with_wait(&self.default_wait(), None, None, op_notify, op, |_| {
            Ok(None)
        })
    }

    fn run_tx_with_wait<T, F>(
        &self,
        wait: &LockWait,
        reverify: Option<&CallerCheck<'_>>,
        caller: &CallerIdentity,
        op_notify: impl Fn(&T) -> bool + Sync,
        op: F,
    ) -> Result<(T, Option<String>), MailboxError>
    where
        F: Fn(&mut dyn SqlEngine, i64) -> Result<T, MailboxError>,
    {
        self.run_tx_reconcile_with_wait(wait, reverify, Some(caller), op_notify, op, |_| Ok(None))
    }

    fn run_tx_reconcile_with_wait<T, F, R>(
        &self,
        wait: &LockWait,
        reverify: Option<&CallerCheck<'_>>,
        retention_caller: Option<&CallerIdentity>,
        op_notify: impl Fn(&T) -> bool + Sync,
        op: F,
        reconcile: R,
    ) -> Result<(T, Option<String>), MailboxError>
    where
        F: Fn(&mut dyn SqlEngine, i64) -> Result<T, MailboxError>,
        R: FnOnce(&mut dyn SqlEngine) -> Result<Option<T>, MailboxError>,
    {
        self.run_tx_reconcile_observed(
            wait,
            reverify,
            retention_caller,
            None,
            op_notify,
            op,
            reconcile,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_tx_reconcile_observed<T, F, R>(
        &self,
        wait: &LockWait,
        reverify: Option<&CallerCheck<'_>>,
        retention_caller: Option<&CallerIdentity>,
        commit_observer: Option<&local_store::handle::CommitObserver<'_>>,
        op_notify: impl Fn(&T) -> bool + Sync,
        op: F,
        reconcile: R,
    ) -> Result<(T, Option<String>), MailboxError>
    where
        F: Fn(&mut dyn SqlEngine, i64) -> Result<T, MailboxError>,
        R: FnOnce(&mut dyn SqlEngine) -> Result<Option<T>, MailboxError>,
    {
        // Acquire the store lock, request deadline, and clock snapshot once so the
        // maintenance transaction and the requested operation share them without
        // re-locking. Maintenance failures (`PostCommit`, `OutcomeUnknown`) are never
        // reported as `Done` or `Unknown` for an operation that did not run.
        let mail_err: Mutex<Option<MailboxError>> = Mutex::new(None);
        let outcome = self.handle.with_lock_and_deadline(wait, |session| {
            let mut maint_bell: Option<String> = None;
            let mut maint_abort: Option<MailboxError> = None;

            if let Some(caller) = retention_caller {
                let pending = session.inspect(verify_mail_meta, |engine| {
                    has_pending_retention(
                        engine,
                        session.now_ms(),
                        &self.config.retention,
                        Some(&caller.profile_id),
                    )
                })?;
                if pending {
                    let m_mail_err: Mutex<Option<MailboxError>> = Mutex::new(None);
                    let m_res = session.run_tx_reconcile(
                        verify_mail_meta,
                        |engine, now_ms| {
                            *m_mail_err.lock().unwrap_or_else(|p| p.into_inner()) = None;
                            if let Some(check) = reverify {
                                if let Err(err) = check(caller) {
                                    return Err(map_and_stash_lossy(&m_mail_err, err));
                                }
                            }
                            if let Err(err) = self.verify_caller(engine, caller, true) {
                                return Err(map_and_stash_lossy(&m_mail_err, err));
                            }
                            let changed = enforce_retention(
                                engine,
                                now_ms,
                                &self.config.retention,
                                Some(&caller.profile_id),
                            )?;
                            Ok((changed, changed))
                        },
                        |_| Ok(None),
                    );
                    match m_res {
                        Ok(mtx) => {
                            maint_bell = mtx.bell_error;
                        }
                        Err(StoreError::PostCommit { cause }) => {
                            maint_abort = Some(MailboxError::Io {
                                message: format!(
                                    "maintenance post-commit failed before operation: {cause}"
                                ),
                            });
                        }
                        Err(StoreError::OutcomeUnknown(reason)) => {
                            maint_abort = Some(MailboxError::Io {
                                message: format!(
                                    "maintenance outcome unknown before operation: {reason}"
                                ),
                            });
                        }
                        Err(store_err) => {
                            if matches!(store_err, StoreError::Conflict(_)) {
                                if let Some(merr) =
                                    m_mail_err.into_inner().unwrap_or_else(|p| p.into_inner())
                                {
                                    return Err(map_and_stash_lossy(&mail_err, merr));
                                }
                            }
                            return Err(store_err);
                        }
                    }
                }
            }

            if let Some(err) = maint_abort {
                return Ok((Err(err), maint_bell));
            }

            let profile_scope = retention_caller.map(|c| c.profile_id.as_str());
            let op_res = session.run_tx_reconcile_with_observer(
                verify_mail_meta,
                commit_observer,
                |engine, now_ms| {
                    *mail_err.lock().unwrap_or_else(|p| p.into_inner()) = None;
                    if let (Some(check), Some(caller)) = (reverify, retention_caller) {
                        if let Err(err) = check(caller) {
                            return Err(map_and_stash_lossy(&mail_err, err));
                        }
                    }
                    let retention_changed =
                        enforce_retention(engine, now_ms, &self.config.retention, profile_scope)?;
                    match op(engine, now_ms) {
                        Ok(v) => {
                            let notify = op_notify(&v) || retention_changed;
                            Ok((v, notify))
                        }
                        Err(err) => Err(map_and_stash_lossy(&mail_err, err)),
                    }
                },
                |engine| {
                    *mail_err.lock().unwrap_or_else(|p| p.into_inner()) = None;
                    match reconcile(engine) {
                        Ok(Some(v)) => {
                            let notify = op_notify(&v);
                            Ok(Some((v, notify)))
                        }
                        Ok(None) => Ok(None),
                        Err(err) => Err(map_and_stash_lossy(&mail_err, err)),
                    }
                },
            );
            Ok((op_res.map_err(Into::into), maint_bell))
        });

        match outcome {
            Ok((Ok(tx), maint_bell)) => {
                let bell = tx.bell_error.or(maint_bell);
                self.record_bell_error(bell.as_ref());
                Ok((tx.value, bell))
            }
            Ok((Err(op_err), maint_bell)) => {
                if maint_bell.is_some() {
                    self.record_bell_error(maint_bell.as_ref());
                }
                if let Some(merr) = mail_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
                    if matches!(op_err, MailboxError::Conflict { .. }) {
                        return Err(merr);
                    }
                }
                Err(op_err)
            }
            Err(store_err) => {
                if matches!(store_err, StoreError::Conflict(_)) {
                    if let Some(merr) = mail_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
                        return Err(merr);
                    }
                }
                Err(store_err.into())
            }
        }
    }

    pub fn probe_capabilities(&self) -> Result<EngineCapabilities, MailboxError> {
        self.handle
            .probe_capabilities(verify_mail_meta)
            .map_err(Into::into)
    }

    pub fn vacuum(&self) -> Result<(), MailboxError> {
        self.handle.vacuum(verify_mail_meta).map_err(Into::into)
    }

    fn verify_caller(
        &self,
        engine: &mut dyn SqlEngine,
        caller: &CallerIdentity,
        require_open: bool,
    ) -> Result<RouteInfo, MailboxError> {
        if caller.channel != self.config.channel {
            return Err(MailboxError::Forbidden {
                message: "caller channel does not match mailbox channel".into(),
            });
        }
        match caller.kind {
            CallerKind::Tab => {}
            CallerKind::TemporaryTty => {
                return Err(MailboxError::Forbidden {
                    message: "temporary TTY tabs cannot use the mailbox".into(),
                });
            }
            CallerKind::Unknown => {
                return Err(MailboxError::Forbidden {
                    message: "unknown caller identity".into(),
                });
            }
        }
        if !profile_is_active(engine, &caller.profile_id)? {
            return Err(MailboxError::Forbidden {
                message: "profile is inactive or unknown".into(),
            });
        }
        let norm_tab = normalize_tab_id(&caller.tab_id);
        let route = load_route(engine, &norm_tab)?.ok_or_else(|| MailboxError::Forbidden {
            message: "caller tab is not registered".into(),
        })?;
        if route.profile_id != caller.profile_id {
            return Err(MailboxError::Forbidden {
                message: "caller tab does not belong to claimed profile".into(),
            });
        }
        if require_open && route.state != RouteState::Open {
            return Err(MailboxError::Forbidden {
                message: "caller tab is closed".into(),
            });
        }
        Ok(route)
    }

    pub fn register_route(
        &self,
        profile_id: &str,
        tab_id: &str,
        workspace: &str,
        name: &str,
        numeric_session_id: Option<i64>,
    ) -> Result<RouteInfo, MailboxError> {
        validate_non_empty("profile_id", profile_id)?;
        validate_non_empty("tab_id", tab_id)?;
        validate_non_empty("name", name)?;
        let norm_tab = normalize_tab_id(tab_id);
        let (mut route, bell_warning) = self.run_tx(
            |_| true,
            |engine, now_ms| {
                let p_rows = engine.query(
                    "SELECT active, rev FROM mail_profiles WHERE profile_id = ?1",
                    &[SqlValue::Text(profile_id.into())],
                )?;
                match p_rows.first() {
                    Some(row) => {
                        if req_i64(row, 0, "mail_profiles")? == 0 {
                            return Err(MailboxError::Forbidden {
                                message: "profile was deactivated and cannot be resurrected".into(),
                            });
                        }
                    }
                    None => {
                        engine.execute(
                            "INSERT INTO mail_profiles (profile_id, active, rev, updated_at_ms) VALUES (?1, 1, 1, ?2)",
                            &[SqlValue::Text(profile_id.into()), SqlValue::Integer(now_ms)],
                        )?;
                    }
                }
                if let Some(existing) = load_route(engine, &norm_tab)? {
                    if existing.profile_id != profile_id {
                        return Err(MailboxError::Forbidden {
                            message: "tab is permanently bound to another profile".into(),
                        });
                    }
                    let rev = existing.rev.saturating_add(1);
                    engine.execute(
                        "UPDATE mail_routes SET workspace = ?1, name = ?2, numeric_session_id = ?3, state = 'open', rev = ?4, updated_at_ms = ?5 WHERE tab_id = ?6",
                        &[
                            SqlValue::Text(workspace.into()),
                            SqlValue::Text(name.into()),
                            numeric_session_id.map_or(SqlValue::Null, SqlValue::Integer),
                            SqlValue::Integer(rev),
                            SqlValue::Integer(now_ms),
                            SqlValue::Text(norm_tab.clone()),
                        ],
                    )?;
                } else {
                    engine.execute(
                        "INSERT INTO mail_routes (tab_id, profile_id, workspace, name, numeric_session_id, state, rev, updated_at_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5, 'open', 1, ?6)",
                        &[
                            SqlValue::Text(norm_tab.clone()),
                            SqlValue::Text(profile_id.into()),
                            SqlValue::Text(workspace.into()),
                            SqlValue::Text(name.into()),
                            numeric_session_id.map_or(SqlValue::Null, SqlValue::Integer),
                            SqlValue::Integer(now_ms),
                        ],
                    )?;
                }
                load_route(engine, &norm_tab)?.ok_or_else(|| MailboxError::Corrupt {
                    message: "registered route disappeared".into(),
                })
            },
        )?;
        route.bell_warning = bell_warning;
        Ok(route)
    }

    pub fn rename_route(
        &self,
        profile_id: &str,
        tab_id: &str,
        new_workspace: &str,
        new_name: &str,
    ) -> Result<RouteInfo, MailboxError> {
        validate_non_empty("new_name", new_name)?;
        let norm_tab = normalize_tab_id(tab_id);
        let (mut route, bell_warning) = self.run_tx(
            |_| true,
            |engine, now_ms| {
                let route = load_route(engine, &norm_tab)?.ok_or_else(|| MailboxError::NotFound {
                    message: "tab route not found".into(),
                })?;
                if route.profile_id != profile_id {
                    return Err(MailboxError::Forbidden {
                        message: "route belongs to another profile".into(),
                    });
                }
                engine.execute(
                    "UPDATE mail_routes SET workspace = ?1, name = ?2, rev = ?3, updated_at_ms = ?4 WHERE tab_id = ?5",
                    &[
                        SqlValue::Text(new_workspace.into()),
                        SqlValue::Text(new_name.into()),
                        SqlValue::Integer(route.rev.saturating_add(1)),
                        SqlValue::Integer(now_ms),
                        SqlValue::Text(norm_tab.clone()),
                    ],
                )?;
                load_route(engine, &norm_tab)?.ok_or_else(|| MailboxError::Corrupt {
                    message: "renamed route disappeared".into(),
                })
            },
        )?;
        route.bell_warning = bell_warning;
        Ok(route)
    }

    pub fn close_route(&self, profile_id: &str, tab_id: &str) -> Result<RouteInfo, MailboxError> {
        let norm_tab = normalize_tab_id(tab_id);
        let (mut route, bell_warning) = self.run_tx(
            |_| true,
            |engine, now_ms| {
                let route = load_route(engine, &norm_tab)?.ok_or_else(|| MailboxError::NotFound {
                    message: "tab route not found".into(),
                })?;
                if route.profile_id != profile_id {
                    return Err(MailboxError::Forbidden {
                        message: "route belongs to another profile".into(),
                    });
                }
                engine.execute(
                    "UPDATE mail_routes SET state = 'closed', rev = ?1, updated_at_ms = ?2 WHERE tab_id = ?3",
                    &[
                        SqlValue::Integer(route.rev.saturating_add(1)),
                        SqlValue::Integer(now_ms),
                        SqlValue::Text(norm_tab.clone()),
                    ],
                )?;
                load_route(engine, &norm_tab)?.ok_or_else(|| MailboxError::Corrupt {
                    message: "closed route disappeared".into(),
                })
            },
        )?;
        route.bell_warning = bell_warning;
        Ok(route)
    }

    pub fn register_route_at_rev(
        &self,
        profile_id: &str,
        tab_id: &str,
        workspace: &str,
        name: &str,
        numeric_session_id: Option<i64>,
        rev: i64,
    ) -> Result<RouteInfo, MailboxError> {
        validate_non_empty("profile_id", profile_id)?;
        validate_non_empty("tab_id", tab_id)?;
        validate_non_empty("name", name)?;
        if rev < 1 {
            return Err(MailboxError::InvalidInput {
                message: "route revision must be >= 1".into(),
            });
        }
        let norm_tab = normalize_tab_id(tab_id);
        let (mut route, bell_warning) = self.run_tx(
            |_| true,
            |engine, now_ms| {
                let p_rows = engine.query(
                    "SELECT active FROM mail_profiles WHERE profile_id = ?1",
                    &[SqlValue::Text(profile_id.into())],
                )?;
                match p_rows.first() {
                    Some(row) => {
                        if req_i64(row, 0, "mail_profiles")? == 0 {
                            return Err(MailboxError::Forbidden {
                                message: "profile was deactivated and cannot be resurrected".into(),
                            });
                        }
                    }
                    None => {
                        engine.execute(
                            "INSERT INTO mail_profiles (profile_id, active, rev, updated_at_ms) VALUES (?1, 1, 1, ?2)",
                            &[SqlValue::Text(profile_id.into()), SqlValue::Integer(now_ms)],
                        )?;
                    }
                }
                if let Some(existing) = load_route(engine, &norm_tab)? {
                    if existing.profile_id != profile_id {
                        return Err(MailboxError::Forbidden {
                            message: "tab is permanently bound to another profile".into(),
                        });
                    }
                    if rev <= existing.rev {
                        return Err(MailboxError::Conflict {
                            message: format!(
                                "stale route revision {rev} <= current {}",
                                existing.rev
                            ),
                        });
                    }
                    engine.execute(
                        "UPDATE mail_routes SET workspace = ?1, name = ?2, numeric_session_id = ?3, state = 'open', rev = ?4, updated_at_ms = ?5 WHERE tab_id = ?6",
                        &[
                            SqlValue::Text(workspace.into()),
                            SqlValue::Text(name.into()),
                            numeric_session_id.map_or(SqlValue::Null, SqlValue::Integer),
                            SqlValue::Integer(rev),
                            SqlValue::Integer(now_ms),
                            SqlValue::Text(norm_tab.clone()),
                        ],
                    )?;
                } else {
                    engine.execute(
                        "INSERT INTO mail_routes (tab_id, profile_id, workspace, name, numeric_session_id, state, rev, updated_at_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5, 'open', ?6, ?7)",
                        &[
                            SqlValue::Text(norm_tab.clone()),
                            SqlValue::Text(profile_id.into()),
                            SqlValue::Text(workspace.into()),
                            SqlValue::Text(name.into()),
                            numeric_session_id.map_or(SqlValue::Null, SqlValue::Integer),
                            SqlValue::Integer(rev),
                            SqlValue::Integer(now_ms),
                        ],
                    )?;
                }
                load_route(engine, &norm_tab)?.ok_or_else(|| MailboxError::Corrupt {
                    message: "registered route disappeared".into(),
                })
            },
        )?;
        route.bell_warning = bell_warning;
        Ok(route)
    }

    pub fn rename_route_at_rev(
        &self,
        profile_id: &str,
        tab_id: &str,
        new_workspace: &str,
        new_name: &str,
        rev: i64,
    ) -> Result<RouteInfo, MailboxError> {
        validate_non_empty("new_name", new_name)?;
        if rev < 1 {
            return Err(MailboxError::InvalidInput {
                message: "route revision must be >= 1".into(),
            });
        }
        let norm_tab = normalize_tab_id(tab_id);
        let (mut route, bell_warning) = self.run_tx(
            |_| true,
            |engine, now_ms| {
                if !profile_is_active(engine, profile_id)? {
                    return Err(MailboxError::Forbidden {
                        message: "profile is inactive or unknown".into(),
                    });
                }
                let route = load_route(engine, &norm_tab)?.ok_or_else(|| MailboxError::NotFound {
                    message: "tab route not found".into(),
                })?;
                if route.profile_id != profile_id {
                    return Err(MailboxError::Forbidden {
                        message: "route belongs to another profile".into(),
                    });
                }
                if rev <= route.rev {
                    return Err(MailboxError::Conflict {
                        message: format!("stale route revision {rev} <= current {}", route.rev),
                    });
                }
                engine.execute(
                    "UPDATE mail_routes SET workspace = ?1, name = ?2, rev = ?3, updated_at_ms = ?4 WHERE tab_id = ?5",
                    &[
                        SqlValue::Text(new_workspace.into()),
                        SqlValue::Text(new_name.into()),
                        SqlValue::Integer(rev),
                        SqlValue::Integer(now_ms),
                        SqlValue::Text(norm_tab.clone()),
                    ],
                )?;
                load_route(engine, &norm_tab)?.ok_or_else(|| MailboxError::Corrupt {
                    message: "renamed route disappeared".into(),
                })
            },
        )?;
        route.bell_warning = bell_warning;
        Ok(route)
    }

    pub fn close_route_at_rev(
        &self,
        profile_id: &str,
        tab_id: &str,
        rev: i64,
    ) -> Result<RouteInfo, MailboxError> {
        if rev < 1 {
            return Err(MailboxError::InvalidInput {
                message: "route revision must be >= 1".into(),
            });
        }
        let norm_tab = normalize_tab_id(tab_id);
        let (mut route, bell_warning) = self.run_tx(
            |_| true,
            |engine, now_ms| {
                if !profile_is_active(engine, profile_id)? {
                    return Err(MailboxError::Forbidden {
                        message: "profile is inactive or unknown".into(),
                    });
                }
                let route = load_route(engine, &norm_tab)?.ok_or_else(|| MailboxError::NotFound {
                    message: "tab route not found".into(),
                })?;
                if route.profile_id != profile_id {
                    return Err(MailboxError::Forbidden {
                        message: "route belongs to another profile".into(),
                    });
                }
                if rev <= route.rev {
                    return Err(MailboxError::Conflict {
                        message: format!("stale route revision {rev} <= current {}", route.rev),
                    });
                }
                engine.execute(
                    "UPDATE mail_routes SET state = 'closed', rev = ?1, updated_at_ms = ?2 WHERE tab_id = ?3",
                    &[
                        SqlValue::Integer(rev),
                        SqlValue::Integer(now_ms),
                        SqlValue::Text(norm_tab.clone()),
                    ],
                )?;
                load_route(engine, &norm_tab)?.ok_or_else(|| MailboxError::Corrupt {
                    message: "closed route disappeared".into(),
                })
            },
        )?;
        route.bell_warning = bell_warning;
        Ok(route)
    }

    pub fn reopen_route_at_rev(
        &self,
        profile_id: &str,
        tab_id: &str,
        rev: i64,
    ) -> Result<RouteInfo, MailboxError> {
        if rev < 1 {
            return Err(MailboxError::InvalidInput {
                message: "route revision must be >= 1".into(),
            });
        }
        let norm_tab = normalize_tab_id(tab_id);
        let (mut route, bell_warning) = self.run_tx(
            |_| true,
            |engine, now_ms| {
                if !profile_is_active(engine, profile_id)? {
                    return Err(MailboxError::Forbidden {
                        message: "profile is inactive or unknown".into(),
                    });
                }
                let route = load_route(engine, &norm_tab)?.ok_or_else(|| MailboxError::NotFound {
                    message: "tab route not found".into(),
                })?;
                if route.profile_id != profile_id {
                    return Err(MailboxError::Forbidden {
                        message: "route belongs to another profile".into(),
                    });
                }
                if rev <= route.rev {
                    return Err(MailboxError::Conflict {
                        message: format!("stale route revision {rev} <= current {}", route.rev),
                    });
                }
                engine.execute(
                    "UPDATE mail_routes SET state = 'open', rev = ?1, updated_at_ms = ?2 WHERE tab_id = ?3",
                    &[
                        SqlValue::Integer(rev),
                        SqlValue::Integer(now_ms),
                        SqlValue::Text(norm_tab.clone()),
                    ],
                )?;
                load_route(engine, &norm_tab)?.ok_or_else(|| MailboxError::Corrupt {
                    message: "reopened route disappeared".into(),
                })
            },
        )?;
        route.bell_warning = bell_warning;
        Ok(route)
    }

    pub fn deactivate_profile(&self, profile_id: &str) -> Result<(), MailboxError> {
        validate_non_empty("profile_id", profile_id)?;
        self.run_tx(
            |_| true,
            |engine, now_ms| {
                let p_rows = engine.query(
                    "SELECT rev FROM mail_profiles WHERE profile_id = ?1",
                    &[SqlValue::Text(profile_id.into())],
                )?;
                match p_rows.first() {
                    Some(row) => {
                        let next_rev = req_i64(row, 0, "mail_profiles")?.saturating_add(1);
                        engine.execute(
                            "UPDATE mail_profiles SET active = 0, rev = ?1, updated_at_ms = ?2 WHERE profile_id = ?3",
                            &[
                                SqlValue::Integer(next_rev),
                                SqlValue::Integer(now_ms),
                                SqlValue::Text(profile_id.into()),
                            ],
                        )?;
                    }
                    None => {
                        engine.execute(
                            "INSERT INTO mail_profiles (profile_id, active, rev, updated_at_ms) VALUES (?1, 0, 1, ?2)",
                            &[SqlValue::Text(profile_id.into()), SqlValue::Integer(now_ms)],
                        )?;
                    }
                }
                engine.execute(
                    "UPDATE mail_routes SET state = 'closed', rev = rev + 1, updated_at_ms = ?1 WHERE profile_id = ?2 AND state <> 'closed'",
                    &[SqlValue::Integer(now_ms), SqlValue::Text(profile_id.into())],
                )?;
                Ok(())
            },
        )?;
        Ok(())
    }

    /// Reconciles durable `mail_profiles` and `mail_routes` against the latest
    /// server-owned snapshot obtained *after* acquiring `StoreLock`.
    ///
    /// - If `snapshot()` returns `None` (e.g. caller window closed or superseded),
    ///   no rows are read or modified.
    /// - Only profiles in `explicit_deactivated` are permanently deactivated (`active = 0`)
    ///   and have their routes closed. Transient absence from `active_profiles` never
    ///   deactivates a profile or closes its routes.
    /// - Deactivated profiles (`active == 0`) are never resurrected.
    /// - Within profiles present in `active_profiles`, routes absent from `routes` that
    ///   are still `open` are marked `closed` with a bumped `rev`.
    /// - Returns the exact list of explicitly deactivated profile IDs confirmed
    ///   as `active = 0` in the committed transaction. When `snapshot()` returns
    ///   `None` (epoch superseded or hub closed), no rows are modified and an
    ///   empty `Vec` is returned so callers never ack unapplied deactivations.
    /// - Unchanged routes do not bump `rev` or touch the bell.
    pub fn reconcile_lifecycle_with<F>(
        &self,
        wait: &LockWait,
        snapshot: F,
    ) -> Result<Vec<String>, MailboxError>
    where
        F: Fn() -> Option<(Vec<String>, Vec<String>, Vec<LifecycleRoute>)>,
    {
        let ((_, confirmed_deactivated), _) = self.run_tx_reconcile_with_wait(
            wait,
            None,
            None,
            |(changed, _): &(bool, Vec<String>)| *changed,
            |engine, now_ms| {
                let Some((active_profiles, explicit_deactivated, routes)) = snapshot() else {
                    return Ok((false, Vec::new()));
                };
                let active_set: std::collections::HashSet<&str> =
                    active_profiles.iter().map(String::as_str).collect();
                let mut changed = false;
                let mut confirmed_deactivated: Vec<String> = Vec::new();

                let p_rows = engine.query("SELECT profile_id, active, rev FROM mail_profiles", &[])?;
                let mut profiles: std::collections::HashMap<String, (bool, i64)> =
                    std::collections::HashMap::with_capacity(p_rows.len());
                for row in &p_rows {
                    let pid = req_text(row, 0, "mail_profiles")?;
                    let active = req_i64(row, 1, "mail_profiles")? != 0;
                    let rev = req_i64(row, 2, "mail_profiles")?;
                    profiles.insert(pid, (active, rev));
                }

                // Permanently deactivate only explicitly removed profiles.
                for pid in &explicit_deactivated {
                    if pid.trim().is_empty() || pid.contains('\0') {
                        continue;
                    }
                    match profiles.get(pid.as_str()).copied() {
                        Some((true, rev)) => {
                            let next_rev = rev.saturating_add(1);
                            engine.execute(
                                "UPDATE mail_profiles SET active = 0, rev = ?1, updated_at_ms = ?2 WHERE profile_id = ?3",
                                &[
                                    SqlValue::Integer(next_rev),
                                    SqlValue::Integer(now_ms),
                                    SqlValue::Text(pid.clone()),
                                ],
                            )?;
                            engine.execute(
                                "UPDATE mail_routes SET state = 'closed', rev = rev + 1, updated_at_ms = ?1 WHERE profile_id = ?2 AND state <> 'closed'",
                                &[SqlValue::Integer(now_ms), SqlValue::Text(pid.clone())],
                            )?;
                            profiles.insert(pid.clone(), (false, next_rev));
                            confirmed_deactivated.push(pid.clone());
                            changed = true;
                        }
                        Some((false, _)) => {
                            // Already deactivated; ensure any stray open route stays closed.
                            engine.execute(
                                "UPDATE mail_routes SET state = 'closed', rev = rev + 1, updated_at_ms = ?1 WHERE profile_id = ?2 AND state <> 'closed'",
                                &[SqlValue::Integer(now_ms), SqlValue::Text(pid.clone())],
                            )?;
                            confirmed_deactivated.push(pid.clone());
                        }
                        None => {
                            engine.execute(
                                "INSERT INTO mail_profiles (profile_id, active, rev, updated_at_ms) VALUES (?1, 0, 1, ?2)",
                                &[SqlValue::Text(pid.clone()), SqlValue::Integer(now_ms)],
                            )?;
                            profiles.insert(pid.clone(), (false, 1));
                            confirmed_deactivated.push(pid.clone());
                            changed = true;
                        }
                    }
                }

                // Ensure newly observed active profiles exist (never resurrect inactive ones).
                for pid in &active_profiles {
                    if pid.trim().is_empty() || pid.contains('\0') {
                        continue;
                    }
                    if !profiles.contains_key(pid.as_str()) {
                        engine.execute(
                            "INSERT INTO mail_profiles (profile_id, active, rev, updated_at_ms) VALUES (?1, 1, 1, ?2)",
                            &[SqlValue::Text(pid.clone()), SqlValue::Integer(now_ms)],
                        )?;
                        profiles.insert(pid.clone(), (true, 1));
                        changed = true;
                    }
                }

                let r_rows = engine.query(
                    "SELECT tab_id, profile_id, workspace, name, numeric_session_id, state, rev FROM mail_routes",
                    &[],
                )?;
                let mut existing_routes: std::collections::HashMap<String, RouteInfo> =
                    std::collections::HashMap::with_capacity(r_rows.len());
                for row in &r_rows {
                    let info = parse_route_row(row)?;
                    existing_routes.insert(info.tab_id.clone(), info);
                }

                let mut seen_tabs: std::collections::HashSet<String> =
                    std::collections::HashSet::with_capacity(routes.len());
                for r in &routes {
                    if r.profile_id.trim().is_empty()
                        || r.tab_id.trim().is_empty()
                        || r.name.trim().is_empty()
                        || r.profile_id.contains('\0')
                        || r.tab_id.contains('\0')
                        || r.name.contains('\0')
                    {
                        continue;
                    }
                    let norm_tab = normalize_tab_id(&r.tab_id);
                    seen_tabs.insert(norm_tab.clone());
                    let is_active = match profiles.get(r.profile_id.as_str()) {
                        Some(&(active, _)) => active,
                        None => {
                            engine.execute(
                                "INSERT INTO mail_profiles (profile_id, active, rev, updated_at_ms) VALUES (?1, 1, 1, ?2)",
                                &[SqlValue::Text(r.profile_id.clone()), SqlValue::Integer(now_ms)],
                            )?;
                            profiles.insert(r.profile_id.clone(), (true, 1));
                            changed = true;
                            true
                        }
                    };
                    if !is_active {
                        continue;
                    }
                    let desired_state = if r.open {
                        RouteState::Open
                    } else {
                        RouteState::Closed
                    };
                    if let Some(existing) = existing_routes.get(&norm_tab) {
                        if existing.profile_id != r.profile_id {
                            continue;
                        }
                        if existing.workspace != r.workspace
                            || existing.name != r.name
                            || existing.numeric_session_id != r.numeric_session_id
                            || existing.state != desired_state
                        {
                            let next_rev = existing.rev.saturating_add(1);
                            engine.execute(
                                "UPDATE mail_routes SET workspace = ?1, name = ?2, numeric_session_id = ?3, state = ?4, rev = ?5, updated_at_ms = ?6 WHERE tab_id = ?7",
                                &[
                                    SqlValue::Text(r.workspace.clone()),
                                    SqlValue::Text(r.name.clone()),
                                    r.numeric_session_id
                                        .map_or(SqlValue::Null, SqlValue::Integer),
                                    SqlValue::Text(desired_state.as_str().into()),
                                    SqlValue::Integer(next_rev),
                                    SqlValue::Integer(now_ms),
                                    SqlValue::Text(norm_tab),
                                ],
                            )?;
                            changed = true;
                        }
                    } else {
                        engine.execute(
                            "INSERT INTO mail_routes (tab_id, profile_id, workspace, name, numeric_session_id, state, rev, updated_at_ms)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7)",
                            &[
                                SqlValue::Text(norm_tab),
                                SqlValue::Text(r.profile_id.clone()),
                                SqlValue::Text(r.workspace.clone()),
                                SqlValue::Text(r.name.clone()),
                                r.numeric_session_id
                                    .map_or(SqlValue::Null, SqlValue::Integer),
                                SqlValue::Text(desired_state.as_str().into()),
                                SqlValue::Integer(now_ms),
                            ],
                        )?;
                        changed = true;
                    }
                }

                // Close any previously open route that disappeared from an *active* profile's
                // authoritative route list. Routes of transiently absent profiles stay untouched.
                for existing in existing_routes.values() {
                    if existing.state == RouteState::Open
                        && active_set.contains(existing.profile_id.as_str())
                        && !seen_tabs.contains(&existing.tab_id)
                    {
                        let next_rev = existing.rev.saturating_add(1);
                        engine.execute(
                            "UPDATE mail_routes SET state = 'closed', rev = ?1, updated_at_ms = ?2 WHERE tab_id = ?3",
                            &[
                                SqlValue::Integer(next_rev),
                                SqlValue::Integer(now_ms),
                                SqlValue::Text(existing.tab_id.clone()),
                            ],
                        )?;
                        changed = true;
                    }
                }

                Ok((changed, confirmed_deactivated))
            },
            |_| Ok(None),
        )?;
        Ok(confirmed_deactivated)
    }

    pub fn send(
        &self,
        caller: &CallerIdentity,
        to: &str,
        body_utf8: &str,
        wants_answer: bool,
        key: Option<&str>,
    ) -> Result<SendResult, MailboxError> {
        let wait = self.default_wait();
        let ctx = RequestCtx {
            wait: &wait,
            reverify: None,
            target_check: None,
            recipient_closed: None,
            commit_observer: None,
        };
        self.send_with_wait(ctx, caller, to, body_utf8, wants_answer, key)
    }

    pub(crate) fn send_with_wait(
        &self,
        ctx: RequestCtx<'_>,
        caller: &CallerIdentity,
        to: &str,
        body_utf8: &str,
        wants_answer: bool,
        key: Option<&str>,
    ) -> Result<SendResult, MailboxError> {
        validate_non_empty("to", to)?;
        if let Some(k) = key {
            validate_non_empty("key", k)?;
        }
        if body_utf8.len() > self.config.limits.max_body_bytes {
            return Err(MailboxError::QuotaExceeded {
                limit: "max_body_bytes".into(),
                message: format!("body exceeds {} bytes", self.config.limits.max_body_bytes),
            });
        }
        let norm_from = normalize_tab_id(&caller.tab_id);
        let norm_to_raw = normalize_tab_id(to);
        let fp = request_fingerprint(
            &self.config.channel,
            &caller.profile_id,
            &norm_from,
            OpKind::Send,
            &norm_to_raw,
            wants_answer,
            body_utf8.as_bytes(),
        );
        let (mut res, bell_warning) = self.run_tx_reconcile_observed(
            ctx.wait,
            ctx.reverify,
            Some(caller),
            ctx.commit_observer,
            |res: &SendResult| !res.deduplicated,
            |engine, now_ms| {
                let from_route = self.verify_caller(engine, caller, true)?;
                if let Some(k) = key {
                    let expect = SendKeyExpect {
                        profile_id: &caller.profile_id,
                        from_tab_id: &norm_from,
                        op_kind: OpKind::Send,
                        key: k,
                        target_raw: &norm_to_raw,
                        reply_to_id: None,
                        wants_answer,
                        fingerprint: &fp,
                    };
                    if let Some(existing_id) = check_send_key(engine, &expect)? {
                        let summary = load_message_summary(engine, &existing_id)?;
                        return Ok(SendResult {
                            message_id: summary.message_id,
                            thread_id: summary.thread_id,
                            to_tab_id: summary.to_tab_id,
                            to_name_snapshot: summary.to_name_snapshot,
                            state: summary.state,
                            deduplicated: true,
                            body_purged: summary.body_purged,
                            bell_warning: None,
                        });
                    }
                }

                let pinned_tab_id = match ctx.target_check {
                    Some(check) => check()?,
                    None => None,
                };
                let target = match pinned_tab_id.as_deref() {
                    Some(tab_id) => resolve_route_by_id(engine, &caller.profile_id, tab_id)?,
                    None => resolve_destination(engine, &caller.profile_id, &norm_to_raw)?,
                };
                if target.state != RouteState::Open {
                    return Err(MailboxError::Forbidden {
                        message: "destination tab is closed".into(),
                    });
                }

                enforce_send_quotas(
                    engine,
                    &caller.profile_id,
                    &norm_from,
                    &target.tab_id,
                    now_ms,
                    &self.config.limits,
                )?;

                let message_id = random_id("m");
                let thread_id = random_id("th");
                engine.execute(
                    "INSERT INTO mail_messages (
                        message_id, thread_id, reply_to_id, profile_id, from_tab_id, to_tab_id,
                        from_name_snapshot, to_name_snapshot, wants_answer, state, created_at_ms,
                        read_at_ms, withdrawn_at_ms, expired_at_ms, body_purged_at_ms, metadata_expires_at_ms
                     ) VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, 'waiting', ?9, NULL, NULL, NULL, NULL, NULL)",
                    &[
                        SqlValue::Text(message_id.clone()),
                        SqlValue::Text(thread_id.clone()),
                        SqlValue::Text(caller.profile_id.clone()),
                        SqlValue::Text(norm_from.clone()),
                        SqlValue::Text(target.tab_id.clone()),
                        SqlValue::Text(from_route.name),
                        SqlValue::Text(target.name.clone()),
                        SqlValue::Integer(i64::from(wants_answer)),
                        SqlValue::Integer(now_ms),
                    ],
                )?;
                engine.execute(
                    "INSERT INTO mail_bodies (message_id, body_utf8) VALUES (?1, ?2)",
                    &[
                        SqlValue::Text(message_id.clone()),
                        SqlValue::Text(body_utf8.into()),
                    ],
                )?;
                if let Some(k) = key {
                    engine.execute(
                        "INSERT INTO mail_send_keys (
                            from_tab_id, op_kind, idempotency_key, profile_id, target_raw,
                            resolved_to_tab_id, reply_to_id, wants_answer, message_id,
                            request_fingerprint, created_at_ms, expires_at_ms
                         ) VALUES (?1, 'send', ?2, ?3, ?4, ?5, NULL, ?6, ?7, ?8, ?9, NULL)",
                        &[
                            SqlValue::Text(norm_from.clone()),
                            SqlValue::Text(k.into()),
                            SqlValue::Text(caller.profile_id.clone()),
                            SqlValue::Text(norm_to_raw.clone()),
                            SqlValue::Text(target.tab_id.clone()),
                            SqlValue::Integer(i64::from(wants_answer)),
                            SqlValue::Text(message_id.clone()),
                            SqlValue::Text(fp.clone()),
                            SqlValue::Integer(now_ms),
                        ],
                    )?;
                }

                Ok(SendResult {
                    message_id,
                    thread_id,
                    to_tab_id: target.tab_id,
                    to_name_snapshot: target.name,
                    state: LetterState::Waiting,
                    deduplicated: false,
                    body_purged: false,
                    bell_warning: None,
                })
            },
            |engine| {
                let Some(k) = key else {
                    return Ok(None);
                };
                let expect = SendKeyExpect {
                    profile_id: &caller.profile_id,
                    from_tab_id: &norm_from,
                    op_kind: OpKind::Send,
                    key: k,
                    target_raw: &norm_to_raw,
                    reply_to_id: None,
                    wants_answer,
                    fingerprint: &fp,
                };
                let Some(existing_id) = check_send_key(engine, &expect)? else {
                    return Ok(None);
                };
                let summary = load_message_summary(engine, &existing_id)?;
                Ok(Some(SendResult {
                    message_id: summary.message_id,
                    thread_id: summary.thread_id,
                    to_tab_id: summary.to_tab_id,
                    to_name_snapshot: summary.to_name_snapshot,
                    state: summary.state,
                    deduplicated: false,
                    body_purged: summary.body_purged,
                    bell_warning: None,
                }))
            },
        )?;
        res.bell_warning = bell_warning;
        Ok(res)
    }

    pub fn reply(
        &self,
        caller: &CallerIdentity,
        reply_to_id: &str,
        body_utf8: &str,
        wants_answer: bool,
        key: Option<&str>,
    ) -> Result<ReplyResult, MailboxError> {
        let wait = self.default_wait();
        let ctx = RequestCtx {
            wait: &wait,
            reverify: None,
            target_check: None,
            recipient_closed: None,
            commit_observer: None,
        };
        self.reply_with_wait(ctx, caller, reply_to_id, body_utf8, wants_answer, key)
    }

    pub(crate) fn reply_with_wait(
        &self,
        ctx: RequestCtx<'_>,
        caller: &CallerIdentity,
        reply_to_id: &str,
        body_utf8: &str,
        wants_answer: bool,
        key: Option<&str>,
    ) -> Result<ReplyResult, MailboxError> {
        validate_non_empty("reply_to_id", reply_to_id)?;
        if let Some(k) = key {
            validate_non_empty("key", k)?;
        }
        if body_utf8.len() > self.config.limits.max_body_bytes {
            return Err(MailboxError::QuotaExceeded {
                limit: "max_body_bytes".into(),
                message: format!("body exceeds {} bytes", self.config.limits.max_body_bytes),
            });
        }
        let norm_from = normalize_tab_id(&caller.tab_id);
        let fp = request_fingerprint(
            &self.config.channel,
            &caller.profile_id,
            &norm_from,
            OpKind::Reply,
            reply_to_id,
            wants_answer,
            body_utf8.as_bytes(),
        );
        let (mut res, bell_warning) = self.run_tx_reconcile_observed(
            ctx.wait,
            ctx.reverify,
            Some(caller),
            ctx.commit_observer,
            |res: &ReplyResult| !res.deduplicated,
            |engine, now_ms| {
                let from_route = self.verify_caller(engine, caller, true)?;
                if let Some(k) = key {
                    let expect = SendKeyExpect {
                        profile_id: &caller.profile_id,
                        from_tab_id: &norm_from,
                        op_kind: OpKind::Reply,
                        key: k,
                        target_raw: reply_to_id,
                        reply_to_id: Some(reply_to_id),
                        wants_answer,
                        fingerprint: &fp,
                    };
                    if let Some(existing_id) = check_send_key(engine, &expect)? {
                        let summary = load_message_summary(engine, &existing_id)?;
                        let recipient_closed = match ctx
                            .recipient_closed
                            .and_then(|f| f(&caller.profile_id, &summary.to_tab_id))
                        {
                            Some(closed) => closed,
                            None => load_route(engine, &summary.to_tab_id)?
                                .is_none_or(|r| r.state != RouteState::Open),
                        };
                        return Ok(ReplyResult {
                            message_id: summary.message_id,
                            thread_id: summary.thread_id,
                            reply_to_id: summary.reply_to_id.unwrap_or_default(),
                            to_tab_id: summary.to_tab_id,
                            recipient_closed,
                            state: summary.state,
                            deduplicated: true,
                            body_purged: summary.body_purged,
                            bell_warning: None,
                        });
                    }
                }

                let orig = load_message_summary(engine, reply_to_id)?;
                if orig.profile_id != caller.profile_id {
                    return Err(MailboxError::Forbidden {
                        message: "original message belongs to another profile".into(),
                    });
                }
                if orig.to_tab_id != norm_from {
                    return Err(MailboxError::Forbidden {
                        message: "only the original recipient can reply".into(),
                    });
                }
                if orig.state != LetterState::Read {
                    return Err(MailboxError::Conflict {
                        message: "cannot reply to a message that has not been read".into(),
                    });
                }

                let thread_count = count_thread_messages(engine, &orig.thread_id)?;
                if thread_count >= self.config.limits.max_messages_per_thread as i64 {
                    return Err(MailboxError::QuotaExceeded {
                        limit: "max_messages_per_thread".into(),
                        message: format!(
                            "thread reached limit of {} messages",
                            self.config.limits.max_messages_per_thread
                        ),
                    });
                }

                enforce_send_quotas(
                    engine,
                    &caller.profile_id,
                    &norm_from,
                    &orig.from_tab_id,
                    now_ms,
                    &self.config.limits,
                )?;

                let dest_route = load_route(engine, &orig.from_tab_id)?;
                let recipient_closed = match ctx
                    .recipient_closed
                    .and_then(|f| f(&caller.profile_id, &orig.from_tab_id))
                {
                    Some(closed) => closed,
                    None => dest_route
                        .as_ref()
                        .is_none_or(|r| r.state != RouteState::Open),
                };
                let to_name = dest_route
                    .map(|r| r.name)
                    .unwrap_or(orig.from_name_snapshot);

                let message_id = random_id("m");
                engine.execute(
                    "INSERT INTO mail_messages (
                        message_id, thread_id, reply_to_id, profile_id, from_tab_id, to_tab_id,
                        from_name_snapshot, to_name_snapshot, wants_answer, state, created_at_ms,
                        read_at_ms, withdrawn_at_ms, expired_at_ms, body_purged_at_ms, metadata_expires_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'waiting', ?10, NULL, NULL, NULL, NULL, NULL)",
                    &[
                        SqlValue::Text(message_id.clone()),
                        SqlValue::Text(orig.thread_id.clone()),
                        SqlValue::Text(orig.message_id.clone()),
                        SqlValue::Text(caller.profile_id.clone()),
                        SqlValue::Text(norm_from.clone()),
                        SqlValue::Text(orig.from_tab_id.clone()),
                        SqlValue::Text(from_route.name),
                        SqlValue::Text(to_name),
                        SqlValue::Integer(i64::from(wants_answer)),
                        SqlValue::Integer(now_ms),
                    ],
                )?;
                engine.execute(
                    "INSERT INTO mail_bodies (message_id, body_utf8) VALUES (?1, ?2)",
                    &[
                        SqlValue::Text(message_id.clone()),
                        SqlValue::Text(body_utf8.into()),
                    ],
                )?;
                if let Some(k) = key {
                    engine.execute(
                        "INSERT INTO mail_send_keys (
                            from_tab_id, op_kind, idempotency_key, profile_id, target_raw,
                            resolved_to_tab_id, reply_to_id, wants_answer, message_id,
                            request_fingerprint, created_at_ms, expires_at_ms
                         ) VALUES (?1, 'reply', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL)",
                        &[
                            SqlValue::Text(norm_from.clone()),
                            SqlValue::Text(k.into()),
                            SqlValue::Text(caller.profile_id.clone()),
                            SqlValue::Text(reply_to_id.into()),
                            SqlValue::Text(orig.from_tab_id.clone()),
                            SqlValue::Text(orig.message_id.clone()),
                            SqlValue::Integer(i64::from(wants_answer)),
                            SqlValue::Text(message_id.clone()),
                            SqlValue::Text(fp.clone()),
                            SqlValue::Integer(now_ms),
                        ],
                    )?;
                }

                Ok(ReplyResult {
                    message_id,
                    thread_id: orig.thread_id,
                    reply_to_id: orig.message_id,
                    to_tab_id: orig.from_tab_id,
                    recipient_closed,
                    state: LetterState::Waiting,
                    deduplicated: false,
                    body_purged: false,
                    bell_warning: None,
                })
            },
            |engine| {
                let Some(k) = key else {
                    return Ok(None);
                };
                let expect = SendKeyExpect {
                    profile_id: &caller.profile_id,
                    from_tab_id: &norm_from,
                    op_kind: OpKind::Reply,
                    key: k,
                    target_raw: reply_to_id,
                    reply_to_id: Some(reply_to_id),
                    wants_answer,
                    fingerprint: &fp,
                };
                let Some(existing_id) = check_send_key(engine, &expect)? else {
                    return Ok(None);
                };
                let summary = load_message_summary(engine, &existing_id)?;
                let recipient_closed = load_route(engine, &summary.to_tab_id)?
                    .is_none_or(|r| r.state != RouteState::Open);
                Ok(Some(ReplyResult {
                    message_id: summary.message_id,
                    thread_id: summary.thread_id,
                    reply_to_id: summary.reply_to_id.unwrap_or_default(),
                    to_tab_id: summary.to_tab_id,
                    recipient_closed,
                    state: summary.state,
                    deduplicated: false,
                    body_purged: summary.body_purged,
                    bell_warning: None,
                }))
            },
        )?;
        res.bell_warning = bell_warning;
        Ok(res)
    }

    pub fn status(
        &self,
        caller: &CallerIdentity,
        message_id: &str,
    ) -> Result<StatusResult, MailboxError> {
        self.status_with_wait(&self.default_wait(), None, caller, message_id)
    }

    pub(crate) fn status_with_wait(
        &self,
        wait: &LockWait,
        reverify: Option<&CallerCheck<'_>>,
        caller: &CallerIdentity,
        message_id: &str,
    ) -> Result<StatusResult, MailboxError> {
        validate_non_empty("message_id", message_id)?;
        let norm_caller = normalize_tab_id(&caller.tab_id);
        let (mut res, bell_warning) = self.run_tx_with_wait(
            wait,
            reverify,
            caller,
            |_| false,
            |engine, _| {
                self.verify_caller(engine, caller, true)?;
                let summary = load_message_summary(engine, message_id)?;
                if summary.profile_id != caller.profile_id
                    || (summary.from_tab_id != norm_caller && summary.to_tab_id != norm_caller)
                {
                    return Err(MailboxError::Forbidden {
                        message: "caller is not a participant in this letter".into(),
                    });
                }
                Ok(StatusResult {
                    summary,
                    bell_warning: None,
                })
            },
        )?;
        res.bell_warning = bell_warning;
        Ok(res)
    }

    pub fn withdraw(
        &self,
        caller: &CallerIdentity,
        message_id: &str,
    ) -> Result<WithdrawResult, MailboxError> {
        self.withdraw_with_wait(&self.default_wait(), None, None, caller, message_id)
    }

    pub(crate) fn withdraw_with_wait(
        &self,
        wait: &LockWait,
        reverify: Option<&CallerCheck<'_>>,
        commit_observer: Option<&local_store::handle::CommitObserver<'_>>,
        caller: &CallerIdentity,
        message_id: &str,
    ) -> Result<WithdrawResult, MailboxError> {
        validate_non_empty("message_id", message_id)?;
        let norm_caller = normalize_tab_id(&caller.tab_id);
        let (mut res, bell_warning) = self.run_tx_reconcile_observed(
            wait,
            reverify,
            Some(caller),
            commit_observer,
            |res: &WithdrawResult| !res.already_withdrawn,
            |engine, now_ms| {
                self.verify_caller(engine, caller, true)?;
                let summary = load_message_summary(engine, message_id)?;
                if summary.profile_id != caller.profile_id || summary.from_tab_id != norm_caller {
                    return Err(MailboxError::Forbidden {
                        message: "only the original sender can withdraw this letter".into(),
                    });
                }
                if summary.state == LetterState::Withdrawn {
                    return Ok(WithdrawResult {
                        message_id: summary.message_id,
                        state: LetterState::Withdrawn,
                        already_withdrawn: true,
                        bell_warning: None,
                    });
                }
                if summary.state != LetterState::Waiting {
                    return Err(MailboxError::Conflict {
                        message: format!(
                            "cannot withdraw letter in state '{}'",
                            summary.state.as_str()
                        ),
                    });
                }
                let meta_exp = now_ms + self.config.retention.metadata_retention_ms;
                engine.execute(
                    "UPDATE mail_messages SET state = 'withdrawn', withdrawn_at_ms = ?1, body_purged_at_ms = ?1, metadata_expires_at_ms = ?2 WHERE message_id = ?3 AND state = 'waiting'",
                    &[
                        SqlValue::Integer(now_ms),
                        SqlValue::Integer(meta_exp),
                        SqlValue::Text(message_id.into()),
                    ],
                )?;
                engine.execute(
                    "DELETE FROM mail_bodies WHERE message_id = ?1",
                    &[SqlValue::Text(message_id.into())],
                )?;
                engine.execute(
                    "UPDATE mail_send_keys SET request_fingerprint = NULL, expires_at_ms = ?1 WHERE message_id = ?2",
                    &[
                        SqlValue::Integer(meta_exp),
                        SqlValue::Text(message_id.into()),
                    ],
                )?;
                Ok(WithdrawResult {
                    message_id: message_id.to_owned(),
                    state: LetterState::Withdrawn,
                    already_withdrawn: false,
                    bell_warning: None,
                })
            },
            |_| Ok(None),
        )?;
        res.bell_warning = bell_warning;
        Ok(res)
    }

    pub fn list(
        &self,
        caller: &CallerIdentity,
        sent: bool,
        limit: Option<usize>,
    ) -> Result<Vec<LetterSummary>, MailboxError> {
        self.list_with_wait(&self.default_wait(), None, caller, sent, limit)
    }

    pub(crate) fn list_with_wait(
        &self,
        wait: &LockWait,
        reverify: Option<&CallerCheck<'_>>,
        caller: &CallerIdentity,
        sent: bool,
        limit: Option<usize>,
    ) -> Result<Vec<LetterSummary>, MailboxError> {
        self.list_with_wait_and_bell(wait, reverify, caller, sent, limit)
            .map(|(letters, _)| letters)
    }

    pub(crate) fn list_with_wait_and_bell(
        &self,
        wait: &LockWait,
        reverify: Option<&CallerCheck<'_>>,
        caller: &CallerIdentity,
        sent: bool,
        limit: Option<usize>,
    ) -> Result<(Vec<LetterSummary>, Option<String>), MailboxError> {
        let limit = limit.unwrap_or(50).min(1000);
        let norm_caller = normalize_tab_id(&caller.tab_id);
        self.run_tx_with_wait(
            wait,
            reverify,
            caller,
            |_| false,
            |engine, _| {
                self.verify_caller(engine, caller, true)?;
                let sql = if sent {
                    "SELECT message_id FROM mail_messages WHERE profile_id = ?1 AND from_tab_id = ?2 ORDER BY seq ASC LIMIT ?3"
                } else {
                    "SELECT message_id FROM mail_messages WHERE profile_id = ?1 AND to_tab_id = ?2 ORDER BY seq ASC LIMIT ?3"
                };
                let rows = engine.query(
                    sql,
                    &[
                        SqlValue::Text(caller.profile_id.clone()),
                        SqlValue::Text(norm_caller.clone()),
                        SqlValue::Integer(limit as i64),
                    ],
                )?;
                let mut out = Vec::with_capacity(rows.len());
                for row in rows {
                    let mid = req_text(&row, 0, "mail_messages")?;
                    out.push(load_message_summary(engine, &mid)?);
                }
                Ok(out)
            },
        )
    }

    pub fn read(
        &self,
        caller: &CallerIdentity,
        limit: Option<usize>,
        key: Option<&str>,
    ) -> Result<ReadBatchResult, MailboxError> {
        self.read_with_wait(&self.default_wait(), None, None, caller, limit, key)
    }

    pub(crate) fn read_with_wait(
        &self,
        wait: &LockWait,
        reverify: Option<&CallerCheck<'_>>,
        commit_observer: Option<&local_store::handle::CommitObserver<'_>>,
        caller: &CallerIdentity,
        limit: Option<usize>,
        key: Option<&str>,
    ) -> Result<ReadBatchResult, MailboxError> {
        let limit = limit.unwrap_or(50);
        if limit == 0 || limit > 100 {
            return Err(MailboxError::InvalidInput {
                message: "read limit must be between 1 and 100".into(),
            });
        }
        if let Some(k) = key {
            validate_non_empty("key", k)?;
        }
        let norm_reader = normalize_tab_id(&caller.tab_id);
        let scope_digest = read_scope_digest(
            &self.config.channel,
            &caller.profile_id,
            &norm_reader,
            "read-inbox",
            limit,
        );

        let (mut res, bell_warning) = self.run_tx_reconcile_observed(
            wait,
            reverify,
            Some(caller),
            commit_observer,
            |res: &ReadBatchResult| !res.replayed && !res.letters.is_empty(),
            |engine, now_ms| {
                self.verify_caller(engine, caller, true)?;

                if let Some(k) = key {
                    if let Some(batch) = load_read_batch_verified(
                        engine,
                        &caller.profile_id,
                        &norm_reader,
                        k,
                        &scope_digest,
                        limit,
                        true,
                    )? {
                        return Ok(batch);
                    }
                    let count_rows = engine.query(
                        "SELECT COUNT(*) FROM mail_read_batches WHERE reader_tab_id = ?1",
                        &[SqlValue::Text(norm_reader.clone())],
                    )?;
                    let batch_count = count_rows
                        .first()
                        .and_then(|r| r.first())
                        .and_then(SqlValue::as_i64)
                        .unwrap_or(0);
                    if batch_count >= self.config.limits.max_read_batches_per_tab as i64 {
                        return Err(MailboxError::QuotaExceeded {
                            limit: "max_read_batches_per_tab".into(),
                            message: "read key batch quota reached".into(),
                        });
                    }
                }

                let waiting_rows = engine.query(
                    "SELECT message_id FROM mail_messages
                     WHERE profile_id = ?1 AND to_tab_id = ?2 AND state = 'waiting'
                     ORDER BY seq ASC LIMIT ?3",
                    &[
                        SqlValue::Text(caller.profile_id.clone()),
                        SqlValue::Text(norm_reader.clone()),
                        SqlValue::Integer(limit as i64),
                    ],
                )?;

                let mut letters = Vec::with_capacity(waiting_rows.len());
                let mut ordered_ids = Vec::with_capacity(waiting_rows.len());

                for row in waiting_rows {
                    let mid = req_text(&row, 0, "mail_messages")?;
                    let body_opt = load_body(engine, &mid)?;
                    let Some(body) = body_opt else {
                        return Err(MailboxError::Corrupt {
                            message: format!("missing body row for waiting message '{mid}'"),
                        });
                    };
                    engine.execute(
                        "UPDATE mail_messages SET state = 'read', read_at_ms = ?1 WHERE message_id = ?2 AND state = 'waiting'",
                        &[SqlValue::Integer(now_ms), SqlValue::Text(mid.clone())],
                    )?;
                    let summary = load_message_summary(engine, &mid)?;
                    ordered_ids.push(mid);
                    letters.push(LetterView {
                        summary,
                        body_utf8: Some(body),
                        body_purged: false,
                        body_status: BodyStatus::Available,
                        bell_warning: None,
                    });
                }

                if let Some(k) = key {
                    let ids_json = serde_json::to_string(&ordered_ids).map_err(|e| {
                        MailboxError::Io {
                            message: format!("serialize read batch: {e}"),
                        }
                    })?;
                    engine.execute(
                        "INSERT INTO mail_read_batches (reader_tab_id, read_key, profile_id, scope_digest, request_limit, ordered_message_ids_json, created_at_ms, expires_at_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        &[
                            SqlValue::Text(norm_reader.clone()),
                            SqlValue::Text(k.into()),
                            SqlValue::Text(caller.profile_id.clone()),
                            SqlValue::Text(scope_digest.clone()),
                            SqlValue::Integer(limit as i64),
                            SqlValue::Text(ids_json),
                            SqlValue::Integer(now_ms),
                            SqlValue::Integer(
                                now_ms.saturating_add(self.config.retention.metadata_retention_ms),
                            ),
                        ],
                    )?;
                }

                Ok(ReadBatchResult {
                    letters,
                    replayed: false,
                    read_key: key.map(str::to_owned),
                    bell_warning: None,
                })
            },
            |engine| {
                let Some(k) = key else {
                    return Ok(None);
                };
                load_read_batch_verified(
                    engine,
                    &caller.profile_id,
                    &norm_reader,
                    k,
                    &scope_digest,
                    limit,
                    false,
                )
            },
        )?;
        res.bell_warning = bell_warning;
        Ok(res)
    }

    pub fn reopen(
        &self,
        caller: &CallerIdentity,
        message_id: &str,
    ) -> Result<LetterView, MailboxError> {
        self.reopen_with_wait(&self.default_wait(), None, caller, message_id)
    }

    pub(crate) fn reopen_with_wait(
        &self,
        wait: &LockWait,
        reverify: Option<&CallerCheck<'_>>,
        caller: &CallerIdentity,
        message_id: &str,
    ) -> Result<LetterView, MailboxError> {
        validate_non_empty("message_id", message_id)?;
        let norm_caller = normalize_tab_id(&caller.tab_id);
        let (mut view, bell_warning) = self.run_tx_with_wait(
            wait,
            reverify,
            caller,
            |_| false,
            |engine, _| {
                self.verify_caller(engine, caller, true)?;
                let summary = load_message_summary(engine, message_id)?;
                if summary.profile_id != caller.profile_id
                    || (summary.from_tab_id != norm_caller && summary.to_tab_id != norm_caller)
                {
                    return Err(MailboxError::Forbidden {
                        message: "caller is not a participant in this letter".into(),
                    });
                }
                if summary.to_tab_id == norm_caller && summary.state == LetterState::Waiting {
                    return Err(MailboxError::Forbidden {
                        message: "recipient must claim unread mail with read before reopening"
                            .into(),
                    });
                }
                if summary.state != LetterState::Read && summary.from_tab_id != norm_caller {
                    return Err(MailboxError::Conflict {
                        message: format!(
                            "cannot reopen letter in state '{}'",
                            summary.state.as_str()
                        ),
                    });
                }
                if summary.body_purged {
                    Ok(LetterView {
                        summary,
                        body_utf8: None,
                        body_purged: true,
                        body_status: BodyStatus::Purged,
                        bell_warning: None,
                    })
                } else {
                    let body =
                        load_body(engine, message_id)?.ok_or_else(|| MailboxError::Corrupt {
                            message: format!(
                                "missing body row for non-purged message '{message_id}'"
                            ),
                        })?;
                    Ok(LetterView {
                        summary,
                        body_utf8: Some(body),
                        body_purged: false,
                        body_status: BodyStatus::Available,
                        bell_warning: None,
                    })
                }
            },
        )?;
        view.bell_warning = bell_warning;
        Ok(view)
    }

    pub fn addresses(&self, caller: &CallerIdentity) -> Result<Vec<AddressInfo>, MailboxError> {
        self.addresses_with_wait(&self.default_wait(), None, caller)
    }

    pub(crate) fn addresses_with_wait(
        &self,
        wait: &LockWait,
        reverify: Option<&CallerCheck<'_>>,
        caller: &CallerIdentity,
    ) -> Result<Vec<AddressInfo>, MailboxError> {
        let (addrs, _) = self.run_tx_with_wait(
            wait,
            reverify,
            caller,
            |_| false,
            |engine, _| {
                self.verify_caller(engine, caller, false)?;
                let rows = engine.query(
                    "SELECT tab_id, profile_id, workspace, name, numeric_session_id, state, rev
                     FROM mail_routes WHERE profile_id = ?1 ORDER BY workspace, name, tab_id",
                    &[SqlValue::Text(caller.profile_id.clone())],
                )?;
                let mut out = Vec::with_capacity(rows.len());
                for row in &rows {
                    let r = parse_route_row(row)?;
                    out.push(AddressInfo {
                        tab_id: r.tab_id,
                        workspace: r.workspace,
                        name: r.name,
                        state: r.state,
                    });
                }
                Ok(out)
            },
        )?;
        Ok(addrs)
    }

    pub fn raw_table_count(&self, table: &str) -> Result<i64, MailboxError> {
        let allowed = match table {
            "mail_meta" | "mail_profiles" | "mail_routes" | "mail_messages" | "mail_bodies"
            | "mail_send_keys" | "mail_read_batches" => table,
            _ => {
                return Err(MailboxError::InvalidInput {
                    message: format!("unknown table '{table}'"),
                });
            }
        };
        let rows = self
            .handle
            .with_engine_checked(verify_mail_meta, |engine| {
                engine.query(&format!("SELECT COUNT(*) FROM {allowed}"), &[])
            })?;
        Ok(rows
            .first()
            .and_then(|r| r.first())
            .and_then(SqlValue::as_i64)
            .unwrap_or(0))
    }
}

fn map_and_stash_lossy(slot: &Mutex<Option<MailboxError>>, err: MailboxError) -> StoreError {
    match &err {
        MailboxError::Busy { message } => StoreError::Busy(message.clone()),
        MailboxError::Cancelled { message } => StoreError::Cancelled(message.clone()),
        MailboxError::Corrupt { message } => StoreError::Corrupt(message.clone()),
        MailboxError::IncompatibleFormat { message } => {
            StoreError::IncompatibleFormat(message.clone())
        }
        MailboxError::Forbidden { message } => StoreError::Forbidden(message.clone()),
        MailboxError::Conflict { message } => StoreError::Conflict(message.clone()),
        MailboxError::OutcomeUnknown { message } => StoreError::OutcomeUnknown(message.clone()),
        MailboxError::PostCommit { cause } => {
            StoreError::post_commit(map_and_stash_lossy(slot, *cause.clone()))
        }
        MailboxError::Unsupported { message } => StoreError::Unsupported(message.clone()),
        MailboxError::Io { message } => StoreError::Io(message.clone()),
        MailboxError::Storage { message } => StoreError::Storage(message.clone()),
        MailboxError::InvalidInput { message } => StoreError::InvalidInput(message.clone()),
        MailboxError::Unimplemented { message } => StoreError::Unimplemented(message.clone()),
        MailboxError::NotFound { .. }
        | MailboxError::AmbiguousTarget { .. }
        | MailboxError::QuotaExceeded { .. } => {
            let msg = err.to_string();
            *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(err);
            StoreError::Conflict(msg)
        }
    }
}

fn profile_is_active(engine: &mut dyn SqlEngine, profile_id: &str) -> Result<bool, MailboxError> {
    let rows = engine.query(
        "SELECT active FROM mail_profiles WHERE profile_id = ?1",
        &[SqlValue::Text(profile_id.into())],
    )?;
    Ok(rows
        .first()
        .and_then(|r| r.first())
        .and_then(SqlValue::as_i64)
        == Some(1))
}

fn parse_route_row(row: &[SqlValue]) -> Result<RouteInfo, MailboxError> {
    let state_raw = req_text(row, 5, "mail_routes")?;
    let state = RouteState::parse(&state_raw).ok_or_else(|| MailboxError::Corrupt {
        message: format!("unknown route state '{state_raw}'"),
    })?;
    Ok(RouteInfo {
        tab_id: req_text(row, 0, "mail_routes")?,
        profile_id: req_text(row, 1, "mail_routes")?,
        workspace: req_text(row, 2, "mail_routes")?,
        name: req_text(row, 3, "mail_routes")?,
        numeric_session_id: row.get(4).and_then(opt_i64),
        state,
        rev: req_i64(row, 6, "mail_routes")?,
        bell_warning: None,
    })
}

fn load_route(engine: &mut dyn SqlEngine, tab_id: &str) -> Result<Option<RouteInfo>, MailboxError> {
    let rows = engine.query(
        "SELECT tab_id, profile_id, workspace, name, numeric_session_id, state, rev
         FROM mail_routes WHERE tab_id = ?1",
        &[SqlValue::Text(tab_id.into())],
    )?;
    match rows.first() {
        Some(row) => parse_route_row(row).map(Some),
        None => Ok(None),
    }
}

fn resolve_route_by_id(
    engine: &mut dyn SqlEngine,
    profile_id: &str,
    tab_id: &str,
) -> Result<RouteInfo, MailboxError> {
    let normalized = normalize_tab_id(tab_id);
    let route = load_route(engine, &normalized)?.ok_or_else(|| MailboxError::NotFound {
        message: format!("unknown destination tab '{normalized}'"),
    })?;
    if route.profile_id != profile_id {
        return Err(MailboxError::Forbidden {
            message: "cross-profile messaging is disabled".into(),
        });
    }
    Ok(route)
}

fn resolve_destination(
    engine: &mut dyn SqlEngine,
    profile_id: &str,
    target: &str,
) -> Result<RouteInfo, MailboxError> {
    if looks_like_uuid(target) {
        return resolve_route_by_id(engine, profile_id, target);
    }

    let rows = engine.query(
        "SELECT tab_id, profile_id, workspace, name, numeric_session_id, state, rev
         FROM mail_routes WHERE profile_id = ?1 ORDER BY tab_id",
        &[SqlValue::Text(profile_id.into())],
    )?;
    let all: Vec<RouteInfo> = rows
        .iter()
        .map(|r| parse_route_row(r))
        .collect::<Result<_, _>>()?;
    let exact: Vec<RouteInfo> = all.iter().filter(|r| r.name == target).cloned().collect();
    let matches = if !exact.is_empty() {
        exact
    } else if let Some((ws, name)) = target.split_once(':') {
        all.into_iter()
            .filter(|r| r.workspace == ws && r.name == name)
            .collect()
    } else {
        Vec::new()
    };

    match matches.len() {
        0 => Err(MailboxError::NotFound {
            message: format!("unknown destination '{target}'"),
        }),
        1 => Ok(matches.into_iter().next().expect("len == 1")),
        _ => Err(MailboxError::AmbiguousTarget {
            target: target.to_owned(),
            candidates: matches,
        }),
    }
}

fn check_send_key(
    engine: &mut dyn SqlEngine,
    expect: &SendKeyExpect<'_>,
) -> Result<Option<String>, MailboxError> {
    let rows = engine.query(
        "SELECT profile_id, target_raw, resolved_to_tab_id, reply_to_id, wants_answer, message_id, request_fingerprint
         FROM mail_send_keys
         WHERE from_tab_id = ?1 AND op_kind = ?2 AND idempotency_key = ?3",
        &[
            SqlValue::Text(expect.from_tab_id.into()),
            SqlValue::Text(expect.op_kind.as_str().into()),
            SqlValue::Text(expect.key.into()),
        ],
    )?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let stored_profile = req_text(row, 0, "mail_send_keys")?;
    let stored_target_raw = req_text(row, 1, "mail_send_keys")?;
    let stored_resolved_to = req_text(row, 2, "mail_send_keys")?;
    let stored_reply_to = row.get(3).and_then(opt_text);
    let stored_wants_answer = req_i64(row, 4, "mail_send_keys")? != 0;
    let mid = req_text(row, 5, "mail_send_keys")?;
    let stored_fp = row.get(6).and_then(opt_text);

    if stored_profile != expect.profile_id {
        return Err(MailboxError::Forbidden {
            message: "idempotency key belongs to another profile".into(),
        });
    }
    if stored_target_raw != expect.target_raw
        || stored_reply_to.as_deref() != expect.reply_to_id
        || stored_wants_answer != expect.wants_answer
    {
        return Err(MailboxError::Conflict {
            message: "idempotency key already used with different request scope".into(),
        });
    }
    let summary = load_message_summary(engine, &mid)?;
    if summary.profile_id != expect.profile_id
        || summary.from_tab_id != expect.from_tab_id
        || summary.to_tab_id != stored_resolved_to
    {
        return Err(MailboxError::Forbidden {
            message: "idempotency key participant mismatch".into(),
        });
    }
    if let Some(existing_fp) = stored_fp {
        if existing_fp != expect.fingerprint {
            return Err(MailboxError::Conflict {
                message: "idempotency key already used with different request payload".into(),
            });
        }
    }
    Ok(Some(mid))
}

fn load_read_batch_verified(
    engine: &mut dyn SqlEngine,
    profile_id: &str,
    reader_tab_id: &str,
    read_key: &str,
    scope_digest: &str,
    limit: usize,
    replayed: bool,
) -> Result<Option<ReadBatchResult>, MailboxError> {
    let existing = engine.query(
        "SELECT profile_id, scope_digest, request_limit, ordered_message_ids_json
         FROM mail_read_batches WHERE reader_tab_id = ?1 AND read_key = ?2",
        &[
            SqlValue::Text(reader_tab_id.into()),
            SqlValue::Text(read_key.into()),
        ],
    )?;
    let Some(row) = existing.first() else {
        return Ok(None);
    };
    let stored_profile = req_text(row, 0, "mail_read_batches")?;
    let stored_scope = req_text(row, 1, "mail_read_batches")?;
    let stored_limit = req_i64(row, 2, "mail_read_batches")?;
    if stored_profile != profile_id {
        return Err(MailboxError::Forbidden {
            message: "read key belongs to another profile".into(),
        });
    }
    if stored_scope != scope_digest || stored_limit != limit as i64 {
        return Err(MailboxError::Conflict {
            message: "read key already used with different scope or limit".into(),
        });
    }
    let ids_json = req_text(row, 3, "mail_read_batches")?;
    let ids: Vec<String> = serde_json::from_str(&ids_json).map_err(|e| MailboxError::Corrupt {
        message: format!("corrupt read batch ids: {e}"),
    })?;
    let mut letters = Vec::with_capacity(ids.len());
    for mid in ids {
        match load_message_summary(engine, &mid) {
            Ok(summary) => {
                if summary.profile_id != profile_id || summary.to_tab_id != reader_tab_id {
                    return Err(MailboxError::Forbidden {
                        message: "read batch participant mismatch".into(),
                    });
                }
                if summary.body_purged {
                    letters.push(LetterView {
                        summary,
                        body_utf8: None,
                        body_purged: true,
                        body_status: BodyStatus::Purged,
                        bell_warning: None,
                    });
                } else {
                    let body = load_body(engine, &mid)?.ok_or_else(|| MailboxError::Corrupt {
                        message: format!("missing body row for non-purged message '{mid}'"),
                    })?;
                    letters.push(LetterView {
                        summary,
                        body_utf8: Some(body),
                        body_purged: false,
                        body_status: BodyStatus::Available,
                        bell_warning: None,
                    });
                }
            }
            Err(MailboxError::NotFound { .. }) => {
                letters.push(LetterView {
                    summary: LetterSummary {
                        seq: 0,
                        message_id: mid,
                        thread_id: String::new(),
                        reply_to_id: None,
                        profile_id: profile_id.to_owned(),
                        from_tab_id: String::new(),
                        to_tab_id: reader_tab_id.to_owned(),
                        from_name_snapshot: String::new(),
                        to_name_snapshot: String::new(),
                        wants_answer: false,
                        state: LetterState::Expired,
                        answered: false,
                        reply_count: 0,
                        body_purged: true,
                        created_at_ms: 0,
                        read_at_ms: None,
                        withdrawn_at_ms: None,
                        expired_at_ms: None,
                        body_purged_at_ms: None,
                    },
                    body_utf8: None,
                    body_purged: true,
                    body_status: BodyStatus::MetadataRemoved,
                    bell_warning: None,
                });
            }
            Err(err) => return Err(err),
        }
    }
    Ok(Some(ReadBatchResult {
        letters,
        replayed,
        read_key: Some(read_key.to_owned()),
        bell_warning: None,
    }))
}

fn enforce_send_quotas(
    engine: &mut dyn SqlEngine,
    profile_id: &str,
    from_tab_id: &str,
    to_tab_id: &str,
    now_ms: i64,
    limits: &MailboxLimits,
) -> Result<(), MailboxError> {
    let unread_rows = engine.query(
        "SELECT COUNT(*) FROM mail_messages WHERE profile_id = ?1 AND to_tab_id = ?2 AND state = 'waiting'",
        &[
            SqlValue::Text(profile_id.into()),
            SqlValue::Text(to_tab_id.into()),
        ],
    )?;
    let unread = unread_rows
        .first()
        .and_then(|r| r.first())
        .and_then(SqlValue::as_i64)
        .unwrap_or(0);
    if unread >= limits.max_unread_per_tab as i64 {
        return Err(MailboxError::QuotaExceeded {
            limit: "max_unread_per_tab".into(),
            message: format!(
                "recipient has {} unread messages (limit {})",
                unread, limits.max_unread_per_tab
            ),
        });
    }

    let window_start = now_ms.saturating_sub(60_000);
    let rate_rows = engine.query(
        "SELECT COUNT(*) FROM mail_messages WHERE profile_id = ?1 AND from_tab_id = ?2 AND created_at_ms >= ?3",
        &[
            SqlValue::Text(profile_id.into()),
            SqlValue::Text(from_tab_id.into()),
            SqlValue::Integer(window_start),
        ],
    )?;
    let recent = rate_rows
        .first()
        .and_then(|r| r.first())
        .and_then(SqlValue::as_i64)
        .unwrap_or(0);
    if recent >= limits.max_sends_per_minute as i64 {
        return Err(MailboxError::QuotaExceeded {
            limit: "max_sends_per_minute".into(),
            message: format!(
                "sender reached {} sends/minute limit",
                limits.max_sends_per_minute
            ),
        });
    }
    Ok(())
}

fn count_thread_messages(engine: &mut dyn SqlEngine, thread_id: &str) -> Result<i64, MailboxError> {
    let rows = engine.query(
        "SELECT COUNT(*) FROM mail_messages WHERE thread_id = ?1",
        &[SqlValue::Text(thread_id.into())],
    )?;
    Ok(rows
        .first()
        .and_then(|r| r.first())
        .and_then(SqlValue::as_i64)
        .unwrap_or(0))
}

fn load_body(engine: &mut dyn SqlEngine, message_id: &str) -> Result<Option<String>, MailboxError> {
    let rows = engine.query(
        "SELECT body_utf8 FROM mail_bodies WHERE message_id = ?1",
        &[SqlValue::Text(message_id.into())],
    )?;
    Ok(rows
        .first()
        .and_then(|r| r.first())
        .and_then(SqlValue::as_text)
        .map(str::to_owned))
}

fn load_message_summary(
    engine: &mut dyn SqlEngine,
    message_id: &str,
) -> Result<LetterSummary, MailboxError> {
    let rows = engine.query(
        "SELECT seq, message_id, thread_id, reply_to_id, profile_id, from_tab_id, to_tab_id,
                from_name_snapshot, to_name_snapshot, wants_answer, state, created_at_ms,
                read_at_ms, withdrawn_at_ms, expired_at_ms, body_purged_at_ms
         FROM mail_messages WHERE message_id = ?1",
        &[SqlValue::Text(message_id.into())],
    )?;
    let Some(row) = rows.first() else {
        return Err(MailboxError::NotFound {
            message: format!("unknown message '{message_id}'"),
        });
    };
    let state_raw = req_text(row, 10, "mail_messages")?;
    let state = LetterState::parse(&state_raw).ok_or_else(|| MailboxError::Corrupt {
        message: format!("unknown letter state '{state_raw}'"),
    })?;
    let reply_rows = engine.query(
        "SELECT COUNT(*) FROM mail_messages WHERE reply_to_id = ?1 AND state <> 'withdrawn'",
        &[SqlValue::Text(message_id.into())],
    )?;
    let reply_count = reply_rows
        .first()
        .and_then(|r| r.first())
        .and_then(SqlValue::as_i64)
        .unwrap_or(0);
    let body_purged_at_ms = row.get(15).and_then(opt_i64);
    Ok(LetterSummary {
        seq: req_i64(row, 0, "mail_messages")?,
        message_id: req_text(row, 1, "mail_messages")?,
        thread_id: req_text(row, 2, "mail_messages")?,
        reply_to_id: row.get(3).and_then(opt_text),
        profile_id: req_text(row, 4, "mail_messages")?,
        from_tab_id: req_text(row, 5, "mail_messages")?,
        to_tab_id: req_text(row, 6, "mail_messages")?,
        from_name_snapshot: req_text(row, 7, "mail_messages")?,
        to_name_snapshot: req_text(row, 8, "mail_messages")?,
        wants_answer: req_i64(row, 9, "mail_messages")? != 0,
        state,
        answered: reply_count > 0,
        reply_count,
        body_purged: body_purged_at_ms.is_some(),
        created_at_ms: req_i64(row, 11, "mail_messages")?,
        read_at_ms: row.get(12).and_then(opt_i64),
        withdrawn_at_ms: row.get(13).and_then(opt_i64),
        expired_at_ms: row.get(14).and_then(opt_i64),
        body_purged_at_ms,
    })
}

fn compute_thread_last_active_reply(
    engine: &mut dyn SqlEngine,
    profile_id: Option<&str>,
) -> Result<HashMap<String, i64>, StoreError> {
    let rows = match profile_id {
        Some(pid) => engine.query(
            "SELECT thread_id, created_at_ms FROM mail_messages WHERE profile_id = ?1 AND reply_to_id IS NOT NULL AND state <> 'withdrawn'",
            &[SqlValue::Text(pid.into())],
        )?,
        None => engine.query(
            "SELECT thread_id, created_at_ms FROM mail_messages WHERE reply_to_id IS NOT NULL AND state <> 'withdrawn'",
            &[],
        )?,
    };
    let mut map: HashMap<String, i64> = HashMap::new();
    for row in rows {
        let th = req_text_s(&row, 0, "mail_messages")?;
        let ts = req_i64_s(&row, 1, "mail_messages")?;
        map.entry(th)
            .and_modify(|cur| *cur = (*cur).max(ts))
            .or_insert(ts);
    }
    Ok(map)
}

fn collect_expired_read_batches(
    engine: &mut dyn SqlEngine,
    now_ms: i64,
    profile_id: Option<&str>,
) -> Result<Vec<(String, String)>, StoreError> {
    let rows = match profile_id {
        Some(pid) => engine.query(
            "SELECT reader_tab_id, read_key, ordered_message_ids_json, expires_at_ms
             FROM mail_read_batches WHERE profile_id = ?1",
            &[SqlValue::Text(pid.into())],
        )?,
        None => engine.query(
            "SELECT reader_tab_id, read_key, ordered_message_ids_json, expires_at_ms
             FROM mail_read_batches",
            &[],
        )?,
    };
    let mut expired = Vec::new();
    for row in rows {
        let reader_tab_id = req_text_s(&row, 0, "mail_read_batches")?;
        let read_key = req_text_s(&row, 1, "mail_read_batches")?;
        let ids_json = req_text_s(&row, 2, "mail_read_batches")?;
        let expires_at_ms = req_i64_s(&row, 3, "mail_read_batches")?;
        let ids: Vec<String> = serde_json::from_str(&ids_json)
            .map_err(|e| StoreError::Corrupt(format!("corrupt read batch ids: {e}")))?;
        if ids.is_empty() {
            if expires_at_ms <= now_ms {
                expired.push((reader_tab_id, read_key));
            }
            continue;
        }
        // Non-empty batches stay replayable until the last member message's metadata expires.
        let mut any_alive = false;
        for mid in &ids {
            let exists = engine.query(
                "SELECT 1 FROM mail_messages WHERE message_id = ?1 LIMIT 1",
                &[SqlValue::Text(mid.clone())],
            )?;
            if !exists.is_empty() {
                any_alive = true;
                break;
            }
        }
        if !any_alive {
            expired.push((reader_tab_id, read_key));
        }
    }
    Ok(expired)
}

fn has_pending_retention(
    engine: &mut dyn SqlEngine,
    now_ms: i64,
    retention: &RetentionPolicy,
    profile_id: Option<&str>,
) -> Result<bool, StoreError> {
    let unread_cutoff = now_ms.saturating_sub(retention.unread_ttl_ms);
    let expiring = match profile_id {
        Some(pid) => engine.query(
            "SELECT COUNT(*) FROM mail_messages WHERE profile_id = ?1 AND state = 'waiting' AND created_at_ms <= ?2",
            &[SqlValue::Text(pid.into()), SqlValue::Integer(unread_cutoff)],
        )?,
        None => engine.query(
            "SELECT COUNT(*) FROM mail_messages WHERE state = 'waiting' AND created_at_ms <= ?1",
            &[SqlValue::Integer(unread_cutoff)],
        )?,
    };
    if expiring
        .first()
        .and_then(|r| r.first())
        .and_then(SqlValue::as_i64)
        .unwrap_or(0)
        > 0
    {
        return Ok(true);
    }

    let thread_last_reply: BTreeMap<String, i64> =
        compute_thread_last_active_reply(engine, profile_id)?
            .into_iter()
            .collect();
    let read_candidates = match profile_id {
        Some(pid) => engine.query(
            "SELECT thread_id, read_at_ms, created_at_ms
             FROM mail_messages WHERE profile_id = ?1 AND state = 'read' AND body_purged_at_ms IS NULL",
            &[SqlValue::Text(pid.into())],
        )?,
        None => engine.query(
            "SELECT thread_id, read_at_ms, created_at_ms
             FROM mail_messages WHERE state = 'read' AND body_purged_at_ms IS NULL",
            &[],
        )?,
    };
    for row in read_candidates {
        let th = req_text_s(&row, 0, "mail_messages")?;
        let first_read =
            row.get(1)
                .and_then(opt_i64)
                .unwrap_or(req_i64_s(&row, 2, "mail_messages")?);
        let anchor = thread_last_reply
            .get(&th)
            .copied()
            .map_or(first_read, |last_reply| first_read.max(last_reply));
        if now_ms >= anchor.saturating_add(retention.read_after_thread_last_ms) {
            return Ok(true);
        }
    }

    let dead_rows = match profile_id {
        Some(pid) => engine.query(
            "SELECT COUNT(*) FROM mail_messages WHERE profile_id = ?1 AND metadata_expires_at_ms IS NOT NULL AND metadata_expires_at_ms <= ?2",
            &[SqlValue::Text(pid.into()), SqlValue::Integer(now_ms)],
        )?,
        None => engine.query(
            "SELECT COUNT(*) FROM mail_messages WHERE metadata_expires_at_ms IS NOT NULL AND metadata_expires_at_ms <= ?1",
            &[SqlValue::Integer(now_ms)],
        )?,
    };
    if dead_rows
        .first()
        .and_then(|r| r.first())
        .and_then(SqlValue::as_i64)
        .unwrap_or(0)
        > 0
    {
        return Ok(true);
    }

    let exp_keys = match profile_id {
        Some(pid) => engine.query(
            "SELECT COUNT(*) FROM mail_send_keys WHERE profile_id = ?1 AND expires_at_ms IS NOT NULL AND expires_at_ms <= ?2",
            &[SqlValue::Text(pid.into()), SqlValue::Integer(now_ms)],
        )?,
        None => engine.query(
            "SELECT COUNT(*) FROM mail_send_keys WHERE expires_at_ms IS NOT NULL AND expires_at_ms <= ?1",
            &[SqlValue::Integer(now_ms)],
        )?,
    };
    if exp_keys
        .first()
        .and_then(|r| r.first())
        .and_then(SqlValue::as_i64)
        .unwrap_or(0)
        > 0
    {
        return Ok(true);
    }

    Ok(!collect_expired_read_batches(engine, now_ms, profile_id)?.is_empty())
}

fn enforce_retention(
    engine: &mut dyn SqlEngine,
    now_ms: i64,
    retention: &RetentionPolicy,
    profile_id: Option<&str>,
) -> Result<bool, StoreError> {
    let mut changed = false;

    let unread_cutoff = now_ms.saturating_sub(retention.unread_ttl_ms);
    let expiring = match profile_id {
        Some(pid) => engine.query(
            "SELECT message_id FROM mail_messages WHERE profile_id = ?1 AND state = 'waiting' AND created_at_ms <= ?2",
            &[SqlValue::Text(pid.into()), SqlValue::Integer(unread_cutoff)],
        )?,
        None => engine.query(
            "SELECT message_id FROM mail_messages WHERE state = 'waiting' AND created_at_ms <= ?1",
            &[SqlValue::Integer(unread_cutoff)],
        )?,
    };
    let meta_exp = now_ms.saturating_add(retention.metadata_retention_ms);
    for row in expiring {
        let mid = req_text_s(&row, 0, "mail_messages")?;
        engine.execute(
            "UPDATE mail_messages SET state = 'expired', expired_at_ms = ?1, body_purged_at_ms = ?1, metadata_expires_at_ms = ?2 WHERE message_id = ?3",
            &[
                SqlValue::Integer(now_ms),
                SqlValue::Integer(meta_exp),
                SqlValue::Text(mid.clone()),
            ],
        )?;
        engine.execute(
            "DELETE FROM mail_bodies WHERE message_id = ?1",
            &[SqlValue::Text(mid.clone())],
        )?;
        engine.execute(
            "UPDATE mail_send_keys SET request_fingerprint = NULL, expires_at_ms = ?1 WHERE message_id = ?2",
            &[SqlValue::Integer(meta_exp), SqlValue::Text(mid)],
        )?;
        changed = true;
    }

    let thread_last_reply: BTreeMap<String, i64> =
        compute_thread_last_active_reply(engine, profile_id)?
            .into_iter()
            .collect();
    let read_candidates = match profile_id {
        Some(pid) => engine.query(
            "SELECT message_id, thread_id, read_at_ms, created_at_ms
             FROM mail_messages WHERE profile_id = ?1 AND state = 'read' AND body_purged_at_ms IS NULL",
            &[SqlValue::Text(pid.into())],
        )?,
        None => engine.query(
            "SELECT message_id, thread_id, read_at_ms, created_at_ms
             FROM mail_messages WHERE state = 'read' AND body_purged_at_ms IS NULL",
            &[],
        )?,
    };
    for row in read_candidates {
        let mid = req_text_s(&row, 0, "mail_messages")?;
        let th = req_text_s(&row, 1, "mail_messages")?;
        let first_read =
            row.get(2)
                .and_then(opt_i64)
                .unwrap_or(req_i64_s(&row, 3, "mail_messages")?);
        let anchor = thread_last_reply
            .get(&th)
            .copied()
            .map_or(first_read, |last_reply| first_read.max(last_reply));
        if now_ms >= anchor.saturating_add(retention.read_after_thread_last_ms) {
            engine.execute(
                "DELETE FROM mail_bodies WHERE message_id = ?1",
                &[SqlValue::Text(mid.clone())],
            )?;
            engine.execute(
                "UPDATE mail_messages SET body_purged_at_ms = ?1, metadata_expires_at_ms = ?2 WHERE message_id = ?3",
                &[
                    SqlValue::Integer(now_ms),
                    SqlValue::Integer(meta_exp),
                    SqlValue::Text(mid.clone()),
                ],
            )?;
            engine.execute(
                "UPDATE mail_send_keys SET request_fingerprint = NULL, expires_at_ms = ?1 WHERE message_id = ?2",
                &[SqlValue::Integer(meta_exp), SqlValue::Text(mid)],
            )?;
            changed = true;
        }
    }

    let dead_rows = match profile_id {
        Some(pid) => engine.query(
            "SELECT message_id FROM mail_messages WHERE profile_id = ?1 AND metadata_expires_at_ms IS NOT NULL AND metadata_expires_at_ms <= ?2",
            &[SqlValue::Text(pid.into()), SqlValue::Integer(now_ms)],
        )?,
        None => engine.query(
            "SELECT message_id FROM mail_messages WHERE metadata_expires_at_ms IS NOT NULL AND metadata_expires_at_ms <= ?1",
            &[SqlValue::Integer(now_ms)],
        )?,
    };
    for row in dead_rows {
        let mid = req_text_s(&row, 0, "mail_messages")?;
        engine.execute(
            "DELETE FROM mail_bodies WHERE message_id = ?1",
            &[SqlValue::Text(mid.clone())],
        )?;
        engine.execute(
            "DELETE FROM mail_send_keys WHERE message_id = ?1",
            &[SqlValue::Text(mid.clone())],
        )?;
        engine.execute(
            "DELETE FROM mail_messages WHERE message_id = ?1",
            &[SqlValue::Text(mid)],
        )?;
        changed = true;
    }

    let exp_keys = match profile_id {
        Some(pid) => engine.query(
            "SELECT COUNT(*) FROM mail_send_keys WHERE profile_id = ?1 AND expires_at_ms IS NOT NULL AND expires_at_ms <= ?2",
            &[SqlValue::Text(pid.into()), SqlValue::Integer(now_ms)],
        )?,
        None => engine.query(
            "SELECT COUNT(*) FROM mail_send_keys WHERE expires_at_ms IS NOT NULL AND expires_at_ms <= ?1",
            &[SqlValue::Integer(now_ms)],
        )?,
    };
    let exp_key_count = exp_keys
        .first()
        .and_then(|r| r.first())
        .and_then(SqlValue::as_i64)
        .unwrap_or(0);
    if exp_key_count > 0 {
        match profile_id {
            Some(pid) => engine.execute(
                "DELETE FROM mail_send_keys WHERE profile_id = ?1 AND expires_at_ms IS NOT NULL AND expires_at_ms <= ?2",
                &[SqlValue::Text(pid.into()), SqlValue::Integer(now_ms)],
            )?,
            None => engine.execute(
                "DELETE FROM mail_send_keys WHERE expires_at_ms IS NOT NULL AND expires_at_ms <= ?1",
                &[SqlValue::Integer(now_ms)],
            )?,
        }
        changed = true;
    }

    for (reader_tab_id, read_key) in collect_expired_read_batches(engine, now_ms, profile_id)? {
        engine.execute(
            "DELETE FROM mail_read_batches WHERE reader_tab_id = ?1 AND read_key = ?2",
            &[SqlValue::Text(reader_tab_id), SqlValue::Text(read_key)],
        )?;
        changed = true;
    }

    Ok(changed)
}
