//! Authoritative mailbox store layered over `crate::local_store`.
//!
//! Batch 1 implements private initialization, reopen, schema verification,
//! route binding/rename/close, profile isolation, capability probing, and
//! raw table counting. Message operations (`send`/`list`/`read`/`reopen`/
//! `reply`/`status`/`withdraw`) remain `Unimplemented` for the next TDD round.

use std::sync::Arc;

use crate::local_store::{
    CancelFlag, Clock, EngineCapabilities, FormatMarker as SharedFormatMarker, LockWait, SqlEngine,
    SqlValue, StoreError, StoreHandle, StoreSpec,
};

use super::foundation::{adapt_fault_hook, FaultHook, BELL_FILE, DB_FILE, FORMAT_FILE, LOCK_FILE};
use super::types::{
    AddressInfo, CallerIdentity, CallerKind, LetterSummary, LetterView, MailboxConfig,
    MailboxError, ReadBatchResult, ReplyResult, RouteInfo, RouteState, SendResult, StatusResult,
    WithdrawResult, CURRENT_SCHEMA_VERSION, CURRENT_WRITER_VERSION,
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
    let channel = req_text(row, 0, "mail_meta")?;
    let eng = req_text(row, 1, "mail_meta")?;
    let db_id = req_text(row, 2, "mail_meta")?;
    let schema_v = req_i64(row, 3, "mail_meta")?;
    let min_v = req_i64(row, 4, "mail_meta")?;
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

fn req_text(row: &[SqlValue], idx: usize, ctx: &str) -> Result<String, StoreError> {
    row.get(idx)
        .and_then(SqlValue::as_text)
        .map(str::to_owned)
        .ok_or_else(|| StoreError::Corrupt(format!("missing text column {idx} in {ctx}")))
}

fn req_i64(row: &[SqlValue], idx: usize, ctx: &str) -> Result<i64, StoreError> {
    row.get(idx)
        .and_then(SqlValue::as_i64)
        .ok_or_else(|| StoreError::Corrupt(format!("missing integer column {idx} in {ctx}")))
}

fn normalize_tab_id(raw: &str) -> Result<String, StoreError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(StoreError::InvalidInput("invalid tab_id".into()));
    }
    Ok(trimmed)
}

fn normalize_profile_id(raw: &str) -> Result<String, StoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(StoreError::InvalidInput("invalid profile_id".into()));
    }
    Ok(trimmed.to_owned())
}

fn ensure_profile_row(
    db: &mut dyn SqlEngine,
    profile_id: &str,
    now_ms: i64,
) -> Result<(), StoreError> {
    let rows = db.query(
        "SELECT active, rev FROM mail_profiles WHERE profile_id = ?1",
        &[SqlValue::Text(profile_id.to_owned())],
    )?;
    if let Some(row) = rows.first() {
        let active = req_i64(row, 0, "mail_profiles")?;
        if active == 0 {
            return Err(StoreError::Forbidden("profile is deactivated".into()));
        }
        return Ok(());
    }
    db.execute(
        "INSERT INTO mail_profiles (profile_id, active, rev, updated_at_ms) VALUES (?1, 1, 1, ?2)",
        &[
            SqlValue::Text(profile_id.to_owned()),
            SqlValue::Integer(now_ms),
        ],
    )
}

#[derive(Clone)]
pub struct MailboxStore {
    config: MailboxConfig,
    clock: Arc<dyn Clock>,
    fault: Option<FaultHook>,
}

impl MailboxStore {
    fn handle(&self) -> StoreHandle {
        let base = StoreHandle::open_existing(
            store_spec(&self.config),
            self.clock.clone(),
            verify_mail_meta,
        )
        .expect("handle created only after init_new/open_existing");
        match &self.fault {
            Some(hook) => base.with_fault(adapt_fault_hook(hook.clone())),
            None => base,
        }
    }

    fn default_wait(&self) -> LockWait {
        LockWait::with_timeout(self.config.lock_timeout)
    }

    pub fn init_new(config: MailboxConfig, clock: Arc<dyn Clock>) -> Result<Self, MailboxError> {
        let _handle = StoreHandle::init_new(
            store_spec(&config),
            clock.clone(),
            SCHEMA_STATEMENTS,
            init_mail_meta,
            None,
        )?;
        Ok(Self {
            config,
            clock,
            fault: None,
        })
    }

