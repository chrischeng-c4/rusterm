//! Same-conversation tab loops (#398): pure model, controllable clock,
//! unified safety gate, attempt ledger, and `0600` atomic store.

mod daemon;
mod identity;
mod os_source;
mod store;

pub use daemon::{DaemonLoopDriver, LoopRunResult, LoopTabPort};
pub use identity::{AgentKind, ConversationResolver, LiveConversationSource, SyntheticAgentRecord};
pub use os_source::{
    default_os_evidence_query, ClaudePidMeta, NoopOsEvidenceQuery, OsConversationAdapter,
    OsEvidenceQuery, OsProcessEntry,
};
pub use store::FileLoopStore;

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

/// Minimum allowed loop interval (1 minute).
pub const MIN_INTERVAL_MS: u64 = 60_000;
/// Maximum loops allowed on a single tab.
pub const MAX_LOOPS_PER_TAB: usize = 20;
/// Maximum UTF-8 byte length for a same-conversation typed prompt.
pub const MAX_PROMPT_BYTES: usize = 64 * 1024;

/// Permanent 4-part binding for a same-conversation loop.
///
/// The foreground `live_job` (with generation) is NOT part of this permanent
/// binding; it is checked per single delivery attempt from pre-paste through
/// Enter.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LoopBinding {
    pub channel: String,
    pub profile: String,
    pub tab_id: String,
    pub conversation_id: String,
}

/// Foreground job identity with generation to catch PID/job reuse mid-delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JobIdentity {
    pub job_id: u32,
    pub generation: u64,
}

/// Single-use opaque delivery ticket minted only after full gate pass and
/// durable `InFlight` attempt persistence.
///
/// Private fields prevent callers from forging the target binding or expected
/// job identity on `finish_delivery`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryTicket {
    loop_id: String,
    attempt_id: u64,
    expected_job: JobIdentity,
    source: AttemptSource,
}

impl DeliveryTicket {
    pub fn loop_id(&self) -> &str {
        &self.loop_id
    }

    pub fn attempt_id(&self) -> u64 {
        self.attempt_id
    }

    pub fn expected_job(&self) -> JobIdentity {
        self.expected_job
    }

    pub fn source(&self) -> AttemptSource {
        self.source
    }
}

/// Verified caller identity derived from peer/session context on the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallerContext {
    pub channel: String,
    pub profile: String,
    pub verified: bool,
}

/// Trigger source recorded on every delivery attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptSource {
    Scheduled,
    Catchup,
    Manual,
    Restart,
}

/// Outcome recorded on every delivery attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptOutcome {
    InFlight,
    Delivered,
    Blocked,
    Stopped,
    UnknownAfterCrash,
}

/// Persistent delivery attempt record (never stores prompt body text).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryAttempt {
    pub attempt_id: u64,
    pub at_ms: u64,
    pub source: AttemptSource,
    pub outcome: AttemptOutcome,
    pub reason: String,
    /// Expected foreground job identity recorded with the durable `InFlight` intent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_job: Option<JobIdentity>,
    /// Raw OSC 7501 `report_seq` recorded with the attempt (never contains prompt text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_seq: Option<u64>,
}

/// Specification passed when creating a same-conversation loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewLoopSpec {
    pub binding: LoopBinding,
    pub label: String,
    pub prompt: String,
    pub interval_ms: u64,
}

/// Partial update allowed for an existing loop (never alters binding or holds).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoopEdit {
    pub label: Option<String>,
    pub prompt: Option<String>,
    pub interval_ms: Option<u64>,
}

/// Persisted state of one same-conversation loop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopRecord {
    pub id: String,
    pub binding: LoopBinding,
    pub label: String,
    pub prompt: String,
    pub interval_ms: u64,
    pub next_due_ms: u64,
    pub orig_due_ms: Option<u64>,
    pub missed_count: u64,
    pub waiting_reason: Option<String>,
    pub paused_individual: bool,
    pub paused_by_global: bool,
    pub pending_review: bool,
    #[serde(default)]
    pub last_delivered_report_seq: Option<u64>,
    pub attempts: Vec<DeliveryAttempt>,
}

/// Foreground agent status observed on a tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentStatus {
    Done,
    Idle,
    Working,
    Blocked,
    Error,
}

/// Input-box condition observed on a tab (whitespace-only counts as Draft).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoxState {
    Empty,
    Draft(String),
    HalfLine,
    Menu,
    ShellMode,
    Unknown,
}

/// Source-tab question panel state (`ask.user`), including routed/folded states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuestionState {
    None,
    OpenHere,
    RoutedToConsole,
    Folded,
    Unverifiable,
}

/// Snapshot of a tab evaluated by the unified safety gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabObservation {
    pub channel: String,
    pub profile: String,
    pub tab_id: String,
    pub numeric_session_id: u64,
    pub conversation_id: Option<String>,
    pub live_job: Option<JobIdentity>,
    pub tab_started: bool,
    pub trusted_foreground_agent: bool,
    pub status: Option<AgentStatus>,
    /// True when any OSC 7501 record (including sub-tasks) is Working/Blocked,
    /// so a stale Done can never mask active work or a prompt.
    pub any_working_or_blocked: bool,
    /// True when `Idle` came from dismissing/acknowledging a `Done`/`Error` notice.
    pub status_from_ack: bool,
    pub bracketed_paste: bool,
    pub box_state: BoxState,
    pub question: QuestionState,
    /// Previous loop turn has been confirmed received and completed.
    pub previous_turn_completed: bool,
    /// Monotonic sequence number of the raw foreground OSC 7501 report.
    pub report_seq: u64,
    /// Last human key age in milliseconds (must NOT trigger Ember 10m hold).
    pub last_human_key_age_ms: Option<u64>,
    pub daemon_supports_gate: bool,
}

/// Result reported by the injected Enter-confirmation callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnterConfirm {
    Confirmed,
    NotSent,
    Unknown,
}

/// Second-phase observation right after bracketed paste and before Enter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreEnterObservation {
    pub channel: String,
    pub profile: String,
    pub tab_id: String,
    pub conversation_id: Option<String>,
    pub live_job: Option<JobIdentity>,
    pub pasted_text_matches_verbatim: bool,
    pub new_prompt_or_menu_or_shell: bool,
}

/// Decision returned by the unified safety gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateDecision {
    Allow { live_job: JobIdentity },
    Wait { reason: String },
    Stop { reason: String },
}

/// Human resolution for an `unknown_after_crash` attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnknownResolution {
    MarkSent,
    MarkNotSent,
}

/// Outcome of a single delivery attempt (including buffered human keys).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryOutcome {
    pub attempt: DeliveryAttempt,
    pub sent_enter: bool,
    pub cleared_input: bool,
    pub returned_human_keys: Vec<u8>,
}

/// Errors returned by the loop model, scheduler, and store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoopError {
    Unimplemented(&'static str),
    InvalidInterval,
    TooManyLoopsOnTab,
    PromptTooLarge,
    UnsafeControlChar,
    UnauthorizedCaller,
    NotFound(String),
    Paused,
    PendingReview,
    BindingChanged,
    InvalidTicket,
    DuplicateAttempt,
    StoreFailed(String),
}

/// Persistent tab-level unknown-outcome hold (never stores prompt body).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabHold {
    pub channel: String,
    pub profile: String,
    pub tab_id: String,
    pub loop_id: String,
    pub attempt_id: u64,
    pub at_ms: u64,
    pub reason: String,
    /// Expected foreground job `(pgid, leader_born_us)` recorded with the
    /// held unknown attempt, used by `resolve_tab_hold(MarkSent)` after removal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_job: Option<JobIdentity>,
    /// Raw foreground `report_seq` recorded with the held unknown attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_seq: Option<u64>,
}

/// Persistent tab-level turn-completion barrier (never stores prompt body).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabBarrierRecord {
    pub channel: String,
    pub profile: String,
    pub tab_id: String,
    pub delivered_report_seq: u64,
    /// Foreground job `(pgid, leader_born_us)` that produced `delivered_report_seq`.
    /// Omitted in legacy v2 files (defaults to `None`, which stays conservative
    /// across job switches).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_job: Option<JobIdentity>,
    /// True once the previous turn barrier has been genuinely satisfied by a
    /// verified `Working -> Done` sequence on the same job/generation, so a
    /// subsequent `MarkNotSent` resolution across restarts never resurrects the
    /// already-satisfied barrier from record-level history.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub completed: bool,
}

/// Versioned snapshot persisted by `FileLoopStore` (v2 envelope; bare
/// `Vec<LoopRecord>` JSON remains readable for backwards compatibility).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopSnapshot {
    pub version: u32,
    pub records: Vec<LoopRecord>,
    #[serde(default)]
    pub tab_holds: Vec<TabHold>,
    #[serde(default)]
    pub tab_barriers: Vec<TabBarrierRecord>,
}

/// Result of loading a full versioned [`LoopSnapshot`] from disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotLoadResult {
    pub snapshot: LoopSnapshot,
    pub corrupt_backup: Option<std::path::PathBuf>,
    pub warning: Option<String>,
}

/// Identity-isolated key preventing hold/barrier leakage across channels or profiles.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct TabKey {
    channel: String,
    profile: String,
    tab_id: String,
}

impl TabKey {
    fn from_binding(binding: &LoopBinding) -> Self {
        Self {
            channel: binding.channel.clone(),
            profile: binding.profile.clone(),
            tab_id: binding.tab_id.clone(),
        }
    }

