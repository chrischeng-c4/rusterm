//! Mailbox engine bridge re-exporting `crate::local_store::engine`.

pub use crate::local_store::engine::{
    integrity_check_copy, open_engine, EngineCapabilities, SqlEngine, SqlValue,
};
