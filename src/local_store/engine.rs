//! Engine-neutral SQL abstraction over `rsqlite` and `rusqlite` (rollback journal mode).

use std::fs;
use std::path::Path;

use rusqlite::types::{Value as RusqliteValue, ValueRef};
use rusqlite::{params_from_iter, Connection, ErrorCode, OpenFlags};
use serde::{Deserialize, Serialize};

use super::error::StoreError;
use super::fs::ensure_private_file;

/// Storage engine selected for an isolated store directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    Rsqlite,
    Rusqlite,
}

impl EngineKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rsqlite => "rsqlite",
            Self::Rusqlite => "rusqlite",
        }
    }
}

/// Engine-neutral SQL parameter / cell value.
#[derive(Clone, Debug, PartialEq)]
pub enum SqlValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl SqlValue {
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Integer(n) => Some(*n),
            _ => None,
        }
    }
}

/// Runtime capability observations probed on an opened database engine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineCapabilities {
    pub engine: EngineKind,
    pub journal_mode: String,
    pub supports_secure_delete: bool,
    pub supports_user_version: bool,
    pub supports_busy_timeout: bool,
    pub supports_integrity_check: bool,
    pub supports_savepoint: bool,
}

/// Thin wrapper so callers never depend on concrete SQL engine types.
pub trait SqlEngine {
    fn kind(&self) -> EngineKind;
    fn query(&mut self, sql: &str, params: &[SqlValue]) -> Result<Vec<Vec<SqlValue>>, StoreError>;
    fn execute(&mut self, sql: &str, params: &[SqlValue]) -> Result<(), StoreError>;
    fn vacuum(&mut self) -> Result<(), StoreError>;
    fn probe_capabilities(&mut self) -> EngineCapabilities;
}