    pub fn open_existing(
        config: MailboxConfig,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, MailboxError> {
        let _handle =
            StoreHandle::open_existing(store_spec(&config), clock.clone(), verify_mail_meta)?;
        Ok(Self {
            config,
            clock,
            fault: None,
        })
    }

    pub fn with_fault_hook(&self, hook: FaultHook) -> Self {
        Self {
            config: self.config.clone(),
            clock: self.clock.clone(),
            fault: Some(hook),
        }
    }

    pub fn with_request_cancel(&self, cancel: CancelFlag) -> ScopedMailboxStore<'_> {
        ScopedMailboxStore {
            store: self,
            cancel: Some(cancel),
        }
    }

    pub fn probe_capabilities(&self) -> Result<EngineCapabilities, MailboxError> {
        self.handle()
            .probe_capabilities(verify_mail_meta)
            .map_err(Into::into)
    }

    pub fn register_route(
        &self,
        profile_id: &str,
        tab_id: &str,
        workspace: &str,
        name: &str,
        numeric_session_id: Option<i64>,
    ) -> Result<RouteInfo, MailboxError> {
        let profile = normalize_profile_id(profile_id)?;
        let tab = normalize_tab_id(tab_id)?;
        let ws = workspace.trim().to_owned();
        let nm = name.trim().to_owned();
        if nm.is_empty() || nm.contains('\0') {
            return Err(MailboxError::InvalidInput {
                message: "route name must be non-empty".into(),
            });
        }
        let wait = self.default_wait();
        let outcome = self.handle().run_tx_reconcile_with_wait(
            &wait,
            verify_mail_meta,
            |db, now_ms| {
                ensure_profile_row(db, &profile, now_ms)?;
                let existing = db.query(
                    "SELECT profile_id, rev FROM mail_routes WHERE tab_id = ?1",
                    &[SqlValue::Text(tab.clone())],
                )?;
                let next_rev = if let Some(row) = existing.first() {
                    let bound_profile = req_text(row, 0, "mail_routes")?;
                    if bound_profile != profile {
                        return Err(StoreError::Forbidden(
                            "tab_id is permanently bound to another profile".into(),
                        ));
                    }
                    let rev = req_i64(row, 1, "mail_routes")?;
                    let next = rev + 1;
                    db.execute(
                        "UPDATE mail_routes
                         SET workspace = ?1, name = ?2, numeric_session_id = ?3,
                             state = 'open', rev = ?4, updated_at_ms = ?5
                         WHERE tab_id = ?6",
                        &[
                            SqlValue::Text(ws.clone()),
                            SqlValue::Text(nm.clone()),
                            numeric_session_id.map_or(SqlValue::Null, SqlValue::Integer),
                            SqlValue::Integer(next),
                            SqlValue::Integer(now_ms),
                            SqlValue::Text(tab.clone()),
                        ],
                    )?;
                    next
                } else {
                    db.execute(
                        "INSERT INTO mail_routes
                             (tab_id, profile_id, workspace, name, numeric_session_id, state, rev, updated_at_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5, 'open', 1, ?6)",
                        &[
                            SqlValue::Text(tab.clone()),
                            SqlValue::Text(profile.clone()),
                            SqlValue::Text(ws.clone()),
                            SqlValue::Text(nm.clone()),
                            numeric_session_id.map_or(SqlValue::Null, SqlValue::Integer),
                            SqlValue::Integer(now_ms),
                        ],
                    )?;
                    1
                };
                Ok((
                    RouteInfo {
                        tab_id: tab.clone(),
                        profile_id: profile.clone(),
                        workspace: ws.clone(),
                        name: nm.clone(),
                        numeric_session_id,
                        state: RouteState::Open,
                        rev: next_rev,
                        bell_warning: None,
                    },
                    true,
                ))
            },
            |_| Ok(None),
        )?;
        let mut info = outcome.value;
        info.bell_warning = outcome.bell_error;
        Ok(info)
    }

