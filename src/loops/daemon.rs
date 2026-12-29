//! Production daemon delivery boundary for same-conversation loops (#398).
//!
//! Batch 1 TDD RED scaffold: defines the minimal [`LoopTabPort`] trait and
//! [`DaemonLoopDriver`] returning [`LoopError::Unimplemented`] until GREEN.
//! Never calls `deliver.rs` `Ctrl+S`/Backspace draft-stash paths.

use std::sync::Arc;

use super::{
    AttemptSource, DeliveryOutcome, EnterConfirm, LoopEngine, LoopError, LoopStore,
    PreEnterObservation, TabObservation, UnknownResolution,
};

/// Result of one daemon-driven delivery attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopRunResult {
    pub outcome: DeliveryOutcome,
    /// Raw foreground OSC 7501 `report_seq` captured at actual Enter time.
    pub enter_report_seq: Option<u64>,
}

/// Minimal session/PTY boundary implemented by `rustermd`'s `ManagedSession`
/// (and by controlled fake ports in unit/integration tests).
pub trait LoopTabPort: Send + Sync {
    /// Reads the current live tab observation (raw OSC 7501, job generation, box state).
    fn observe(&self) -> TabObservation;

    /// Re-reads the tab right after bracketed paste and before Enter.
    fn pre_enter_observe(&self, expected_text: &str) -> PreEnterObservation;

    /// Writes only a bracketed paste (never `Ctrl+S`, Backspace, or Enter).
    fn paste_only(&self, text: &str) -> Result<(), LoopError>;

    /// Submits Enter once and returns `(EnterConfirm, enter_time_raw_report_seq)`.
    fn confirm_and_submit_enter(&self) -> (EnterConfirm, u64);

    /// Drains any human keystrokes buffered while the per-tab delivery lock was held.
    fn drain_buffered_human_keys(&self) -> Vec<u8>;
}

/// Coordinates a [`LoopEngine`], durable [`LoopStore`], and [`LoopTabPort`].
pub struct DaemonLoopDriver {
    engine: LoopEngine,
    #[allow(dead_code)]
    store: Arc<dyn LoopStore>,
}

impl DaemonLoopDriver {
    pub fn new(engine: LoopEngine, store: Arc<dyn LoopStore>) -> Self {
        Self { engine, store }
    }

    pub fn engine(&self) -> &LoopEngine {
        &self.engine
    }

    pub fn engine_mut(&mut self) -> &mut LoopEngine {
        &mut self.engine
    }

    pub fn deliver_due_once(
        &mut self,
        loop_id: &str,
        source: AttemptSource,
        now_ms: u64,
        port: &dyn LoopTabPort,
    ) -> Result<LoopRunResult, LoopError> {
        self.deliver_due_once_with_hook(loop_id, source, now_ms, port, |_engine, _port| {})
    }

    /// Same as [`Self::deliver_due_once`], invoking `after_paste` strictly
    /// between `paste_only` and `pre_enter_observe` so tests can inject
    /// mid-flight job-generation changes or removals deterministically.
    pub fn deliver_due_once_with_hook<F>(
        &mut self,
        _loop_id: &str,
        _source: AttemptSource,
        _now_ms: u64,
        _port: &dyn LoopTabPort,
        _after_paste: F,
    ) -> Result<LoopRunResult, LoopError>
    where
        F: FnOnce(&mut LoopEngine, &dyn LoopTabPort),
    {
        Err(LoopError::Unimplemented(
            "DaemonLoopDriver::deliver_due_once_with_hook",
        ))
    }

    pub fn resolve_unknown_and_save(
        &mut self,
        _loop_id: &str,
        _resolution: UnknownResolution,
        _now_ms: u64,
    ) -> Result<(), LoopError> {
        Err(LoopError::Unimplemented(
            "DaemonLoopDriver::resolve_unknown_and_save",
        ))
    }
}
