//! Error types for the shared local storage primitives.

use std::fmt;

/// Engine- and domain-neutral storage error type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    Unimplemented(String),
    InvalidInput(String),
    Forbidden(String),
    Conflict(String),
    IncompatibleFormat(String),
    Corrupt(String),
    Busy(String),
    Cancelled(String),
    OutcomeUnknown(String),
    Unsupported(String),
    Io(String),
    Storage(String),
}

impl StoreError {
    pub fn unimplemented(msg: impl Into<String>) -> Self {
        Self::Unimplemented(msg.into())
    }

    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Busy(_))
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unimplemented(m)
            | Self::InvalidInput(m)
            | Self::Forbidden(m)
            | Self::Conflict(m)
            | Self::IncompatibleFormat(m)
            | Self::Corrupt(m)
            | Self::Busy(m)
            | Self::Cancelled(m)
            | Self::OutcomeUnknown(m)
            | Self::Unsupported(m)
            | Self::Io(m)
            | Self::Storage(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for StoreError {}