    fn from_obs(obs: &TabObservation) -> Self {
        Self {
            channel: obs.channel.clone(),
            profile: obs.profile.clone(),
            tab_id: obs.tab_id.clone(),
        }
    }

    fn from_hold(hold: &TabHold) -> Self {
        Self {
            channel: hold.channel.clone(),
            profile: hold.profile.clone(),
            tab_id: hold.tab_id.clone(),
        }
    }

    fn from_barrier(barrier: &TabBarrierRecord) -> Self {
        Self {
            channel: barrier.channel.clone(),
            profile: barrier.profile.clone(),
            tab_id: barrier.tab_id.clone(),
        }
    }
}

/// Monotonic/epoch millisecond clock abstraction for the daemon loop scheduler.
/// Production uses [`SystemLoopClock`]; tests inject a deterministic fake clock.
pub trait LoopClock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// Real wall-clock millisecond source backed by [`std::time::SystemTime`].
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemLoopClock;

impl LoopClock for SystemLoopClock {
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u64::MAX as u128) as u64
    }
}

/// Persistence boundary for atomic `0600` versioned snapshot storage and fault
/// injection in tests. Always persists full [`LoopSnapshot`] (records,
/// prompt-free `tab_holds`, and `tab_barriers`).
pub trait LoopStore: Send + Sync {
    fn save(&self, snapshot: &LoopSnapshot) -> Result<(), LoopError>;
    fn load(&self) -> Result<SnapshotLoadResult, LoopError>;
}

/// Parse an interval string (`1m`, `10m`, `2h`, `1d`) into milliseconds.
pub fn parse_interval_ms(raw: &str) -> Result<u64, LoopError> {
    if !raw.is_ascii() || raw.len() < 2 {
        return Err(LoopError::InvalidInterval);
    }
    let (num_str, unit) = raw.split_at(raw.len() - 1);
    if !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(LoopError::InvalidInterval);
    }
    let value: u64 = num_str.parse().map_err(|_| LoopError::InvalidInterval)?;
    let multiplier = match unit {
        "m" => 60_000u64,
        "h" => 3_600_000u64,
        "d" => 86_400_000u64,
        _ => return Err(LoopError::InvalidInterval),
    };
    let ms = value
        .checked_mul(multiplier)
        .ok_or(LoopError::InvalidInterval)?;
    validate_interval_ms(ms)?;
    Ok(ms)
}

/// Format a loop attempt or diagnostic line without leaking the prompt body.
pub fn format_safe_log_line(record: &LoopRecord, attempt: &DeliveryAttempt) -> String {
    let source = match attempt.source {
        AttemptSource::Scheduled => "scheduled",
        AttemptSource::Catchup => "catchup",
        AttemptSource::Manual => "manual",
        AttemptSource::Restart => "restart",
    };
    let outcome = match attempt.outcome {
        AttemptOutcome::InFlight => "in_flight",
        AttemptOutcome::Delivered => "delivered",
        AttemptOutcome::Blocked => "blocked",
        AttemptOutcome::Stopped => "stopped",
        AttemptOutcome::UnknownAfterCrash => "unknown_after_crash",
    };
    format!(
        "loop_id={} attempt_id={} at_ms={} source={} outcome={} reason={}",
        record.id, attempt.attempt_id, attempt.at_ms, source, outcome, attempt.reason
    )
}

#[derive(Clone, Debug)]
struct ActiveTicket {
    loop_id: String,
    binding: LoopBinding,
    expected_job: JobIdentity,
    source: AttemptSource,
    begin_report_seq: u64,
    invalidated_reason: Option<&'static str>,
}

#[derive(Debug, Default)]
struct BarrierSeq(AtomicU64);

impl BarrierSeq {
    fn new(val: u64) -> Self {
        Self(AtomicU64::new(val))
    }

    fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    fn raise(&self, val: u64) {
        self.0.fetch_max(val, Ordering::Relaxed);
    }
}

impl Clone for BarrierSeq {
    fn clone(&self) -> Self {
        Self::new(self.get())
    }
}

impl PartialEq for BarrierSeq {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

impl Eq for BarrierSeq {}

#[derive(Debug, Default)]
struct OtherJobWorking(Mutex<Option<(JobIdentity, u64)>>);

impl OtherJobWorking {
    fn record(&self, job: JobIdentity, seq: u64) {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match *slot {
            Some((prev_job, prev_seq)) if prev_job == job => {
                if seq > prev_seq {
                    *slot = Some((job, seq));
                }
            }
            _ => {
                *slot = Some((job, seq));
            }
        }
    }

