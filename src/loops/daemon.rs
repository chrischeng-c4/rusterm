//! Production daemon delivery boundary for same-conversation loops (#398).
//!
//! Coordinates [`LoopEngine`], durable [`LoopStore`], and [`LoopTabPort`].
//! Never calls `deliver.rs` `Ctrl+S`/Backspace draft-stash paths.

use std::cell::Cell;
use std::sync::Arc;

use super::{
    AttemptSource, DeliveryOutcome, EnterConfirm, JobIdentity, LoopBinding, LoopEngine, LoopError,
    LoopStore, PreEnterObservation, TabObservation, UnknownResolution, WaitWatch,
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

    /// Writes only a bracketed paste after re-verifying the exact target
    /// `(binding, expected_job)` under lock. Required on every implementer so
    /// no production port can accidentally skip target identity checks.
    fn paste_only_for_target(
        &self,
        text: &str,
        expected_binding: &LoopBinding,
        expected_job: JobIdentity,
    ) -> Result<(), LoopError>;

    /// Submits Enter once and returns `(EnterConfirm, enter_time_raw_report_seq)`.
    fn confirm_and_submit_enter(&self) -> (EnterConfirm, u64);

    /// Submits Enter once after re-verifying the exact target
    /// `(binding, expected_job)`, live question/draft/box state, and verbatim
    /// `expected_text` immediately before writing `\r`. Required on every
    /// implementer so no production port can accidentally skip target checks.
    fn confirm_and_submit_enter_for_target(
        &self,
        expected_binding: &LoopBinding,
        expected_job: JobIdentity,
        expected_text: &str,
    ) -> (EnterConfirm, u64);

    /// Drains any human keystrokes buffered while the per-tab delivery lock was held.
    fn drain_buffered_human_keys(&self) -> Vec<u8>;
}

/// Coordinates a [`LoopEngine`], durable [`LoopStore`], and [`LoopTabPort`].
pub struct DaemonLoopDriver {
    engine: LoopEngine,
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
        self.deliver_due_once_with_watch_flag(loop_id, source, now_ms, port)
            .0
    }

    pub(crate) fn deliver_due_once_with_watch_flag(
        &mut self,
        loop_id: &str,
        source: AttemptSource,
        now_ms: u64,
        port: &dyn LoopTabPort,
    ) -> (Result<LoopRunResult, LoopError>, WaitWatch) {
        self.deliver_due_once_with_hook_and_watch(
            loop_id,
            source,
            now_ms,
            port,
            |_engine, _port| {},
        )
    }

    /// Same as [`Self::deliver_due_once`], invoking `after_paste` strictly
    /// between `paste_only` and `pre_enter_observe` so tests can inject
    /// mid-flight job-generation changes or removals deterministically.
    pub fn deliver_due_once_with_hook<F>(
        &mut self,
        loop_id: &str,
        source: AttemptSource,
        now_ms: u64,
        port: &dyn LoopTabPort,
        after_paste: F,
    ) -> Result<LoopRunResult, LoopError>
    where
        F: FnOnce(&mut LoopEngine, &dyn LoopTabPort),
    {
        self.deliver_due_once_with_hook_and_watch(loop_id, source, now_ms, port, after_paste)
            .0
    }

    fn deliver_due_once_with_hook_and_watch<F>(
        &mut self,
        loop_id: &str,
        source: AttemptSource,
        now_ms: u64,
        port: &dyn LoopTabPort,
        after_paste: F,
    ) -> (Result<LoopRunResult, LoopError>, WaitWatch)
    where
        F: FnOnce(&mut LoopEngine, &dyn LoopTabPort),
    {
        let obs = port.observe();
        let (prompt, expected_binding) = {
            let Some(rec) = self.engine.get(loop_id) else {
                return (Err(LoopError::NotFound(loop_id.into())), WaitWatch::None);
            };
            (rec.prompt.clone(), rec.binding.clone())
        };

        // Durable write-ahead persistence of `InFlight` (including expected job
        // generation and raw report_seq) happens inside `begin_delivery` before
        // `paste_only` is ever invoked.
        let ticket = match self.engine.begin_delivery_with_watch_flag(
            loop_id,
            source,
            &obs,
            now_ms,
            self.store.as_ref(),
        ) {
            Ok(ticket) => ticket,
            Err((err, wait_watch)) => return (Err(err), wait_watch),
        };
        let expected_job = ticket.expected_job();

        let paste_ok = port
            .paste_only_for_target(&prompt, &expected_binding, expected_job)
            .is_ok();
        after_paste(&mut self.engine, port);
        let mut pre_enter = port.pre_enter_observe(&prompt);
        let post_pre_obs = port.observe();
        let obs_matches_expected = post_pre_obs.channel == expected_binding.channel
            && post_pre_obs.profile == expected_binding.profile
            && post_pre_obs.tab_id == expected_binding.tab_id
            && post_pre_obs.conversation_id.as_deref()
                == Some(expected_binding.conversation_id.as_str())
            && post_pre_obs.live_job == Some(expected_job);
        let pre_enter_seq = if obs_matches_expected {
            Some(post_pre_obs.report_seq)
        } else {
            // Never attribute a foreign job/binding/conversation's report_seq to
            // this attempt, and fail closed before Enter while preserving the
            // trusted pre-paste baseline.
            pre_enter.channel = post_pre_obs.channel;
            pre_enter.profile = post_pre_obs.profile;
            pre_enter.tab_id = post_pre_obs.tab_id;
            pre_enter.conversation_id = post_pre_obs.conversation_id;
            pre_enter.live_job = post_pre_obs.live_job;
            None
        };

        let enter_report_seq = Cell::new(None);
        let mut outcome = match self.engine.finish_delivery_with_confirm_and_seq(
            ticket,
            &pre_enter,
            paste_ok,
            Vec::new(),
            now_ms,
            self.store.as_ref(),
            pre_enter_seq,
            || {
                let (confirm, seq) = port.confirm_and_submit_enter_for_target(
                    &expected_binding,
                    expected_job,
                    &prompt,
                );
                enter_report_seq.set(Some(seq));
                (confirm, Some(seq))
            },
        ) {
            Ok(outcome) => outcome,
            Err(err) => return (Err(err), WaitWatch::None),
        };

        // Always drain and return human keys buffered during delivery,
        // whether Enter succeeded, aborted, or was invalidated mid-flight.
        outcome.returned_human_keys = port.drain_buffered_human_keys();

        (
            Ok(LoopRunResult {
                outcome,
                enter_report_seq: enter_report_seq.get(),
            }),
            WaitWatch::None,
        )
    }

    /// Stage the resolution on a clone and commit to memory ONLY after durable
    /// persistence succeeds, so a failed save never clears `pending_review` or
    /// `TabHold`.
    pub fn resolve_unknown_and_save(
        &mut self,
        loop_id: &str,
        resolution: UnknownResolution,
        now_ms: u64,
    ) -> Result<(), LoopError> {
        let mut staged = self.engine.clone();
        staged.resolve_unknown(loop_id, resolution, now_ms)?;
        self.store.save(&staged.snapshot())?;
        self.engine = staged;
        Ok(())
    }
}