fn probe_common(engine: &mut dyn SqlEngine) -> EngineCapabilities {
    let journal_mode = engine
        .query("PRAGMA journal_mode", &[])
        .ok()
        .and_then(|rows| {
            rows.first()
                .and_then(|r| r.first())
                .and_then(SqlValue::as_text)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "unknown".into());
    let supports_secure_delete = engine.query("PRAGMA secure_delete = ON", &[]).is_ok()
        && engine
            .query("PRAGMA secure_delete", &[])
            .ok()
            .and_then(|rows| {
                rows.first()
                    .and_then(|r| r.first())
                    .and_then(SqlValue::as_i64)
            })
            == Some(1);
    let supports_user_version = engine.query("PRAGMA user_version", &[]).is_ok();
    let supports_busy_timeout = engine.query("PRAGMA busy_timeout = 100", &[]).is_ok();
    let supports_integrity_check = engine.query("PRAGMA integrity_check", &[]).is_ok();
    let supports_savepoint = engine.execute("SAVEPOINT ls_cap_probe", &[]).is_ok()
        && engine.execute("RELEASE ls_cap_probe", &[]).is_ok();
    if !supports_savepoint {
        let _ = engine.execute("ROLLBACK TO ls_cap_probe", &[]);
        let _ = engine.execute("RELEASE ls_cap_probe", &[]);
    }
    EngineCapabilities {
        engine: engine.kind(),
        journal_mode,
        supports_secure_delete,
        supports_user_version,
        supports_busy_timeout,
        supports_integrity_check,
        supports_savepoint,
    }
}

struct RsqliteEngine {
    db: rsqlite::Database,
}

impl RsqliteEngine {
    fn open(path: &Path) -> Result<Self, StoreError> {
        let mut db = rsqlite::Database::open(path).map_err(map_rsqlite_err)?;
        let mode = db
            .query("PRAGMA journal_mode")
            .map_err(map_rsqlite_err)?
            .rows
            .first()
            .and_then(|r| r.first())
            .and_then(|v| match v {
                rsqlite::Value::Text(s) => Some(s.to_ascii_lowercase()),
                _ => None,
            })
            .unwrap_or_default();
        if mode != "delete" {
            let set = db
                .query("PRAGMA journal_mode = delete")
                .map_err(map_rsqlite_err)?
                .rows
                .first()
                .and_then(|r| r.first())
                .and_then(|v| match v {
                    rsqlite::Value::Text(s) => Some(s.to_ascii_lowercase()),
                    _ => None,
                })
                .unwrap_or_default();
            if set != "delete" {
                return Err(StoreError::Unsupported(format!(
                    "expected rollback journal mode 'delete', got '{set}'"
                )));
            }
        }
        db.query("PRAGMA secure_delete = ON")
            .map_err(map_rsqlite_err)?;
        let sd = db
            .query("PRAGMA secure_delete")
            .map_err(map_rsqlite_err)?
            .rows
            .first()
            .and_then(|r| r.first())
            .and_then(|v| match v {
                rsqlite::Value::Integer(n) => Some(*n),
                _ => None,
            });
        if sd != Some(1) {
            return Err(StoreError::Unsupported(format!(
                "expected PRAGMA secure_delete == 1 on rsqlite connection, got {sd:?}"
            )));
        }
        Ok(Self { db })
    }
}

fn to_rsqlite(v: &SqlValue) -> rsqlite::Value {
    match v {
        SqlValue::Null => rsqlite::Value::Null,
        SqlValue::Integer(n) => rsqlite::Value::Integer(*n),
        SqlValue::Real(f) => rsqlite::Value::Real(*f),
        SqlValue::Text(s) => rsqlite::Value::Text(s.clone()),
        SqlValue::Blob(b) => rsqlite::Value::Blob(b.clone()),
    }
}

fn from_rsqlite(v: rsqlite::Value) -> SqlValue {
    match v {
        rsqlite::Value::Null => SqlValue::Null,
        rsqlite::Value::Integer(n) => SqlValue::Integer(n),
        rsqlite::Value::Real(f) => SqlValue::Real(f),
        rsqlite::Value::Text(s) => SqlValue::Text(s),
        rsqlite::Value::Blob(b) => SqlValue::Blob(b),
    }
}

fn map_rsqlite_err(err: rsqlite::Error) -> StoreError {
    match err {
        rsqlite::Error::Busy(m) => StoreError::Busy(m),
        rsqlite::Error::Corrupt(m) | rsqlite::Error::NotADatabase(m) => StoreError::Corrupt(m),
        rsqlite::Error::Unsupported(m) => StoreError::Unsupported(m),
        rsqlite::Error::Io(m) => StoreError::Io(m),
        rsqlite::Error::Syntax(m) | rsqlite::Error::Sql(m) => StoreError::Storage(m),
    }
}

impl SqlEngine for RsqliteEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::Rsqlite
    }

    fn query(&mut self, sql: &str, params: &[SqlValue]) -> Result<Vec<Vec<SqlValue>>, StoreError> {
        let converted: Vec<rsqlite::Value> = params.iter().map(to_rsqlite).collect();
        let res = self
            .db
            .query_with(sql, &converted)
            .map_err(map_rsqlite_err)?;
        Ok(res
            .rows
            .into_iter()
            .map(|row| row.into_iter().map(from_rsqlite).collect())
            .collect())
    }

    fn execute(&mut self, sql: &str, params: &[SqlValue]) -> Result<(), StoreError> {
        let converted: Vec<rsqlite::Value> = params.iter().map(to_rsqlite).collect();
        self.db
            .execute_with(sql, &converted)
            .map_err(map_rsqlite_err)
    }

    fn vacuum(&mut self) -> Result<(), StoreError> {
        self.db.execute_with("VACUUM", &[]).map_err(map_rsqlite_err)
    }

    fn probe_capabilities(&mut self) -> EngineCapabilities {
        probe_common(self)
    }
}

struct RusqliteEngine {
    conn: Connection,
}