    fn get(&self) -> Option<(JobIdentity, u64)> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Clone for OtherJobWorking {
    fn clone(&self) -> Self {
        Self(Mutex::new(self.get()))
    }
}

impl PartialEq for OtherJobWorking {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

impl Eq for OtherJobWorking {}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TabTurnBarrier {
    delivered_job: Option<JobIdentity>,
    delivered_report_seq: u64,
    new_working_seq: BarrierSeq,
    /// Per-job fresh `Working` evidence when crossing from a known
    /// `delivered_job` to a different verified `(pgid, generation)` or when
    /// evaluating a legacy/unknown (`delivered_job == None`) barrier.
    other_job_working: OtherJobWorking,
    /// True once this barrier has been genuinely satisfied and persisted
    /// alongside a newer `InFlight` attempt.
    completed: bool,
    /// In-memory-only durable floor written into `TabBarrierRecord` when
    /// `snapshot()` exports a barrier whose Enter confirmation already
    /// observed a fresh `Working` report (`enter_seq > intent_seq`).
    /// Keeps memory able to accept the subsequent `Done` while ensuring
    /// `store.save(&engine.snapshot())` preserves the higher floor on restart.
    persisted_delivered_report_seq: Option<u64>,
}

/// Pure in-memory scheduler & state machine driven by an injected fake clock.
#[derive(Clone, Debug)]
pub struct LoopEngine {
    records: Vec<LoopRecord>,
    next_loop_seq: u64,
    next_attempt_id: u64,
    active_tickets: BTreeMap<u64, ActiveTicket>,
    tab_barriers: BTreeMap<TabKey, TabTurnBarrier>,
    tab_holds: BTreeMap<TabKey, TabHold>,
    last_unknown_report_seq: BTreeMap<String, u64>,
}

impl Default for LoopEngine {
    fn default() -> Self {
        Self {
            records: Vec::new(),
            next_loop_seq: 1,
            next_attempt_id: 1,
            active_tickets: BTreeMap::new(),
            tab_barriers: BTreeMap::new(),
            tab_holds: BTreeMap::new(),
            last_unknown_report_seq: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum WaitWatch {
    #[default]
    None,
    InputClear,
    BracketedPasteEnabled,
    RawDeliverableAfter {
        expected_job: JobIdentity,
        after_seq: u64,
    },
}

struct GateEvaluation {
    decision: GateDecision,
    wait_watch: WaitWatch,
}

impl LoopEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(
        &mut self,
        caller: &CallerContext,
        spec: NewLoopSpec,
        now_ms: u64,
    ) -> Result<LoopRecord, LoopError> {
        verify_caller(caller, &spec.binding)?;
        validate_interval_ms(spec.interval_ms)?;
        validate_text(&spec.label)?;
        validate_prompt(&spec.prompt)?;

        let target_key = TabKey::from_binding(&spec.binding);
        let tab_count = self
            .records
            .iter()
            .filter(|r| TabKey::from_binding(&r.binding) == target_key)
            .count();
        if tab_count >= MAX_LOOPS_PER_TAB {
            return Err(LoopError::TooManyLoopsOnTab);
        }

        let id = self.alloc_loop_id();
        let record = LoopRecord {
            id,
            binding: spec.binding,
            label: spec.label,
            prompt: spec.prompt,
            interval_ms: spec.interval_ms,
            next_due_ms: now_ms.saturating_add(spec.interval_ms),
            orig_due_ms: None,
            missed_count: 0,
            waiting_reason: None,
            paused_individual: false,
            paused_by_global: false,
            pending_review: false,
            last_delivered_report_seq: None,
            attempts: Vec::new(),
        };
        self.records.push(record.clone());
        Ok(record)
    }

    pub fn get(&self, loop_id: &str) -> Option<&LoopRecord> {
        self.records.iter().find(|r| r.id == loop_id)
    }

    pub fn list(&self) -> &[LoopRecord] {
        &self.records
    }

    pub fn tab_holds(&self) -> Vec<TabHold> {
        self.tab_holds.values().cloned().collect()
    }

    /// Export the complete v2 state snapshot including prompt-free tab holds
    /// and turn-completion barriers.
    pub fn snapshot(&self) -> LoopSnapshot {
        let tab_barriers = self
            .tab_barriers
            .iter()
            .map(|(k, b)| TabBarrierRecord {
                channel: k.channel.clone(),
                profile: k.profile.clone(),
                tab_id: k.tab_id.clone(),
                delivered_report_seq: b
                    .persisted_delivered_report_seq
                    .unwrap_or(b.delivered_report_seq),
                delivered_job: b.delivered_job,
                completed: b.completed,
            })
            .collect();
        LoopSnapshot {
            version: 2,
            records: self.records.clone(),
            tab_holds: self.tab_holds(),
            tab_barriers,
        }
    }

    pub fn evaluate_gate(
        &self,
        loop_id: &str,
        obs: &TabObservation,
    ) -> Result<GateDecision, LoopError> {
        let rec = self
            .get(loop_id)
            .ok_or_else(|| LoopError::NotFound(loop_id.into()))?;
        Ok(self.evaluate_gate_for_record(rec, obs))
    }

    pub fn on_tick(
        &mut self,
        now_ms: u64,
        obs: &TabObservation,
    ) -> Result<Vec<(String, GateDecision)>, LoopError> {
        Ok(self
            .on_tick_with_watch(now_ms, obs)?
            .into_iter()
            .map(|(id, decision, _)| (id, decision))
            .collect())
    }

    pub(crate) fn on_tick_with_watch(
        &mut self,
        now_ms: u64,
        obs: &TabObservation,
    ) -> Result<Vec<(String, GateDecision, WaitWatch)>, LoopError> {
        let mut decisions = Vec::new();
        let mut allowed_on_tab = false;
        let mut stopped_events: Vec<(usize, String)> = Vec::new();

        for idx in 0..self.records.len() {
            if self.records[idx].binding.channel != obs.channel
                || self.records[idx].binding.profile != obs.profile
                || self.records[idx].binding.tab_id != obs.tab_id
            {
                continue;
            }
            if is_paused(&self.records[idx]) || self.records[idx].pending_review {
                continue;
            }
            if now_ms < self.records[idx].next_due_ms {
                continue;
            }

            let eval = if allowed_on_tab {
                GateEvaluation {
                    decision: GateDecision::Wait {
                        reason: "同分頁已有排程待送，序列等待中".into(),
                    },
                    wait_watch: WaitWatch::None,
                }
            } else {
                self.evaluate_gate_for_record_with_meta(&self.records[idx], obs)
            };

            let rec_id = self.records[idx].id.clone();
            let watch = match &eval.decision {
                GateDecision::Allow { .. } => {
                    allowed_on_tab = true;
                    WaitWatch::None
                }
                GateDecision::Wait { reason } => {
                    let rec = &mut self.records[idx];
                    if rec.orig_due_ms.is_none() {
                        rec.orig_due_ms = Some(rec.next_due_ms);
                    }
                    let elapsed = now_ms.saturating_sub(rec.next_due_ms);
                    let newly_missed = elapsed / rec.interval_ms + 1;
                    rec.missed_count = rec.missed_count.max(newly_missed);
                    rec.waiting_reason = Some(reason.clone());
                    eval.wait_watch
                }
                GateDecision::Stop { reason } => {
                    stopped_events.push((idx, reason.clone()));
                    WaitWatch::None
                }
            };
            decisions.push((rec_id, eval.decision, watch));
        }

        for (idx, reason) in stopped_events {
            self.stop_record_at(idx, AttemptSource::Scheduled, now_ms, &reason);
        }

        Ok(decisions)
    }

    pub fn next_wake_ms(&self, now_ms: u64) -> Option<u64> {
        let mut earliest: Option<u64> = None;
        for rec in &self.records {
            if is_paused(rec) || rec.pending_review {
                continue;
            }
            if rec.next_due_ms <= now_ms && rec.waiting_reason.is_some() {
                // Overdue and blocked: sleep until a state-change event instead of spinning.
                continue;
            }
            let candidate = rec.next_due_ms;
            earliest = Some(match earliest {
                Some(prev) => prev.min(candidate),
                None => candidate,
            });
        }
        earliest
    }

    pub fn pause(&mut self, loop_id: &str) -> Result<(), LoopError> {
        let rec = self
            .find_mut(loop_id)
            .ok_or_else(|| LoopError::NotFound(loop_id.into()))?;
        rec.paused_individual = true;
        clear_pending(rec);
        for ticket in self.active_tickets.values_mut() {
            if ticket.loop_id == loop_id && ticket.invalidated_reason.is_none() {
                ticket.invalidated_reason = Some("投遞途中已暫停，未送出 Enter");
            }
        }
        Ok(())
    }

    pub fn resume(&mut self, loop_id: &str, now_ms: u64) -> Result<(), LoopError> {
        let rec = self
            .find_mut(loop_id)
            .ok_or_else(|| LoopError::NotFound(loop_id.into()))?;
        rec.paused_individual = false;
        clear_pending(rec);
        rec.waiting_reason = None;
        rec.next_due_ms = now_ms.saturating_add(rec.interval_ms);
        Ok(())
    }

    pub fn pause_all(&mut self) -> Result<(), LoopError> {
        for rec in &mut self.records {
            rec.paused_by_global = true;
            clear_pending(rec);
        }
        for ticket in self.active_tickets.values_mut() {
            if ticket.invalidated_reason.is_none() {
                ticket.invalidated_reason = Some("投遞途中已暫停全部，未送出 Enter");
            }
        }
        Ok(())
    }

    pub fn resume_all(&mut self, now_ms: u64) -> Result<(), LoopError> {
        for rec in &mut self.records {
            rec.paused_by_global = false;
            clear_pending(rec);
            if !rec.paused_individual {
                rec.waiting_reason = None;
                rec.next_due_ms = now_ms.saturating_add(rec.interval_ms);
            }
        }
        Ok(())
    }

    pub fn edit(
        &mut self,
        caller: &CallerContext,
        loop_id: &str,
        edit: LoopEdit,
        now_ms: u64,
    ) -> Result<LoopRecord, LoopError> {
        let idx = self
            .records
            .iter()
            .position(|r| r.id == loop_id)
            .ok_or_else(|| LoopError::NotFound(loop_id.into()))?;

        verify_caller(caller, &self.records[idx].binding)?;
        if let Some(ref label) = edit.label {
            validate_text(label)?;
        }
        if let Some(ref prompt) = edit.prompt {
            validate_prompt(prompt)?;
        }
        if let Some(interval_ms) = edit.interval_ms {
            validate_interval_ms(interval_ms)?;
        }

        let rec = &mut self.records[idx];
        if let Some(label) = edit.label {
            rec.label = label;
        }
        if let Some(prompt) = edit.prompt {
            rec.prompt = prompt;
        }
        if let Some(interval_ms) = edit.interval_ms {
            rec.interval_ms = interval_ms;
            if !is_paused(rec) {
                rec.next_due_ms = now_ms.saturating_add(interval_ms);
            }
        }
        let edited = rec.clone();
        for ticket in self.active_tickets.values_mut() {
            if ticket.loop_id == loop_id && ticket.invalidated_reason.is_none() {
                ticket.invalidated_reason = Some("投遞途中排程已編輯，未送出 Enter");
            }
        }
        // Editing never clears `pending_review`, never alters `binding`, and never sends.
        Ok(edited)
    }

    pub fn remove(&mut self, loop_id: &str) -> Result<LoopRecord, LoopError> {
        let idx = self
            .records
            .iter()
            .position(|r| r.id == loop_id)
            .ok_or_else(|| LoopError::NotFound(loop_id.into()))?;
        let mut removed = self.records.remove(idx);
        clear_pending(&mut removed);
        let key = TabKey::from_binding(&removed.binding);
        if removed.pending_review {
            let (attempt_id, at_ms, reason, expected_job, report_seq) = removed
                .attempts
                .iter()
                .rev()
                .find(|a| a.outcome == AttemptOutcome::UnknownAfterCrash)
                .map(|a| {
                    (
                        a.attempt_id,
                        a.at_ms,
                        a.reason.clone(),
                        a.expected_job,
                        a.report_seq,
                    )
                })
                .unwrap_or((0, 0, "待查（不重送）".into(), None, None));
            match self.tab_holds.get_mut(&key) {
                Some(existing) => {
                    if existing.loop_id == removed.id && existing.attempt_id == attempt_id {
                        if existing.expected_job.is_none() {
                            existing.expected_job = expected_job;
                        }
                        if existing.report_seq.is_none() {
                            existing.report_seq = report_seq;
                        }
                    }
                }
                None => {
                    self.tab_holds.insert(
                        key.clone(),
                        TabHold {
                            channel: removed.binding.channel.clone(),
                            profile: removed.binding.profile.clone(),
                            tab_id: removed.binding.tab_id.clone(),
                            loop_id: removed.id.clone(),
                            attempt_id,
                            at_ms,
                            reason,
                            expected_job,
                            report_seq,
                        },
                    );
                }
            }
        }
        if let Some(seq) = removed.last_delivered_report_seq {
            let entry = self.tab_barriers.entry(key).or_insert(TabTurnBarrier {
                delivered_job: None,
                delivered_report_seq: seq,
                new_working_seq: BarrierSeq::new(0),
                other_job_working: OtherJobWorking::default(),
                completed: false,
                persisted_delivered_report_seq: None,
            });
            if entry.delivered_job.is_none() && !entry.completed {
                entry.delivered_report_seq = entry.delivered_report_seq.max(seq);
            }
        }
        for ticket in self.active_tickets.values_mut() {
            if ticket.loop_id == loop_id && ticket.invalidated_reason.is_none() {
                ticket.invalidated_reason = Some("投遞途中排程已移除，未送出 Enter");
            }
        }
        Ok(removed)
    }

    pub fn restore(&mut self, mut record: LoopRecord, _now_ms: u64) -> Result<(), LoopError> {
        let target_key = TabKey::from_binding(&record.binding);
        let tab_count = self
            .records
            .iter()
            .filter(|r| TabKey::from_binding(&r.binding) == target_key)
            .count();
        if tab_count >= MAX_LOOPS_PER_TAB {
            return Err(LoopError::TooManyLoopsOnTab);
        }
        record.paused_individual = true;
        clear_pending(&mut record);
        record.waiting_reason = None;
        if record.pending_review {
            self.ensure_tab_hold(&record, 0, 0, "待查（不重送）");
        }
        self.bump_counters_for(&record);
        self.records.push(record);
        Ok(())
    }

    pub fn run_now(
        &mut self,
        caller: &CallerContext,
        loop_id: &str,
        obs: &TabObservation,
        now_ms: u64,
    ) -> Result<GateDecision, LoopError> {
        let idx = self
            .records
            .iter()
            .position(|r| r.id == loop_id)
            .ok_or_else(|| LoopError::NotFound(loop_id.into()))?;

        verify_caller(caller, &self.records[idx].binding)?;
        if is_paused(&self.records[idx]) {
            return Err(LoopError::Paused);
        }
        if self.records[idx].pending_review
            || self
                .tab_holds
                .contains_key(&TabKey::from_binding(&self.records[idx].binding))
        {
            return Err(LoopError::PendingReview);
        }

        let decision = self.evaluate_gate_for_record(&self.records[idx], obs);
        if let GateDecision::Stop { ref reason } = decision {
            self.stop_record_at(idx, AttemptSource::Manual, now_ms, reason);
        }
        Ok(decision)
    }

    /// Run full safety gate, persist a unique `InFlight` attempt via `store`,
    /// and only then mint a single-use [`DeliveryTicket`].
    pub fn begin_delivery(
        &mut self,
        loop_id: &str,
        source: AttemptSource,
        obs: &TabObservation,
        now_ms: u64,
        store: &dyn LoopStore,
    ) -> Result<DeliveryTicket, LoopError> {
        self.begin_delivery_with_watch_flag(loop_id, source, obs, now_ms, store)
            .map_err(|(err, _)| err)
    }

    pub(crate) fn begin_delivery_with_watch_flag(
        &mut self,
        loop_id: &str,
        source: AttemptSource,
        obs: &TabObservation,
        now_ms: u64,
        store: &dyn LoopStore,
    ) -> Result<DeliveryTicket, (LoopError, WaitWatch)> {
        let idx = self
            .records
            .iter()
            .position(|r| r.id == loop_id)
            .ok_or_else(|| (LoopError::NotFound(loop_id.into()), WaitWatch::None))?;

        if is_paused(&self.records[idx]) {
            return Err((LoopError::Paused, WaitWatch::None));
        }
        if self.records[idx].pending_review
            || self
                .tab_holds
                .contains_key(&TabKey::from_binding(&self.records[idx].binding))
        {
            return Err((LoopError::PendingReview, WaitWatch::None));
        }
        if matches!(
            source,
            AttemptSource::Scheduled | AttemptSource::Catchup | AttemptSource::Restart
        ) && now_ms < self.records[idx].next_due_ms
        {
            return Err((
                LoopError::StoreFailed(format!(
                    "loop not yet due: now={now_ms} < next_due={}",
                    self.records[idx].next_due_ms
                )),
                WaitWatch::None,
            ));
        }

        let target_key = TabKey::from_binding(&self.records[idx].binding);
        if self
            .active_tickets
            .values()
            .any(|t| TabKey::from_binding(&t.binding) == target_key)
        {
            return Err((LoopError::DuplicateAttempt, WaitWatch::None));
        }

        let eval = self.evaluate_gate_for_record_with_meta(&self.records[idx], obs);
        let live_job = match eval.decision {
            GateDecision::Allow { live_job } => live_job,
            GateDecision::Stop { reason } => {
                self.stop_record_at(idx, source, now_ms, &reason);
                store
                    .save(&self.snapshot())
                    .map_err(|err| (err, WaitWatch::None))?;
                return Err((LoopError::BindingChanged, WaitWatch::None));
            }
            GateDecision::Wait { reason } => {
                let next_reason = Some(reason.clone());
                let changed = if matches!(
                    source,
                    AttemptSource::Scheduled | AttemptSource::Catchup | AttemptSource::Restart
                ) {
                    let overdue = now_ms.saturating_sub(self.records[idx].next_due_ms);
                    let missed = overdue
                        .checked_div(self.records[idx].interval_ms)
                        .map(|n| n.saturating_add(1))
                        .unwrap_or(self.records[idx].missed_count.max(1));
                    let next_orig_due = self.records[idx]
                        .orig_due_ms
                        .or(Some(self.records[idx].next_due_ms));
                    let next_missed = self.records[idx].missed_count.max(missed);
                    let changed = self.records[idx].waiting_reason != next_reason
                        || self.records[idx].orig_due_ms != next_orig_due
                        || self.records[idx].missed_count != next_missed;
                    self.records[idx].waiting_reason = next_reason;
                    self.records[idx].orig_due_ms = next_orig_due;
                    self.records[idx].missed_count = next_missed;
                    changed
                } else {
                    // `AttemptSource::Manual`: update ONLY `waiting_reason` — never
                    // fabricate or overwrite pending `orig_due_ms`/`missed_count`/`next_due_ms`.
                    let changed = self.records[idx].waiting_reason != next_reason;
                    self.records[idx].waiting_reason = next_reason;
                    changed
                };
                if changed {
                    store
                        .save(&self.snapshot())
                        .map_err(|err| (err, eval.wait_watch))?;
                }
                return Err((
                    LoopError::StoreFailed(format!("gate blocked: {reason}")),
                    eval.wait_watch,
                ));
            }
        };

        let attempt_id = self.next_attempt_id;
        let attempt = DeliveryAttempt {
            attempt_id,
            at_ms: now_ms,
            source,
            outcome: AttemptOutcome::InFlight,
            reason: "投遞進行中".into(),
            expected_job: Some(live_job),
            report_seq: Some(obs.report_seq),
        };

        let mut staged_snapshot = self.snapshot();
        staged_snapshot.records[idx].attempts.push(attempt);
        // The previous turn barrier has just been verified satisfied by
        // `evaluate_gate_for_record_with_meta` returning `Allow`. Persist
        // `completed = true` alongside the new `InFlight` attempt so a later
        // `MarkNotSent` resolution across restarts never resurrects the
        // already-completed barrier.
        if let Some(b) = staged_snapshot
            .tab_barriers
            .iter_mut()
            .find(|b| TabKey::from_barrier(b) == target_key)
        {
            b.completed = true;
        }
        store
            .save(&staged_snapshot)
            .map_err(|err| (err, WaitWatch::None))?;

        self.next_attempt_id = self.next_attempt_id.saturating_add(1);
        self.records = staged_snapshot.records;
        if let Some(barrier) = self.tab_barriers.get_mut(&target_key) {
            barrier.completed = true;
        }

        let binding = self.records[idx].binding.clone();
        let ticket = DeliveryTicket {
            loop_id: loop_id.into(),
            attempt_id,
            expected_job: live_job,
            source,
        };
        self.active_tickets.insert(
            attempt_id,
            ActiveTicket {
                loop_id: loop_id.into(),
                binding,
                expected_job: live_job,
                source,
                begin_report_seq: obs.report_seq,
                invalidated_reason: None,
            },
        );
        Ok(ticket)
    }

    /// Two-phase delivery completion with an injected Enter-confirmation
    /// callback. The callback runs only after ticket, target, pause/edit/remove,
    /// and pre-Enter checks pass, while the persisted store still holds
    /// `InFlight`. `Delivered` is persisted only after `EnterConfirm::Confirmed`.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_delivery_with_confirm<F>(
        &mut self,
        ticket: DeliveryTicket,
        pre_enter: &PreEnterObservation,
        paste_ok: bool,
        buffered_human_keys: Vec<u8>,
        now_ms: u64,
        store: &dyn LoopStore,
        confirm_enter: F,
    ) -> Result<DeliveryOutcome, LoopError>
    where
        F: FnOnce() -> EnterConfirm,
    {
        self.finish_delivery_with_confirm_and_seq(
            ticket,
            pre_enter,
            paste_ok,
            buffered_human_keys,
            now_ms,
            store,
            None,
            || (confirm_enter(), None),
        )
    }

    /// Internal single-atomic-save variant that persists the updated pre-Enter
    /// `InFlight` intent (latest job generation and raw `report_seq`) before
    /// invoking `confirm_enter`, then captures the Enter-time raw OSC 7501
    /// `report_seq` directly into the one `Delivered` snapshot.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_delivery_with_confirm_and_seq<F>(
        &mut self,
        ticket: DeliveryTicket,
        pre_enter: &PreEnterObservation,
        paste_ok: bool,
        buffered_human_keys: Vec<u8>,
        now_ms: u64,
        store: &dyn LoopStore,
        pre_enter_report_seq: Option<u64>,
        confirm_enter: F,
    ) -> Result<DeliveryOutcome, LoopError>
    where
        F: FnOnce() -> (EnterConfirm, Option<u64>),
    {
        let active = self
            .active_tickets
            .remove(&ticket.attempt_id)
            .ok_or(LoopError::InvalidTicket)?;
        if active.loop_id != ticket.loop_id
            || active.expected_job != ticket.expected_job
            || active.source != ticket.source
        {
            return Err(LoopError::InvalidTicket);
        }

        let Some(idx) = self.records.iter().position(|r| r.id == ticket.loop_id) else {
            let reason = active
                .invalidated_reason
                .unwrap_or("投遞途中排程已移除或分頁已關閉，未送出 Enter");
            let key = TabKey::from_binding(&active.binding);
            let hold = TabHold {
                channel: active.binding.channel.clone(),
                profile: active.binding.profile.clone(),
                tab_id: active.binding.tab_id.clone(),
                loop_id: active.loop_id.clone(),
                attempt_id: ticket.attempt_id,
                at_ms: now_ms,
                reason: reason.into(),
                expected_job: Some(active.expected_job),
                report_seq: Some(active.begin_report_seq),
            };
            self.tab_holds.entry(key).or_insert(hold);
            let _ = store.save(&self.snapshot());
            return Ok(DeliveryOutcome {
                attempt: DeliveryAttempt {
                    attempt_id: ticket.attempt_id,
                    at_ms: now_ms,
                    source: ticket.source,
                    outcome: AttemptOutcome::UnknownAfterCrash,
                    reason: reason.into(),
                    expected_job: Some(active.expected_job),
                    report_seq: Some(active.begin_report_seq),
                },
                sent_enter: false,
                cleared_input: false,
                returned_human_keys: buffered_human_keys,
            });
        };

        let fail_reason = active
            .invalidated_reason
            .or_else(|| check_pre_enter(&active, pre_enter, paste_ok));
        if let Some(reason) = fail_reason {
            let fail_seq = pre_enter_report_seq
                .map_or(active.begin_report_seq, |s| active.begin_report_seq.max(s));
            self.last_unknown_report_seq
                .insert(ticket.loop_id.clone(), fail_seq);
            let attempt =
                self.mark_attempt_unknown(idx, ticket.attempt_id, now_ms, reason, Some(fail_seq));
            let _ = store.save(&self.snapshot());
            return Ok(DeliveryOutcome {
                attempt,
                sent_enter: false,
                cleared_input: false,
                returned_human_keys: buffered_human_keys,
            });
        }

        let mut intent_seq = active.begin_report_seq;
        if let Some(latest_seq) = pre_enter_report_seq {
            intent_seq = intent_seq.max(latest_seq);
            let mut intent_snapshot = self.snapshot();
            if let Some(att) = intent_snapshot.records[idx]
                .attempts
                .iter_mut()
                .find(|a| a.attempt_id == ticket.attempt_id)
            {
                att.expected_job = Some(active.expected_job);
                att.report_seq = Some(intent_seq);
            }
            if store.save(&intent_snapshot).is_err() {
                self.last_unknown_report_seq
                    .insert(ticket.loop_id.clone(), intent_seq);
                let attempt = self.mark_attempt_unknown(
                    idx,
                    ticket.attempt_id,
                    now_ms,
                    "保存 Enter 前投遞意向失敗，未送出 Enter",
                    Some(intent_seq),
                );
                let _ = store.save(&self.snapshot());
                return Ok(DeliveryOutcome {
                    attempt,
                    sent_enter: false,
                    cleared_input: false,
                    returned_human_keys: buffered_human_keys,
                });
            }
            self.records = intent_snapshot.records;
            self.last_unknown_report_seq
                .insert(ticket.loop_id.clone(), intent_seq);
        }

        let (confirm, enter_seq_opt) = confirm_enter();
        let final_seq = enter_seq_opt.unwrap_or(intent_seq).max(intent_seq);
        match confirm {
            EnterConfirm::Confirmed => {}
            EnterConfirm::NotSent => {
                self.last_unknown_report_seq
                    .insert(ticket.loop_id.clone(), final_seq);
                let attempt = self.mark_attempt_unknown(
                    idx,
                    ticket.attempt_id,
                    now_ms,
                    "未確認 Enter 送出，待人工確認",
                    Some(final_seq),
                );
                let _ = store.save(&self.snapshot());
                return Ok(DeliveryOutcome {
                    attempt,
                    sent_enter: false,
                    cleared_input: false,
                    returned_human_keys: buffered_human_keys,
                });
            }
            EnterConfirm::Unknown => {
                self.last_unknown_report_seq
                    .insert(ticket.loop_id.clone(), final_seq);
                let attempt = self.mark_attempt_unknown(
                    idx,
                    ticket.attempt_id,
                    now_ms,
                    "Enter 結果不明，待人工確認",
                    Some(final_seq),
                );
                let _ = store.save(&self.snapshot());
                return Ok(DeliveryOutcome {
                    attempt,
                    sent_enter: false,
                    cleared_input: false,
                    returned_human_keys: buffered_human_keys,
                });
            }
        }

        let mut staged_snapshot = self.snapshot();
        let delivered_attempt = {
            let rec = &mut staged_snapshot.records[idx];
            clear_pending(rec);
            rec.waiting_reason = None;
            rec.next_due_ms = now_ms.saturating_add(rec.interval_ms);
            let next_delivered_seq = rec
                .last_delivered_report_seq
                .map_or(final_seq, |prev| prev.max(final_seq));
            rec.last_delivered_report_seq = Some(next_delivered_seq);
            let att = rec
                .attempts
                .iter_mut()
                .find(|a| a.attempt_id == ticket.attempt_id)
                .ok_or(LoopError::InvalidTicket)?;
            att.at_ms = now_ms;
            att.outcome = AttemptOutcome::Delivered;
            att.reason = "已送出".into();
            att.expected_job = Some(active.expected_job);
            att.report_seq = Some(final_seq);
            att.clone()
        };
        let barrier_key = TabKey::from_binding(&active.binding);
        if let Some(existing) = staged_snapshot
            .tab_barriers
            .iter_mut()
            .find(|b| TabKey::from_barrier(b) == barrier_key)
        {
            if existing.delivered_job == Some(active.expected_job) && !existing.completed {
                existing.delivered_report_seq = existing.delivered_report_seq.max(final_seq);
            } else {
                // Never max report_seq across different foreground jobs/generations.
                existing.delivered_job = Some(active.expected_job);
                existing.delivered_report_seq = final_seq;
            }
            existing.completed = false;
        } else {
            staged_snapshot.tab_barriers.push(TabBarrierRecord {
                channel: active.binding.channel.clone(),
                profile: active.binding.profile.clone(),
                tab_id: active.binding.tab_id.clone(),
                delivered_report_seq: final_seq,
                delivered_job: Some(active.expected_job),
                completed: false,
            });
        }

        if store.save(&staged_snapshot).is_err() {
            self.last_unknown_report_seq
                .insert(ticket.loop_id.clone(), final_seq);
            let attempt = self.mark_attempt_unknown(
                idx,
                ticket.attempt_id,
                now_ms,
                "保存投遞結果失敗，待人工確認",
                Some(final_seq),
            );
            return Ok(DeliveryOutcome {
                attempt,
                sent_enter: false,
                cleared_input: false,
                returned_human_keys: buffered_human_keys,
            });
        }

        self.records = staged_snapshot.records;
        self.last_unknown_report_seq.remove(&ticket.loop_id);
        // Only treat Enter confirmation as a fresh Working report when the raw
        // `enter_seq_opt` returned by `confirm_enter` is strictly greater than
        // BOTH the pre-Enter `intent_seq` and `active.begin_report_seq` (never
        // infer Working from equality or from a maxed baseline).
        let confirmed_working_seq =
            enter_seq_opt.filter(|&seq| seq > intent_seq && seq > active.begin_report_seq);
        let (barrier_delivered_seq, barrier_working_seq, persisted_floor) =
            match confirmed_working_seq {
                Some(working_seq) => (intent_seq, working_seq, Some(final_seq)),
                None => (final_seq, 0, None),
            };
        self.tab_barriers.insert(
            barrier_key,
            TabTurnBarrier {
                delivered_job: Some(active.expected_job),
                delivered_report_seq: barrier_delivered_seq,
                new_working_seq: BarrierSeq::new(barrier_working_seq),
                other_job_working: OtherJobWorking::default(),
                completed: false,
                persisted_delivered_report_seq: persisted_floor,
            },
        );
        Ok(DeliveryOutcome {
            attempt: delivered_attempt,
            sent_enter: true,
            cleared_input: false,
            returned_human_keys: buffered_human_keys,
        })
    }