    pub fn rename_route(
        &self,
        profile_id: &str,
        tab_id: &str,
        workspace: &str,
        new_name: &str,
    ) -> Result<RouteInfo, MailboxError> {
        let profile = normalize_profile_id(profile_id)?;
        let tab = normalize_tab_id(tab_id)?;
        let ws = workspace.trim().to_owned();
        let nm = new_name.trim().to_owned();
        if nm.is_empty() || nm.contains('\0') {
            return Err(MailboxError::InvalidInput {
                message: "new route name must be non-empty".into(),
            });
        }
        let wait = self.default_wait();
        let outcome = self.handle().run_tx_reconcile_with_wait(
            &wait,
            verify_mail_meta,
            |db, now_ms| {
                let rows = db.query(
                    "SELECT profile_id, numeric_session_id, state, rev FROM mail_routes WHERE tab_id = ?1",
                    &[SqlValue::Text(tab.clone())],
                )?;
                let Some(row) = rows.first() else {
                    return Err(StoreError::Conflict("route not found".into()));
                };
                let bound_profile = req_text(row, 0, "mail_routes")?;
                if bound_profile != profile {
                    return Err(StoreError::Forbidden(
                        "route belongs to another profile".into(),
                    ));
                }
                let numeric_session_id = row.get(1).and_then(SqlValue::as_i64);
                let state_raw = req_text(row, 2, "mail_routes")?;
                let state = RouteState::parse(&state_raw)
                    .ok_or_else(|| StoreError::Corrupt("invalid route state".into()))?;
                let next_rev = req_i64(row, 3, "mail_routes")? + 1;
                db.execute(
                    "UPDATE mail_routes
                     SET workspace = ?1, name = ?2, rev = ?3, updated_at_ms = ?4
                     WHERE tab_id = ?5",
                    &[
                        SqlValue::Text(ws.clone()),
                        SqlValue::Text(nm.clone()),
                        SqlValue::Integer(next_rev),
                        SqlValue::Integer(now_ms),
                        SqlValue::Text(tab.clone()),
                    ],
                )?;
                Ok((
                    RouteInfo {
                        tab_id: tab.clone(),
                        profile_id: profile.clone(),
                        workspace: ws.clone(),
                        name: nm.clone(),
                        numeric_session_id,
                        state,
                        rev: next_rev,
                        bell_warning: None,
                    },
                    true,
                ))
            },
            |_| Ok(None),
        )?;
        let mut info = outcome.value;
        info.bell_warning = outcome.bell_error;
        Ok(info)
    }

    pub fn close_route(&self, profile_id: &str, tab_id: &str) -> Result<RouteInfo, MailboxError> {
        let profile = normalize_profile_id(profile_id)?;
        let tab = normalize_tab_id(tab_id)?;
        let wait = self.default_wait();
        let outcome = self.handle().run_tx_reconcile_with_wait(
            &wait,
            verify_mail_meta,
            |db, now_ms| {
                let rows = db.query(
                    "SELECT profile_id, workspace, name, numeric_session_id, rev FROM mail_routes WHERE tab_id = ?1",
                    &[SqlValue::Text(tab.clone())],
                )?;
                let Some(row) = rows.first() else {
                    return Err(StoreError::Conflict("route not found".into()));
                };
                let bound_profile = req_text(row, 0, "mail_routes")?;
                if bound_profile != profile {
                    return Err(StoreError::Forbidden(
                        "route belongs to another profile".into(),
                    ));
                }
                let workspace = req_text(row, 1, "mail_routes")?;
                let name = req_text(row, 2, "mail_routes")?;
                let numeric_session_id = row.get(3).and_then(SqlValue::as_i64);
                let next_rev = req_i64(row, 4, "mail_routes")? + 1;
                db.execute(
                    "UPDATE mail_routes SET state = 'closed', rev = ?1, updated_at_ms = ?2 WHERE tab_id = ?3",
                    &[
                        SqlValue::Integer(next_rev),
                        SqlValue::Integer(now_ms),
                        SqlValue::Text(tab.clone()),
                    ],
                )?;
                Ok((
                    RouteInfo {
                        tab_id: tab.clone(),
                        profile_id: profile.clone(),
                        workspace,
                        name,
                        numeric_session_id,
                        state: RouteState::Closed,
                        rev: next_rev,
                        bell_warning: None,
                    },
                    true,
                ))
            },
            |_| Ok(None),
        )?;
        let mut info = outcome.value;
        info.bell_warning = outcome.bell_error;
        Ok(info)
    }

    pub fn addresses(&self, caller: &CallerIdentity) -> Result<Vec<AddressInfo>, MailboxError> {
        if caller.channel != self.config.channel || caller.kind != CallerKind::Tab {
            return Err(MailboxError::Forbidden {
                message: "caller channel or kind is not authorized".into(),
            });
        }
        let profile = normalize_profile_id(&caller.profile_id)?;
        let _tab = normalize_tab_id(&caller.tab_id)?;
        self.handle()
            .with_engine_checked(verify_mail_meta, |db| {
                let rows = db.query(
                    "SELECT tab_id, workspace, name, state
                     FROM mail_routes
                     WHERE profile_id = ?1
                     ORDER BY tab_id",
                    &[SqlValue::Text(profile.clone())],
                )?;
                let mut out = Vec::with_capacity(rows.len());
                for row in rows {
                    let tab_id = req_text(&row, 0, "mail_routes")?;
                    let workspace = req_text(&row, 1, "mail_routes")?;
                    let name = req_text(&row, 2, "mail_routes")?;
                    let state_raw = req_text(&row, 3, "mail_routes")?;
                    let state = RouteState::parse(&state_raw)
                        .ok_or_else(|| StoreError::Corrupt("invalid route state".into()))?;
                    out.push(AddressInfo {
                        tab_id,
                        workspace,
                        name,
                        state,
                    });
                }
                Ok(out)
            })
            .map_err(Into::into)
    }