impl RusqliteEngine {
    fn open(path: &Path, secure_delete: bool) -> Result<Self, StoreError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE;
        let conn = Connection::open_with_flags(path, flags).map_err(map_rusqlite_err)?;
        conn.execute_batch(
            "PRAGMA journal_mode = DELETE; PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON;",
        )
        .map_err(map_rusqlite_err)?;
        if secure_delete {
            conn.execute_batch("PRAGMA secure_delete = ON;")
                .map_err(map_rusqlite_err)?;
            let sd: i64 = conn
                .query_row("PRAGMA secure_delete", [], |row| row.get(0))
                .map_err(map_rusqlite_err)?;
            if sd != 1 {
                return Err(StoreError::Unsupported(format!(
                    "expected PRAGMA secure_delete == 1 on rusqlite connection, got {sd}"
                )));
            }
        }
        Ok(Self { conn })
    }
}

fn to_rusqlite(v: &SqlValue) -> RusqliteValue {
    match v {
        SqlValue::Null => RusqliteValue::Null,
        SqlValue::Integer(n) => RusqliteValue::Integer(*n),
        SqlValue::Real(f) => RusqliteValue::Real(*f),
        SqlValue::Text(s) => RusqliteValue::Text(s.clone()),
        SqlValue::Blob(b) => RusqliteValue::Blob(b.clone()),
    }
}

fn from_rusqlite(v: ValueRef<'_>) -> SqlValue {
    match v {
        ValueRef::Null => SqlValue::Null,
        ValueRef::Integer(n) => SqlValue::Integer(n),
        ValueRef::Real(f) => SqlValue::Real(f),
        ValueRef::Text(b) => SqlValue::Text(String::from_utf8_lossy(b).into_owned()),
        ValueRef::Blob(b) => SqlValue::Blob(b.to_vec()),
    }
}

fn map_rusqlite_err(err: rusqlite::Error) -> StoreError {
    match err {
        rusqlite::Error::SqliteFailure(ffi, msg) => {
            let text = msg.unwrap_or_else(|| ffi.to_string());
            match ffi.code {
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => StoreError::Busy(text),
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => StoreError::Corrupt(text),
                _ => StoreError::Storage(text),
            }
        }
        other => StoreError::Storage(other.to_string()),
    }
}

impl SqlEngine for RusqliteEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::Rusqlite
    }

    fn query(&mut self, sql: &str, params: &[SqlValue]) -> Result<Vec<Vec<SqlValue>>, StoreError> {
        let converted: Vec<RusqliteValue> = params.iter().map(to_rusqlite).collect();
        let mut stmt = self.conn.prepare(sql).map_err(map_rusqlite_err)?;
        let cols = stmt.column_count();
        let rows = stmt
            .query_map(params_from_iter(converted), |row| {
                let mut out = Vec::with_capacity(cols);
                for idx in 0..cols {
                    out.push(from_rusqlite(row.get_ref(idx)?));
                }
                Ok(out)
            })
            .map_err(map_rusqlite_err)?;
        let mut collected = Vec::new();
        for row in rows {
            collected.push(row.map_err(map_rusqlite_err)?);
        }
        Ok(collected)
    }

    fn execute(&mut self, sql: &str, params: &[SqlValue]) -> Result<(), StoreError> {
        let converted: Vec<RusqliteValue> = params.iter().map(to_rusqlite).collect();
        if params.is_empty() && sql.contains(';') {
            self.conn.execute_batch(sql).map_err(map_rusqlite_err)
        } else {
            self.conn
                .execute(sql, params_from_iter(converted))
                .map(|_| ())
                .map_err(map_rusqlite_err)
        }
    }

    fn vacuum(&mut self) -> Result<(), StoreError> {
        self.conn.execute_batch("VACUUM;").map_err(map_rusqlite_err)
    }

    fn probe_capabilities(&mut self) -> EngineCapabilities {
        probe_common(self)
    }
}