    pub fn resolve_unknown(
        &mut self,
        loop_id: &str,
        resolution: UnknownResolution,
        now_ms: u64,
    ) -> Result<(), LoopError> {
        let idx = self
            .records
            .iter()
            .position(|r| r.id == loop_id)
            .ok_or_else(|| LoopError::NotFound(loop_id.into()))?;

        if !self.records[idx].pending_review {
            return Err(LoopError::InvalidTicket);
        }

        let attempt_id = self.alloc_attempt_id();
        let (outcome, reason) = match resolution {
            UnknownResolution::MarkSent => (AttemptOutcome::Delivered, "人工標記為已送出"),
            UnknownResolution::MarkNotSent => (AttemptOutcome::Blocked, "人工確認未送出，恢復排程"),
        };

        let (binding, unknown_job, unknown_seq) = {
            let rec = &mut self.records[idx];
            let last_unknown = rec
                .attempts
                .iter()
                .rev()
                .find(|a| a.outcome == AttemptOutcome::UnknownAfterCrash)
                .map(|a| (a.expected_job, a.report_seq));
            rec.pending_review = false;
            clear_pending(rec);
            rec.waiting_reason = None;
            rec.next_due_ms = now_ms.saturating_add(rec.interval_ms);
            let fallback_seq = self.last_unknown_report_seq.remove(&rec.id);
            let (unk_job, unk_seq) = match last_unknown {
                Some((j, s)) => (j, s.or(fallback_seq)),
                None => (None, fallback_seq),
            };
            if matches!(resolution, UnknownResolution::MarkSent) {
                if let Some(seq) = unk_seq {
                    rec.last_delivered_report_seq = Some(
                        rec.last_delivered_report_seq
                            .map_or(seq, |prev| prev.max(seq)),
                    );
                }
            }
            rec.attempts.push(DeliveryAttempt {
                attempt_id,
                at_ms: now_ms,
                source: AttemptSource::Manual,
                outcome,
                reason: reason.into(),
                expected_job: unk_job,
                report_seq: unk_seq,
            });
            (
                rec.binding.clone(),
                unk_job,
                unk_seq.or(rec.last_delivered_report_seq),
            )
        };
        let key = TabKey::from_binding(&binding);
        if matches!(resolution, UnknownResolution::MarkSent) {
            self.install_mark_sent_barrier(&key, unknown_job, unknown_seq);
        }
        let still_held = self
            .records
            .iter()
            .any(|r| TabKey::from_binding(&r.binding) == key && r.pending_review);
        if !still_held {
            self.tab_holds.remove(&key);
        }
        Ok(())
    }

