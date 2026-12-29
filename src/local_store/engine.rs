//! Engine-neutral SQL abstraction over `rsqlite` and `rusqlite` (rollback journal mode).

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::error::StoreError;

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

pub fn open_engine(
    _kind: EngineKind,
    _path: &Path,
    _rusqlite_secure_delete: bool,
) -> Result<Box<dyn SqlEngine>, StoreError> {
    Err(StoreError::unimplemented(
        "local_store::open_engine is not implemented yet",
    ))
}

/// Copies a closed database file to `copy` and runs read-only `PRAGMA integrity_check`
/// via `rusqlite` on the copy only. Never dual-opens the live database file.
pub fn integrity_check_copy(_src: &Path, _copy: &Path) -> Result<String, StoreError> {
    Err(StoreError::unimplemented(
        "local_store::integrity_check_copy is not implemented yet",
    ))
}