pub fn open_engine(
    kind: EngineKind,
    path: &Path,
    rusqlite_secure_delete: bool,
) -> Result<Box<dyn SqlEngine>, StoreError> {
    match kind {
        EngineKind::Rsqlite => Ok(Box::new(RsqliteEngine::open(path)?)),
        EngineKind::Rusqlite => Ok(Box::new(RusqliteEngine::open(
            path,
            rusqlite_secure_delete,
        )?)),
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod engine_tests;

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CopyTestPoint {
    AfterCopySyncedBeforeOpen,
    AfterCheckBeforeCleanup,
}

#[cfg(test)]
pub(super) type CopyTestHook = dyn Fn(CopyTestPoint) + Send + Sync;

#[cfg(test)]
struct CopyCleanupFault {
    message: String,
    hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CopyIoFaultKind {
    PartialCopy,
    SyncFail,
    CleanupMetadataError,
}

#[cfg(test)]
struct CopyIoFault {
    kind: CopyIoFaultKind,
    hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
std::thread_local! {
    static COPY_TEST_HOOK: std::cell::RefCell<Option<std::sync::Arc<CopyTestHook>>> = const { std::cell::RefCell::new(None) };
    static COPY_CLEANUP_FAIL: std::cell::RefCell<Option<CopyCleanupFault>> = const { std::cell::RefCell::new(None) };
    static COPY_IO_FAULT: std::cell::RefCell<Option<CopyIoFault>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) struct CopyIoFaultGuard(Option<CopyIoFault>);

#[cfg(test)]
impl CopyIoFaultGuard {
    pub(super) fn inject(
        kind: CopyIoFaultKind,
        hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        let fault = CopyIoFault { kind, hits };
        let prev = COPY_IO_FAULT.with(|slot| slot.borrow_mut().replace(fault));
        Self(prev)
    }
}

#[cfg(test)]
impl Drop for CopyIoFaultGuard {
    fn drop(&mut self) {
        COPY_IO_FAULT.with(|slot| {
            *slot.borrow_mut() = self.0.take();
        });
    }
}

#[cfg(test)]
fn take_io_fault_hit(target: CopyIoFaultKind) -> bool {
    COPY_IO_FAULT.with(|slot| {
        if let Some(ref fault) = *slot.borrow() {
            if fault.kind == target {
                fault.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return true;
            }
        }
        false
    })
}

fn copy_db_bytes(src: &mut fs::File, dst: &mut fs::File) -> std::io::Result<u64> {
    #[cfg(test)]
    {
        if take_io_fault_hit(CopyIoFaultKind::PartialCopy) {
            use std::io::{Read, Write};
            let mut prefix = [0u8; 16];
            let n = src.read(&mut prefix)?;
            dst.write_all(&prefix[..n])?;
            return Err(std::io::Error::other("injected partial copy error"));
        }
    }
    std::io::copy(src, dst)
}

fn sync_db_copy(dst: &fs::File) -> std::io::Result<()> {
    #[cfg(test)]
    {
        if take_io_fault_hit(CopyIoFaultKind::SyncFail) {
            return Err(std::io::Error::other("injected sync_all error"));
        }
    }
    dst.sync_all()
}

fn cleanup_symlink_metadata(path: &Path) -> std::io::Result<fs::Metadata> {
    #[cfg(test)]
    {
        if take_io_fault_hit(CopyIoFaultKind::CleanupMetadataError) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected cleanup metadata error",
            ));
        }
    }
    fs::symlink_metadata(path)
}

#[cfg(test)]
pub(super) struct CopyCleanupFailGuard(Option<CopyCleanupFault>);

#[cfg(test)]
impl CopyCleanupFailGuard {
    pub(super) fn inject(
        msg: impl Into<String>,
        hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        let fault = CopyCleanupFault {
            message: msg.into(),
            hits,
        };
        let prev = COPY_CLEANUP_FAIL.with(|slot| slot.borrow_mut().replace(fault));
        Self(prev)
    }
}

#[cfg(test)]
impl Drop for CopyCleanupFailGuard {
    fn drop(&mut self) {
        COPY_CLEANUP_FAIL.with(|slot| {
            *slot.borrow_mut() = self.0.take();
        });
    }
}

fn remove_created_copy(path: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    {
        if let Some(msg) = COPY_CLEANUP_FAIL.with(|slot| {
            slot.borrow().as_ref().map(|fault| {
                fault.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                fault.message.clone()
            })
        }) {
            return Err(std::io::Error::other(msg));
        }
    }
    fs::remove_file(path)
}

#[cfg(test)]
pub(super) struct CopyTestHookGuard(Option<std::sync::Arc<CopyTestHook>>);

#[cfg(test)]
impl CopyTestHookGuard {
    pub(super) fn install(hook: std::sync::Arc<CopyTestHook>) -> Self {
        let prev = COPY_TEST_HOOK.with(|slot| slot.borrow_mut().replace(hook));
        Self(prev)
    }
}

#[cfg(test)]
impl Drop for CopyTestHookGuard {
    fn drop(&mut self) {
        COPY_TEST_HOOK.with(|slot| {
            *slot.borrow_mut() = self.0.take();
        });
    }
}

#[cfg(test)]
fn fire_copy_test_hook(point: CopyTestPoint) {
    COPY_TEST_HOOK.with(|slot| {
        if let Some(ref hook) = *slot.borrow() {
            hook(point);
        }
    });
}

/// Copies a closed database file to a brand-new dedicated `copy` path and runs
/// read-only `PRAGMA integrity_check` via `rusqlite` on the copy only.
///
/// Atomically refuses same-path, already-existing, or symlink destinations and
/// records the created file's `(dev, ino)` identity to refuse opening or deleting
/// a file that was replaced mid-check.
///
/// **Trust assumption / residual limitation**: `rusqlite::Connection::open_with_flags`
/// accepts only a filesystem path (not a pre-opened `File` descriptor), and POSIX
/// `unlink` cannot atomically compare `(dev, ino)` with removal. Callers should
/// place `copy` inside a private `0700` directory owned by the current user so
/// untrusted processes cannot swap the path between identity check and open/unlink.
pub fn integrity_check_copy(src: &Path, copy: &Path) -> Result<String, StoreError> {
    use std::fs::{File, OpenOptions};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    if src == copy {
        return Err(StoreError::InvalidInput(
            "integrity check copy path must differ from source".into(),
        ));
    }
    ensure_private_file(src)?;

    // Require the copy's parent directory to be a real, non-symlink, current-user-owned
    // `0700` directory without modifying its permissions.
    let parent = copy
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            StoreError::InvalidInput(
                "integrity check copy path must have a parent directory".into(),
            )
        })?;
    let parent_meta = fs::symlink_metadata(parent).map_err(|e| {
        StoreError::Io(format!(
            "inspect integrity check copy parent directory: {e}"
        ))
    })?;
    if parent_meta.file_type().is_symlink() {
        return Err(StoreError::Forbidden(
            "integrity check copy parent directory must not be a symlink".into(),
        ));
    }
    if !parent_meta.file_type().is_dir() {
        return Err(StoreError::Forbidden(
            "integrity check copy parent must be a directory".into(),
        ));
    }
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    let uid = unsafe { libc::geteuid() };
    if parent_meta.uid() != uid {
        return Err(StoreError::Forbidden(
            "integrity check copy parent directory owned by another user".into(),
        ));
    }
    if parent_meta.permissions().mode() & 0o777 != 0o700 {
        return Err(StoreError::Forbidden(
            "integrity check copy parent directory must have mode 0700".into(),
        ));
    }

    // Check symlink before `create_new` because on POSIX/macOS `O_CREAT | O_EXCL`
    // reports `EEXIST` for an existing symlink before `O_NOFOLLOW` reports `ELOOP`.
    match fs::symlink_metadata(copy) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(StoreError::Forbidden(
                "integrity check copy destination must not be a symlink".into(),
            ));
        }
        Ok(_) => {
            return Err(StoreError::Conflict(format!(
                "refusing to overwrite existing integrity check copy '{}'",
                copy.display()
            )));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(StoreError::Io(format!(
                "inspect integrity check copy destination: {err}"
            )));
        }
    }

    let mut src_file = File::open(src)
        .map_err(|e| StoreError::Io(format!("open source database for integrity check: {e}")))?;
    let dst_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(copy)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => StoreError::Conflict(format!(
                "refusing to overwrite existing integrity check copy '{}'",
                copy.display()
            )),
            _ if e.raw_os_error() == Some(libc::ELOOP) => StoreError::Forbidden(
                "integrity check copy destination must not be a symlink".into(),
            ),
            _ => StoreError::Io(format!("create integrity check copy: {e}")),
        })?;

    let created_meta = dst_file
        .metadata()
        .map_err(|e| StoreError::Io(format!("inspect created integrity check copy: {e}")))?;
    let created_dev = created_meta.dev();
    let created_ino = created_meta.ino();

    // Register the cleanup guard immediately upon creating `dst_file` (BEFORE copy/sync)
    // and keep the FD open until cleanup finishes so the OS cannot recycle its inode
    // mid-check. Clean up at most once and surface non-NotFound cleanup errors.
    struct RemoveCreated<'a> {
        path: &'a Path,
        dev: u64,
        ino: u64,
        held_fd: Option<File>,
        cleaned: bool,
    }
    impl RemoveCreated<'_> {
        fn cleanup(&mut self) -> Result<(), StoreError> {
            if self.cleaned {
                return Ok(());
            }
            self.cleaned = true;
            let res = match cleanup_symlink_metadata(self.path) {
                Ok(meta) => {
                    if meta.file_type().is_file()
                        && !meta.file_type().is_symlink()
                        && meta.dev() == self.dev
                        && meta.ino() == self.ino
                    {
                        remove_created_copy(self.path).map_err(|err| {
                            StoreError::Io(format!("remove integrity check copy: {err}"))
                        })
                    } else {
                        Ok(())
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(StoreError::Io(format!(
                    "inspect integrity check copy during cleanup: {err}"
                ))),
            };
            // Release the held FD only after identity verification and unlink attempt.
            drop(self.held_fd.take());
            res
        }
    }
    impl Drop for RemoveCreated<'_> {
        fn drop(&mut self) {
            let _ = self.cleanup();
        }
    }

    let mut cleanup = RemoveCreated {
        path: copy,
        dev: created_dev,
        ino: created_ino,
        held_fd: Some(dst_file),
        cleaned: false,
    };

    let body_res = (|| -> Result<String, StoreError> {
        {
            let dst = cleanup
                .held_fd
                .as_mut()
                .expect("created copy FD held until cleanup");
            copy_db_bytes(&mut src_file, dst)
                .map_err(|e| StoreError::Io(format!("copy database for integrity check: {e}")))?;
            sync_db_copy(dst)
                .map_err(|e| StoreError::Io(format!("sync integrity check copy: {e}")))?;
        }
        drop(src_file);

        #[cfg(test)]
        fire_copy_test_hook(CopyTestPoint::AfterCopySyncedBeforeOpen);

        // Re-verify non-symlink and exact `(dev, ino)` identity before opening with rusqlite.
        let verify_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(copy)
            .map_err(|e| {
                if e.raw_os_error() == Some(libc::ELOOP) {
                    StoreError::Forbidden(
                        "integrity check copy was replaced with a symlink before open".into(),
                    )
                } else {
                    StoreError::Io(format!("re-open integrity check copy: {e}"))
                }
            })?;
        let verify_meta = verify_file.metadata().map_err(|e| {
            StoreError::Io(format!("inspect integrity check copy before open: {e}"))
        })?;
        if !verify_meta.file_type().is_file()
            || verify_meta.dev() != created_dev
            || verify_meta.ino() != created_ino
        {
            return Err(StoreError::Forbidden(
                "integrity check copy was replaced before open".into(),
            ));
        }
        drop(verify_file);

        let conn = Connection::open_with_flags(copy, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(map_rusqlite_err)?;
        let result: String = conn
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .map_err(map_rusqlite_err)?;
        drop(conn);

        #[cfg(test)]
        fire_copy_test_hook(CopyTestPoint::AfterCheckBeforeCleanup);

        Ok(result)
    })();

    let cleanup_res = cleanup.cleanup();
    match (body_res, cleanup_res) {
        (Ok(result), Ok(())) => Ok(result),
        (Ok(_), Err(cleanup_err)) => Err(cleanup_err),
        (Err(err), Ok(())) => Err(err),
        (Err(err), Err(cleanup_err)) => Err(StoreError::Io(format!(
            "{err}; cleanup also failed: {cleanup_err}"
        ))),
    }
}