    /// Explicitly clear a persisted tab-level hold even when no surviving loop
    /// remains on the tab (preventing permanent deadlocks after removing the
    /// last held loop). Refuses if any surviving loop on the tab is still
    /// `pending_review`.
    pub fn resolve_tab_hold(
        &mut self,
        caller: &CallerContext,
        tab_id: &str,
        resolution: UnknownResolution,
        _now_ms: u64,
    ) -> Result<(), LoopError> {
        if !caller.verified {
            return Err(LoopError::UnauthorizedCaller);
        }
        let key = TabKey {
            channel: caller.channel.clone(),
            profile: caller.profile.clone(),
            tab_id: tab_id.into(),
        };
        if !self.tab_holds.contains_key(&key) {
            return Err(LoopError::InvalidTicket);
        }
        let still_held = self
            .records
            .iter()
            .any(|r| TabKey::from_binding(&r.binding) == key && r.pending_review);
        if still_held {
            return Err(LoopError::PendingReview);
        }
        if matches!(resolution, UnknownResolution::MarkSent) {
            let held = self.tab_holds.get(&key);
            let hold_job = held.and_then(|h| h.expected_job);
            let hold_seq = held.and_then(|h| h.report_seq);
            self.install_mark_sent_barrier(&key, hold_job, hold_seq);
        }
        self.tab_holds.remove(&key);
        Ok(())
    }

