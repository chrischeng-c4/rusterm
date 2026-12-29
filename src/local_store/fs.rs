//! Private filesystem, side-file, atomic marker/bell, and fingerprinting primitives.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::engine::EngineKind;
use super::error::StoreError;

/// Stage stored in a pre-open compatibility marker file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormatStage {
    Initializing,
    Ready,
    Upgrading,
    Quarantined,
}

/// Compatibility marker checked under lock BEFORE opening SQLite.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatMarker {
    pub channel: String,
    pub engine: EngineKind,
    pub db_id: String,
    pub schema_version: u32,
    pub min_writer_version: u32,
    pub stage: FormatStage,
}

impl FormatMarker {
    pub fn read(_dir: &Path, _marker_file: &str) -> Result<Self, StoreError> {
        Err(StoreError::unimplemented(
            "FormatMarker::read is not implemented yet",
        ))
    }

    pub fn write_atomic(&self, _dir: &Path, _marker_file: &str) -> Result<(), StoreError> {
        Err(StoreError::unimplemented(
            "FormatMarker::write_atomic is not implemented yet",
        ))
    }
}

pub fn ensure_private_dir(_path: &Path) -> Result<(), StoreError> {
    Err(StoreError::unimplemented(
        "local_store::ensure_private_dir is not implemented yet",
    ))
}

pub fn ensure_private_file(_path: &Path) -> Result<(), StoreError> {
    Err(StoreError::unimplemented(
        "local_store::ensure_private_file is not implemented yet",
    ))
}

/// Validates and tightens SQLite side files (`-journal`, `-wal`, `-shm`) when present.
pub fn ensure_private_side_files(_dir: &Path, _db_file: &str) -> Result<(), StoreError> {
    Err(StoreError::unimplemented(
        "local_store::ensure_private_side_files is not implemented yet",
    ))
}

/// Refuses initialization whenever a marker, database, or SQLite side file already exists.
pub fn refuse_existing_store_files(
    _dir: &Path,
    _marker_file: &str,
    _db_file: &str,
) -> Result<(), StoreError> {
    Err(StoreError::unimplemented(
        "local_store::refuse_existing_store_files is not implemented yet",
    ))
}

pub fn sync_dir(_dir: &Path) -> Result<(), StoreError> {
    Err(StoreError::unimplemented(
        "local_store::sync_dir is not implemented yet",
    ))
}

pub fn exclude_from_backup(_path: &Path) -> Result<(), StoreError> {
    Err(StoreError::unimplemented(
        "local_store::exclude_from_backup is not implemented yet",
    ))
}

pub fn is_excluded_from_backup(_path: &Path) -> Result<bool, StoreError> {
    Err(StoreError::unimplemented(
        "local_store::is_excluded_from_backup is not implemented yet",
    ))
}

/// Strictly reads the monotonic bell nonce. Missing file returns `Ok(0)`;
/// non-`NotFound` metadata errors return `Err(StoreError::Io)`, and an empty or
/// corrupt existing bell file returns `Err(StoreError::Corrupt)`.
pub fn read_bell_nonce(_dir: &Path, _bell_file: &str) -> Result<u64, StoreError> {
    Err(StoreError::unimplemented(
        "local_store::read_bell_nonce is not implemented yet",
    ))
}

/// Atomically increments and persists the bell nonce without truncating in place.
pub fn touch_bell(_dir: &Path, _bell_file: &str) -> Result<u64, StoreError> {
    Err(StoreError::unimplemented(
        "local_store::touch_bell is not implemented yet",
    ))
}

pub fn random_id(prefix: &str) -> String {
    format!("{prefix}-unimplemented")
}

pub fn domain_fingerprint(_domain: &str, _fields: &[&str], _payload: &[u8]) -> String {
    String::new()
}
