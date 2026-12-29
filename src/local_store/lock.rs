//! Deadline-bounded, cancellable in-process and cross-process store locking.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::error::StoreError;

/// Cooperative cancellation token checked while waiting for locks, immediately
/// upon lock acquisition, and between retries.
#[derive(Clone, Debug, Default)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Wait policy for acquiring a [`StoreLock`] or retrying busy operations.
#[derive(Clone, Debug)]
pub struct LockWait {
    pub timeout: Duration,
    pub cancel: Option<CancelFlag>,
}

impl Default for LockWait {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(10),
            cancel: None,
        }
    }
}

impl LockWait {
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout,
            cancel: None,
        }
    }

    pub fn with_cancel(mut self, cancel: CancelFlag) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn check_cancelled(&self) -> Result<(), StoreError> {
        if self.cancel.as_ref().is_some_and(CancelFlag::is_cancelled) {
            return Err(StoreError::Cancelled("store operation cancelled".into()));
        }
        Ok(())
    }
}

/// Guard holding both an in-process permit and an OS-level `flock` on a fixed lock file.
pub struct StoreLock {
    _private: (),
}

impl StoreLock {
    pub fn acquire(_dir: &Path, _lock_file: &str, _wait: &LockWait) -> Result<Self, StoreError> {
        Err(StoreError::unimplemented(
            "StoreLock::acquire is not implemented yet",
        ))
    }

    pub fn acquire_until(
        _dir: &Path,
        _lock_file: &str,
        _wait: &LockWait,
        _deadline: Instant,
    ) -> Result<Self, StoreError> {
        Err(StoreError::unimplemented(
            "StoreLock::acquire_until is not implemented yet",
        ))
    }
}