    /// Compute and install the conservative barrier floor shared by both
    /// retained (`resolve_unknown`) and orphan (`resolve_tab_hold`) `MarkSent`
    /// resolutions. Always retires prior `Working` evidence and `completed`.
    /// Never overwrites a higher existing legacy barrier with `0` when the
    /// resolved attempt lacks metadata, and never maxes across different jobs.
    fn install_mark_sent_barrier(
        &mut self,
        key: &TabKey,
        hold_job: Option<JobIdentity>,
        hold_seq: Option<u64>,
    ) {
        let (barrier_job, barrier_seq) = match self.tab_barriers.get(key) {
            Some(existing) => match (existing.delivered_job, hold_job) {
                (_, None) => (
                    existing.delivered_job,
                    existing.delivered_report_seq.max(hold_seq.unwrap_or(0)),
                ),
                (Some(ej), Some(hj)) if ej == hj => (
                    Some(hj),
                    existing.delivered_report_seq.max(hold_seq.unwrap_or(0)),
                ),
                (None, Some(_)) if hold_seq.is_none() => (None, existing.delivered_report_seq),
                (_, Some(hj)) => (Some(hj), hold_seq.unwrap_or(0)),
            },
            None => (hold_job, hold_seq.unwrap_or(0)),
        };
        self.tab_barriers.insert(
            key.clone(),
            TabTurnBarrier {
                delivered_job: barrier_job,
                delivered_report_seq: barrier_seq,
                new_working_seq: BarrierSeq::new(0),
                other_job_working: OtherJobWorking::default(),
                completed: false,
                persisted_delivered_report_seq: None,
            },
        );
    }

    pub fn on_tab_closed(&mut self, tab_id: &str) -> Vec<LoopRecord> {
        let mut matched_scopes = BTreeSet::new();
        for rec in &self.records {
            if rec.binding.tab_id == tab_id {
                matched_scopes.insert(TabKey::from_binding(&rec.binding));
            }
        }
        for ticket in self.active_tickets.values() {
            if ticket.binding.tab_id == tab_id {
                matched_scopes.insert(TabKey::from_binding(&ticket.binding));
            }
        }
        // Ambiguous close across multiple (channel, profile) scopes sharing the
        // same bare tab UUID: fail closed without removing records or tickets.
        if matched_scopes.len() > 1 {
            return Vec::new();
        }
        let mut closed = Vec::new();
        let mut kept = Vec::new();
        for rec in self.records.drain(..) {
            if rec.binding.tab_id == tab_id {
                closed.push(rec);
            } else {
                kept.push(rec);
            }
        }
        self.records = kept;
        for ticket in self.active_tickets.values_mut() {
            if ticket.binding.tab_id == tab_id && ticket.invalidated_reason.is_none() {
                ticket.invalidated_reason = Some("投遞途中分頁已關閉，未送出 Enter");
            }
        }
        closed
    }

    pub fn on_tab_reopened(&mut self, saved: Vec<LoopRecord>) -> Result<(), LoopError> {
        for mut rec in saved {
            rec.paused_individual = true;
            clear_pending(&mut rec);
            rec.waiting_reason = None;
            self.bump_counters_for(&rec);
            self.records.push(rec);
        }
        Ok(())
    }

    /// Recover full v2 state after restart, restoring prompt-free tab holds
    /// and turn-completion barriers alongside records.
    pub fn recover_after_restart(&mut self, mut snapshot: LoopSnapshot) -> Result<(), LoopError> {
        validate_loaded_records(&snapshot.records).map_err(LoopError::StoreFailed)?;
        validate_loaded_holds(&snapshot.tab_holds).map_err(LoopError::StoreFailed)?;
        validate_loaded_barriers(&snapshot.tab_barriers).map_err(LoopError::StoreFailed)?;
        self.active_tickets.clear();
        self.tab_barriers.clear();
        self.tab_holds.clear();
        self.last_unknown_report_seq.clear();

        for hold in snapshot.tab_holds {
            self.tab_holds.insert(TabKey::from_hold(&hold), hold);
        }
        for b in snapshot.tab_barriers {
            let key = TabKey::from_barrier(&b);
            match self.tab_barriers.get_mut(&key) {
                Some(entry)
                    if entry.delivered_job == b.delivered_job
                        && !entry.completed
                        && !b.completed =>
                {
                    entry.delivered_report_seq =
                        entry.delivered_report_seq.max(b.delivered_report_seq);
                }
                Some(entry) if entry.delivered_job.is_some() && b.delivered_job.is_none() => {
                    // Keep the authoritative known-job barrier over a legacy entry.
                }
                _ => {
                    self.tab_barriers.insert(
                        key,
                        TabTurnBarrier {
                            delivered_job: b.delivered_job,
                            delivered_report_seq: b.delivered_report_seq,
                            new_working_seq: BarrierSeq::new(0),
                            other_job_working: OtherJobWorking::default(),
                            completed: b.completed,
                            persisted_delivered_report_seq: None,
                        },
                    );
                }
            }
        }

        let mut legacy_fallback_barriers: BTreeMap<TabKey, u64> = BTreeMap::new();
        for rec in &mut snapshot.records {
            let mut had_in_flight = false;
            let mut latest_unknown: Option<(Option<JobIdentity>, Option<u64>)> = None;
            let mut latest_unknown_seq: Option<u64> = None;
            for att in &mut rec.attempts {
                if att.outcome == AttemptOutcome::InFlight {
                    att.outcome = AttemptOutcome::UnknownAfterCrash;
                    att.reason = "重啟後結果不明，待人工確認".into();
                    had_in_flight = true;
                }
                if att.outcome == AttemptOutcome::UnknownAfterCrash {
                    latest_unknown = Some((att.expected_job, att.report_seq));
                    if let Some(seq) = att.report_seq {
                        latest_unknown_seq =
                            Some(latest_unknown_seq.map_or(seq, |prev| prev.max(seq)));
                    }
                }
            }
            if had_in_flight {
                rec.pending_review = true;
                rec.waiting_reason = Some("待查（不重送）".into());
            } else if !is_paused(rec) && !rec.pending_review {
                // Re-observe overdue loops after restart so blocked state from a
                // previous process cannot permanently suppress wake-ups.
                rec.waiting_reason = None;
            }
            if rec.pending_review {
                if let Some(seq) = latest_unknown_seq {
                    self.last_unknown_report_seq.insert(rec.id.clone(), seq);
                }
                let (attempt_id, at_ms, reason) = rec
                    .attempts
                    .iter()
                    .rev()
                    .find(|a| a.outcome == AttemptOutcome::UnknownAfterCrash)
                    .map(|a| (a.attempt_id, a.at_ms, a.reason.clone()))
                    .unwrap_or((0, 0, "待查（不重送）".into()));
                let (expected_job, report_seq) =
                    latest_unknown.unwrap_or((None, latest_unknown_seq));
                let key = TabKey::from_binding(&rec.binding);
                match self.tab_holds.get_mut(&key) {
                    Some(existing) => {
                        if existing.loop_id == rec.id && existing.attempt_id == attempt_id {
                            if existing.expected_job.is_none() {
                                existing.expected_job = expected_job;
                            }
                            if existing.report_seq.is_none() {
                                existing.report_seq = report_seq;
                            }
                        }
                    }
                    None => {
                        self.tab_holds.insert(
                            key,
                            TabHold {
                                channel: rec.binding.channel.clone(),
                                profile: rec.binding.profile.clone(),
                                tab_id: rec.binding.tab_id.clone(),
                                loop_id: rec.id.clone(),
                                attempt_id,
                                at_ms,
                                reason,
                                expected_job,
                                report_seq,
                            },
                        );
                    }
                }
            }
            if let Some(seq) = rec.last_delivered_report_seq {
                let key = TabKey::from_binding(&rec.binding);
                legacy_fallback_barriers
                    .entry(key)
                    .and_modify(|prev| *prev = (*prev).max(seq))
                    .or_insert(seq);
            }
            self.bump_counters_for(rec);
        }
        // Merge legacy record-level `last_delivered_report_seq` fallback
        // (using order-independent `max` across records) when NO `tab_barrier`
        // exists or when the existing `tab_barrier` is an uncompleted legacy
        // entry lacking `delivered_job`. Never pollute a known-job barrier or
        // resurrect an already-completed barrier.
        for (key, max_seq) in legacy_fallback_barriers {
            match self.tab_barriers.get_mut(&key) {
                Some(entry) if entry.delivered_job.is_none() && !entry.completed => {
                    entry.delivered_report_seq = entry.delivered_report_seq.max(max_seq);
                }
                Some(_) => {}
                None => {
                    self.tab_barriers.insert(
                        key,
                        TabTurnBarrier {
                            delivered_job: None,
                            delivered_report_seq: max_seq,
                            new_working_seq: BarrierSeq::new(0),
                            other_job_working: OtherJobWorking::default(),
                            completed: false,
                            persisted_delivered_report_seq: None,
                        },
                    );
                }
            }
        }
        self.records = snapshot.records;
        Ok(())
    }