    pub fn raw_table_count(&self, table: &str) -> Result<i64, MailboxError> {
        if !REQUIRED_TABLES.contains(&table) {
            return Err(MailboxError::InvalidInput {
                message: format!("unknown mailbox table '{table}'"),
            });
        }
        let sql = format!("SELECT COUNT(*) FROM {table}");
        self.handle()
            .with_engine_checked(verify_mail_meta, |db| {
                let rows = db.query(&sql, &[])?;
                let row = rows
                    .first()
                    .ok_or_else(|| StoreError::Corrupt("count query returned no rows".into()))?;
                req_i64(row, 0, table)
            })
            .map_err(Into::into)
    }

    pub fn send(
        &self,
        _caller: &CallerIdentity,
        _to: &str,
        _body_utf8: &str,
        _wants_answer: bool,
        _key: Option<&str>,
    ) -> Result<SendResult, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::send is not implemented yet",
        ))
    }

    pub fn reply(
        &self,
        _caller: &CallerIdentity,
        _reply_to_id: &str,
        _body_utf8: &str,
        _wants_answer: bool,
        _key: Option<&str>,
    ) -> Result<ReplyResult, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::reply is not implemented yet",
        ))
    }

    pub fn status(
        &self,
        _caller: &CallerIdentity,
        _message_id: &str,
    ) -> Result<StatusResult, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::status is not implemented yet",
        ))
    }

    pub fn withdraw(
        &self,
        _caller: &CallerIdentity,
        _message_id: &str,
    ) -> Result<WithdrawResult, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::withdraw is not implemented yet",
        ))
    }

    pub fn list(
        &self,
        _caller: &CallerIdentity,
        _sent: bool,
        _limit: Option<usize>,
    ) -> Result<Vec<LetterSummary>, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::list is not implemented yet",
        ))
    }

    pub fn read(
        &self,
        _caller: &CallerIdentity,
        _limit: Option<usize>,
        _key: Option<&str>,
    ) -> Result<ReadBatchResult, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::read is not implemented yet",
        ))
    }

    pub fn reopen(
        &self,
        _caller: &CallerIdentity,
        _message_id: &str,
    ) -> Result<LetterView, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::reopen is not implemented yet",
        ))
    }
}

pub struct ScopedMailboxStore<'a> {
    store: &'a MailboxStore,
    #[allow(dead_code)]
    cancel: Option<CancelFlag>,
}

impl ScopedMailboxStore<'_> {
    pub fn send(
        &self,
        caller: &CallerIdentity,
        to: &str,
        body_utf8: &str,
        wants_answer: bool,
        key: Option<&str>,
    ) -> Result<SendResult, MailboxError> {
        self.store.send(caller, to, body_utf8, wants_answer, key)
    }

    pub fn reply(
        &self,
        caller: &CallerIdentity,
        reply_to_id: &str,
        body_utf8: &str,
        wants_answer: bool,
        key: Option<&str>,
    ) -> Result<ReplyResult, MailboxError> {
        self.store
            .reply(caller, reply_to_id, body_utf8, wants_answer, key)
    }

    pub fn status(
        &self,
        caller: &CallerIdentity,
        message_id: &str,
    ) -> Result<StatusResult, MailboxError> {
        self.store.status(caller, message_id)
    }

    pub fn withdraw(
        &self,
        caller: &CallerIdentity,
        message_id: &str,
    ) -> Result<WithdrawResult, MailboxError> {
        self.store.withdraw(caller, message_id)
    }

    pub fn list(
        &self,
        caller: &CallerIdentity,
        sent: bool,
        limit: Option<usize>,
    ) -> Result<Vec<LetterSummary>, MailboxError> {
        self.store.list(caller, sent, limit)
    }

    pub fn read(
        &self,
        caller: &CallerIdentity,
        limit: Option<usize>,
        key: Option<&str>,
    ) -> Result<ReadBatchResult, MailboxError> {
        self.store.read(caller, limit, key)
    }

    pub fn reopen(
        &self,
        caller: &CallerIdentity,
        message_id: &str,
    ) -> Result<LetterView, MailboxError> {
        self.store.reopen(caller, message_id)
    }

    pub fn addresses(&self, caller: &CallerIdentity) -> Result<Vec<AddressInfo>, MailboxError> {
        self.store.addresses(caller)
    }
}
