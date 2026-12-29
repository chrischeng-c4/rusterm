//! Minimal reusable local persistent storage primitives for single-Mac stores
//! (shared foundation for mailbox `#502` and future task handoff `#503`).
//!
//! Consumers supply their own isolated directory, database file, lock file,
//! format marker, bell file, schema DDL, and domain authorization rules.

pub mod engine;
pub mod error;
pub mod fs;
pub mod handle;
pub mod lock;

pub use engine::{
    integrity_check_copy, open_engine, EngineCapabilities, EngineKind, SqlEngine, SqlValue,
};
pub use error::StoreError;
pub use fs::{
    domain_fingerprint, ensure_private_dir, ensure_private_file, ensure_private_side_files,
    exclude_from_backup, is_excluded_from_backup, random_id, read_bell_nonce,
    refuse_existing_store_files, sync_dir, touch_bell, FormatMarker, FormatStage,
};
pub use handle::{
    Clock, FaultHook, FaultPoint, ManualClock, StoreHandle, StoreSpec, SystemClock, TxOutcome,
};
pub use lock::{CancelFlag, LockWait, StoreLock};
#[cfg(test)]
pub(crate) use lock::{LockTestHook, LockTestPoint, TestHookGuard};