    fn evaluate_gate_for_record(&self, rec: &LoopRecord, obs: &TabObservation) -> GateDecision {
        self.evaluate_gate_for_record_with_meta(rec, obs).decision
    }

    fn evaluate_gate_for_record_with_meta(
        &self,
        rec: &LoopRecord,
        obs: &TabObservation,
    ) -> GateEvaluation {
        let mut wait_watch = WaitWatch::None;
        let decision = self.evaluate_gate_inner(rec, obs, &mut wait_watch);
        GateEvaluation {
            decision,
            wait_watch,
        }
    }

    fn evaluate_gate_inner(
        &self,
        rec: &LoopRecord,
        obs: &TabObservation,
        wait_watch: &mut WaitWatch,
    ) -> GateDecision {
        // 1. Permanent 4-part binding mismatch -> STOP.
        if obs.channel != rec.binding.channel
            || obs.profile != rec.binding.profile
            || obs.tab_id != rec.binding.tab_id
        {
            return GateDecision::Stop {
                reason: "分頁歸屬已變更".into(),
            };
        }
        if let Some(ref conv) = obs.conversation_id {
            if conv != &rec.binding.conversation_id {
                return GateDecision::Stop {
                    reason: "分頁對話已變更".into(),
                };
            }
        }

        let key = TabKey::from_obs(obs);

        // 2. Whole-tab unknown hold or active delivery already in flight -> WAIT.
        if self.tab_holds.contains_key(&key) {
            return GateDecision::Wait {
                reason: "此分頁有待查投遞（不重送）".into(),
            };
        }
        if self
            .active_tickets
            .values()
            .any(|t| TabKey::from_binding(&t.binding) == key)
        {
            return GateDecision::Wait {
                reason: "同分頁已有投遞進行中".into(),
            };
        }

        // 3. Daemon capability & tab readiness.
        if !obs.daemon_supports_gate {
            return GateDecision::Wait {
                reason: "需要完整重新啟動以啟用安全檢查".into(),
            };
        }
        if !obs.tab_started {
            return GateDecision::Wait {
                reason: "分頁尚未啟動".into(),
            };
        }
        if obs.conversation_id.is_none() {
            return GateDecision::Wait {
                reason: "無法確認對話識別".into(),
            };
        }
        let Some(live_job) = obs.live_job else {
            return GateDecision::Wait {
                reason: "無法確認前景程序".into(),
            };
        };
        if !obs.trusted_foreground_agent {
            return GateDecision::Wait {
                reason: "無法確認前景代理身分".into(),
            };
        }

        // 4. Record any fresh Working report BEFORE checking previous_turn_completed,
        // because real daemons naturally emit Working with previous_turn_completed=false.
        if let Some(barrier) = self.tab_barriers.get(&key).filter(|b| !b.completed) {
            if obs.status == Some(AgentStatus::Working) {
                match barrier.delivered_job {
                    // Legacy / unknown barrier: require `Working > delivered_report_seq`
                    // bound strictly to `(live_job, report_seq)` so B Working cannot
                    // unlock C Done across jobs or reused PGIDs.
                    None => {
                        if obs.report_seq > barrier.delivered_report_seq {
                            barrier.other_job_working.record(live_job, obs.report_seq);
                        }
                    }
                    Some(del_job) if del_job == live_job => {
                        if obs.report_seq > barrier.delivered_report_seq {
                            barrier.new_working_seq.raise(obs.report_seq);
                        }
                    }
                    Some(_) => {
                        barrier.other_job_working.record(live_job, obs.report_seq);
                    }
                }
            }
        }
        if !obs.previous_turn_completed {
            return GateDecision::Wait {
                reason: "等待前一輪完成".into(),
            };
        }
        if let Some(barrier) = self.tab_barriers.get(&key).filter(|b| !b.completed) {
            match barrier.delivered_job {
                None => {
                    let unlocked = barrier
                        .other_job_working
                        .get()
                        .is_some_and(|(w_job, w_seq)| {
                            w_job == live_job
                                && w_seq > barrier.delivered_report_seq
                                && obs.report_seq > w_seq
                        });
                    if !unlocked {
                        return GateDecision::Wait {
                            reason: "等待前一輪完成".into(),
                        };
                    }
                }
                Some(del_job) if del_job == live_job => {
                    let working_seq = barrier.new_working_seq.get();
                    if working_seq <= barrier.delivered_report_seq || obs.report_seq <= working_seq
                    {
                        return GateDecision::Wait {
                            reason: "等待前一輪完成".into(),
                        };
                    }
                }
                Some(_) => {
                    let unlocked = barrier
                        .other_job_working
                        .get()
                        .is_some_and(|(w_job, w_seq)| w_job == live_job && obs.report_seq > w_seq);
                    if !unlocked {
                        return GateDecision::Wait {
                            reason: "等待前一輪完成".into(),
                        };
                    }
                }
            }
        }

        // 5. Question state on source tab (including routed / folded / unverifiable).
        match obs.question {
            QuestionState::None => {}
            QuestionState::OpenHere => {
                return GateDecision::Wait {
                    reason: "等待你回覆問題".into(),
                };
            }
            QuestionState::RoutedToConsole => {
                return GateDecision::Wait {
                    reason: "等待主控或你回覆問題".into(),
                };
            }
            QuestionState::Folded => {
                return GateDecision::Wait {
                    reason: "分頁有折疊中的待答問題".into(),
                };
            }
            QuestionState::Unverifiable => {
                return GateDecision::Wait {
                    reason: "無法確認是否有待答問題".into(),
                };
            }
        }

        // 6. OSC 7501 aggregate working/blocked check and trusted raw Done/Idle check.
        if obs.any_working_or_blocked {
            return GateDecision::Wait {
                reason: "代理正在工作中或等待回覆".into(),
            };
        }
        match obs.status {
            Some(AgentStatus::Done) => {}
            Some(AgentStatus::Idle) if !obs.status_from_ack => {}
            Some(AgentStatus::Idle) => {
                *wait_watch = WaitWatch::RawDeliverableAfter {
                    expected_job: live_job,
                    after_seq: obs.report_seq,
                };
                return GateDecision::Wait {
                    reason: "等待前景代理新的完成回報".into(),
                };
            }
            Some(AgentStatus::Working) => {
                return GateDecision::Wait {
                    reason: "代理正在工作中".into(),
                };
            }
            Some(AgentStatus::Blocked) => {
                return GateDecision::Wait {
                    reason: "代理正在等待回覆".into(),
                };
            }
            Some(AgentStatus::Error) => {
                return GateDecision::Wait {
                    reason: "代理回報錯誤，等待恢復".into(),
                };
            }
            None => {
                return GateDecision::Wait {
                    reason: "等待前景代理新的狀態回報".into(),
                };
            }
        }

        // 7. Bracketed paste and input box state (whitespace-only counts as Draft).
        if !obs.bracketed_paste {
            *wait_watch = WaitWatch::BracketedPasteEnabled;
            return GateDecision::Wait {
                reason: "終端未啟用安全貼上模式".into(),
            };
        }
        match obs.box_state {
            BoxState::Empty => {}
            BoxState::Draft(_) => {
                *wait_watch = WaitWatch::InputClear;
                return GateDecision::Wait {
                    reason: "等你清空輸入".into(),
                };
            }
            BoxState::HalfLine => {
                *wait_watch = WaitWatch::InputClear;
                return GateDecision::Wait {
                    reason: "偵測到未送出的半行輸入".into(),
                };
            }
            BoxState::Menu => {
                *wait_watch = WaitWatch::InputClear;
                return GateDecision::Wait {
                    reason: "輸入框選單開啟中".into(),
                };
            }
            BoxState::ShellMode => {
                *wait_watch = WaitWatch::InputClear;
                return GateDecision::Wait {
                    reason: "終端處於指令模式".into(),
                };
            }
            BoxState::Unknown => {
                *wait_watch = WaitWatch::InputClear;
                return GateDecision::Wait {
                    reason: "無法確認輸入框狀態".into(),
                };
            }
        }

        // NOTE: Ember's 10-minute recent-user-key quiet window is intentionally
        // NOT applied to general loops (`obs.last_human_key_age_ms` ignored).
        GateDecision::Allow { live_job }
    }

