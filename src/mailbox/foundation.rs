//! Mailbox filesystem, locking, format-guard, clock, and fingerprinting wrappers
//! delegating to `crate::local_store`.

use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::local_store::{self, LockWait, StoreError, StoreLock};
pub use crate::local_store::{Clock, FaultPoint, FormatStage, ManualClock, SystemClock};

use super::types::{EngineKind, MailboxError, OpKind};

pub const FORMAT_FILE: &str = "format";
pub const LOCK_FILE: &str = "mail.lock";
pub const BELL_FILE: &str = "bell";
pub const DB_FILE: &str = "mail.sqlite3";

pub type FaultHook = Arc<dyn Fn(FaultPoint) -> Result<(), MailboxError> + Send + Sync>;

pub fn adapt_fault_hook(hook: FaultHook) -> local_store::FaultHook {
    Arc::new(move |pt| hook(pt).map_err(store_err_from_mailbox))
}

fn store_err_from_mailbox(err: MailboxError) -> StoreError {
    match err {
        MailboxError::Unimplemented { message } => StoreError::Unimplemented(message),
        MailboxError::InvalidInput { message } => StoreError::InvalidInput(message),
        MailboxError::Forbidden { message } => StoreError::Forbidden(message),
        MailboxError::NotFound { message } => StoreError::Conflict(message),
        MailboxError::AmbiguousTarget { target, .. } => {
            StoreError::Conflict(format!("ambiguous target '{target}'"))
        }
        MailboxError::QuotaExceeded { message, .. } => StoreError::Conflict(message),
        MailboxError::Conflict { message } => StoreError::Conflict(message),
        MailboxError::IncompatibleFormat { message } => StoreError::IncompatibleFormat(message),
        MailboxError::Corrupt { message } => StoreError::Corrupt(message),
        MailboxError::Busy { message } => StoreError::Busy(message),
        MailboxError::Cancelled { message } => StoreError::Cancelled(message),
        MailboxError::OutcomeUnknown { message } => StoreError::OutcomeUnknown(message),
        MailboxError::PostCommit { cause } => {
            StoreError::post_commit(store_err_from_mailbox(*cause))
        }
        MailboxError::Unsupported { message } => StoreError::Unsupported(message),
        MailboxError::Io { message } => StoreError::Io(message),
        MailboxError::Storage { message } => StoreError::Storage(message),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatMarker {
    pub channel: String,
    pub engine: EngineKind,
    pub db_id: String,
    pub schema_version: u32,
    pub min_writer_version: u32,
    pub stage: FormatStage,
}

impl From<local_store::FormatMarker> for FormatMarker {
    fn from(m: local_store::FormatMarker) -> Self {
        Self {
            channel: m.channel,
            engine: m.engine,
            db_id: m.db_id,
            schema_version: m.schema_version,
            min_writer_version: m.min_writer_version,
            stage: m.stage,
        }
    }
}

impl From<FormatMarker> for local_store::FormatMarker {
    fn from(m: FormatMarker) -> Self {
        Self {
            channel: m.channel,
            engine: m.engine,
            db_id: m.db_id,
            schema_version: m.schema_version,
            min_writer_version: m.min_writer_version,
            stage: m.stage,
        }
    }
}

impl FormatMarker {
    pub fn read(dir: &Path) -> Result<Self, MailboxError> {
        local_store::FormatMarker::read(dir, FORMAT_FILE)
            .map(Into::into)
            .map_err(Into::into)
    }

    pub fn write_atomic(&self, dir: &Path) -> Result<(), MailboxError> {
        let shared: local_store::FormatMarker = self.clone().into();
        shared.write_atomic(dir, FORMAT_FILE).map_err(Into::into)
    }
}

pub struct ChannelLock {
    _inner: StoreLock,
}

impl ChannelLock {
    pub fn acquire(dir: &Path, attempts: usize) -> Result<Self, MailboxError> {
        let timeout =
            std::time::Duration::from_millis((attempts.max(1) as u64).saturating_mul(100));
        let inner = StoreLock::acquire(dir, LOCK_FILE, &LockWait::with_timeout(timeout))?;
        Ok(Self { _inner: inner })
    }
}

pub fn ensure_private_dir(path: &Path) -> Result<(), MailboxError> {
    local_store::ensure_private_dir(path).map_err(Into::into)
}

pub fn ensure_private_file(path: &Path) -> Result<(), MailboxError> {
    local_store::ensure_private_file(path).map_err(Into::into)
}

pub fn sync_dir(dir: &Path) -> Result<(), MailboxError> {
    local_store::sync_dir(dir).map_err(Into::into)
}

pub fn exclude_from_backup(path: &Path) -> Result<(), MailboxError> {
    local_store::exclude_from_backup(path).map_err(Into::into)
}

pub fn is_excluded_from_backup(path: &Path) -> Result<bool, MailboxError> {
    local_store::is_excluded_from_backup(path).map_err(Into::into)
}

pub fn read_bell_nonce(dir: &Path) -> Result<u64, MailboxError> {
    local_store::read_bell_nonce(dir, BELL_FILE).map_err(Into::into)
}

pub fn touch_bell(dir: &Path) -> Result<u64, MailboxError> {
    local_store::touch_bell(dir, BELL_FILE).map_err(Into::into)
}

pub fn random_id(prefix: &str) -> String {
    local_store::random_id(prefix)
}

pub fn request_fingerprint(
    channel: &str,
    profile_id: &str,
    from_tab_id: &str,
    op: OpKind,
    target_or_reply_to: &str,
    wants_answer: bool,
    body_utf8: &[u8],
) -> String {
    let flag = if wants_answer { "1" } else { "0" };
    local_store::domain_fingerprint(
        "mailbox-fp-v2",
        &[
            channel,
            profile_id,
            from_tab_id,
            op.as_str(),
            target_or_reply_to,
            flag,
        ],
        body_utf8,
    )
}

pub fn read_scope_digest(
    channel: &str,
    profile_id: &str,
    reader_tab_id: &str,
    scope: &str,
    limit: usize,
) -> String {
    let lim = limit.to_string();
    local_store::domain_fingerprint(
        "mailbox-read-scope-v1",
        &[channel, profile_id, reader_tab_id, scope, &lim],
        b"",
    )
}