    fn stop_record_at(&mut self, idx: usize, source: AttemptSource, now_ms: u64, reason: &str) {
        let attempt_id = self.alloc_attempt_id();
        let rec = &mut self.records[idx];
        rec.paused_individual = true;
        clear_pending(rec);
        rec.waiting_reason = Some(reason.into());
        rec.attempts.push(DeliveryAttempt {
            attempt_id,
            at_ms: now_ms,
            source,
            outcome: AttemptOutcome::Stopped,
            reason: reason.into(),
            expected_job: None,
            report_seq: None,
        });
    }

    fn mark_attempt_unknown(
        &mut self,
        idx: usize,
        attempt_id: u64,
        now_ms: u64,
        reason: &str,
        report_seq: Option<u64>,
    ) -> DeliveryAttempt {
        let (attempt, hold) = {
            let rec = &mut self.records[idx];
            rec.pending_review = true;
            rec.waiting_reason = Some("待查（不重送）".into());
            let attempt =
                if let Some(att) = rec.attempts.iter_mut().find(|a| a.attempt_id == attempt_id) {
                    att.at_ms = now_ms;
                    att.outcome = AttemptOutcome::UnknownAfterCrash;
                    att.reason = reason.into();
                    att.report_seq = match (att.report_seq, report_seq) {
                        (Some(prev), Some(next)) => Some(prev.max(next)),
                        (prev, next) => next.or(prev),
                    };
                    att.clone()
                } else {
                    let att = DeliveryAttempt {
                        attempt_id,
                        at_ms: now_ms,
                        source: AttemptSource::Scheduled,
                        outcome: AttemptOutcome::UnknownAfterCrash,
                        reason: reason.into(),
                        expected_job: None,
                        report_seq,
                    };
                    rec.attempts.push(att.clone());
                    att
                };
            let hold = TabHold {
                channel: rec.binding.channel.clone(),
                profile: rec.binding.profile.clone(),
                tab_id: rec.binding.tab_id.clone(),
                loop_id: rec.id.clone(),
                attempt_id,
                at_ms: now_ms,
                reason: reason.into(),
                expected_job: attempt.expected_job,
                report_seq: attempt.report_seq,
            };
            (attempt, hold)
        };
        let key = TabKey::from_hold(&hold);
        self.tab_holds.insert(key, hold);
        attempt
    }

    fn ensure_tab_hold(&mut self, rec: &LoopRecord, attempt_id: u64, at_ms: u64, reason: &str) {
        let key = TabKey::from_binding(&rec.binding);
        self.tab_holds.entry(key).or_insert(TabHold {
            channel: rec.binding.channel.clone(),
            profile: rec.binding.profile.clone(),
            tab_id: rec.binding.tab_id.clone(),
            loop_id: rec.id.clone(),
            attempt_id,
            at_ms,
            reason: reason.into(),
            expected_job: None,
            report_seq: None,
        });
    }

    fn find_mut(&mut self, loop_id: &str) -> Option<&mut LoopRecord> {
        self.records.iter_mut().find(|r| r.id == loop_id)
    }

    fn alloc_loop_id(&mut self) -> String {
        let id = format!("loop-{}", self.next_loop_seq);
        self.next_loop_seq = self.next_loop_seq.saturating_add(1);
        id
    }

    fn alloc_attempt_id(&mut self) -> u64 {
        let id = self.next_attempt_id;
        self.next_attempt_id = self.next_attempt_id.saturating_add(1);
        id
    }

    fn bump_counters_for(&mut self, record: &LoopRecord) {
        if let Some(num) = record
            .id
            .strip_prefix("loop-")
            .and_then(|s| s.parse::<u64>().ok())
        {
            self.next_loop_seq = self.next_loop_seq.max(num.saturating_add(1));
        }
        for att in &record.attempts {
            self.next_attempt_id = self.next_attempt_id.max(att.attempt_id.saturating_add(1));
        }
    }
}

fn verify_caller(caller: &CallerContext, binding: &LoopBinding) -> Result<(), LoopError> {
    if !caller.verified || caller.channel != binding.channel || caller.profile != binding.profile {
        return Err(LoopError::UnauthorizedCaller);
    }
    Ok(())
}

fn validate_interval_ms(interval_ms: u64) -> Result<(), LoopError> {
    if interval_ms < MIN_INTERVAL_MS {
        return Err(LoopError::InvalidInterval);
    }
    Ok(())
}

fn validate_prompt(prompt: &str) -> Result<(), LoopError> {
    if prompt.len() > MAX_PROMPT_BYTES {
        return Err(LoopError::PromptTooLarge);
    }
    validate_text(prompt)
}

fn validate_text(text: &str) -> Result<(), LoopError> {
    for ch in text.chars() {
        let code = ch as u32;
        let is_c0 = code <= 0x1f && ch != '\n' && ch != '\t';
        let is_del = code == 0x7f;
        let is_c1 = (0x80..=0x9f).contains(&code);
        let is_bidi = matches!(
            code,
            0x061c | 0x200e | 0x200f | 0x202a..=0x202e | 0x2066..=0x2069
        );
        if is_c0 || is_del || is_c1 || is_bidi {
            return Err(LoopError::UnsafeControlChar);
        }
    }
    Ok(())
}

fn is_paused(rec: &LoopRecord) -> bool {
    rec.paused_individual || rec.paused_by_global
}

fn clear_pending(rec: &mut LoopRecord) {
    rec.missed_count = 0;
    rec.orig_due_ms = None;
}

pub(crate) fn validate_loaded_records(records: &[LoopRecord]) -> Result<(), String> {
    let mut seen_ids = BTreeSet::new();
    let mut seen_attempts = BTreeSet::new();
    let mut tab_counts: BTreeMap<TabKey, usize> = BTreeMap::new();

    for rec in records {
        if rec.id.is_empty() {
            return Err("empty loop id".into());
        }
        if !seen_ids.insert(rec.id.as_str()) {
            return Err(format!("duplicate loop id: {}", rec.id));
        }
        if rec.binding.channel.is_empty()
            || rec.binding.profile.is_empty()
            || rec.binding.tab_id.is_empty()
            || rec.binding.conversation_id.is_empty()
        {
            return Err(format!("incomplete binding for loop {}", rec.id));
        }
        if rec.interval_ms < MIN_INTERVAL_MS {
            return Err(format!(
                "invalid interval_ms={} for loop {}",
                rec.interval_ms, rec.id
            ));
        }
        validate_text(&rec.label)
            .map_err(|_| format!("unsafe control char in label for loop {}", rec.id))?;
        validate_prompt(&rec.prompt).map_err(|_| format!("invalid prompt for loop {}", rec.id))?;

        let count = tab_counts
            .entry(TabKey::from_binding(&rec.binding))
            .or_insert(0);
        *count += 1;
        if *count > MAX_LOOPS_PER_TAB {
            return Err(format!("too many loops on tab {}", rec.binding.tab_id));
        }

        for att in &rec.attempts {
            if !seen_attempts.insert(att.attempt_id) {
                return Err(format!("duplicate attempt_id: {}", att.attempt_id));
            }
        }
    }

    Ok(())
}

pub(crate) fn validate_loaded_holds(holds: &[TabHold]) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for h in holds {
        if h.channel.is_empty() || h.profile.is_empty() || h.tab_id.is_empty() {
            return Err("incomplete tab_hold identity".into());
        }
        let key = TabKey::from_hold(h);
        if !seen.insert(key) {
            return Err(format!("duplicate tab_hold for tab {}", h.tab_id));
        }
        validate_text(&h.reason)
            .map_err(|_| "unsafe control char in tab_hold reason".to_string())?;
    }
    Ok(())
}

pub(crate) fn validate_loaded_barriers(barriers: &[TabBarrierRecord]) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for b in barriers {
        if b.channel.is_empty() || b.profile.is_empty() || b.tab_id.is_empty() {
            return Err("incomplete tab_barrier identity".into());
        }
        let key = TabKey::from_barrier(b);
        if !seen.insert(key) {
            return Err(format!("duplicate tab_barrier for tab {}", b.tab_id));
        }
    }
    Ok(())
}

fn check_pre_enter(
    active: &ActiveTicket,
    pre_enter: &PreEnterObservation,
    paste_ok: bool,
) -> Option<&'static str> {
    if !paste_ok {
        return Some("貼上階段失敗，未送出 Enter");
    }
    if pre_enter.channel != active.binding.channel
        || pre_enter.profile != active.binding.profile
        || pre_enter.tab_id != active.binding.tab_id
        || pre_enter.conversation_id.as_deref() != Some(active.binding.conversation_id.as_str())
    {
        return Some("貼上後目標分頁或對話已變更，未送出 Enter");
    }
    if pre_enter.live_job != Some(active.expected_job) {
        return Some("貼上後前景程序或世代已變更，未送出 Enter");
    }
    if !pre_enter.pasted_text_matches_verbatim {
        return Some("貼上內容與原文不符，未送出 Enter");
    }
    if pre_enter.new_prompt_or_menu_or_shell {
        return Some("貼上後出現新提示、選單或指令模式，未送出 Enter");
    }
    None
}
