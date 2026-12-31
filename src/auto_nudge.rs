//! Auto-nudge engine for Claude Code sessions (#36).
//!
//! Detects `Working -> Done` (non-`BlockKind::Question`) transitions on Claude
//! Code tabs, classifies whether the last assistant turn asked a plain-text
//! decision/choice question that should have used `AskUserQuestion`, and
//! schedules a debounced, anti-loop-protected nudge prompt.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::claude_session::{self, AssistantTurn};
use crate::daemon::{DaemonEvent, DaemonState};
use crate::input_box::{self, Content};
use crate::judge::{
    self, Judge, JudgeChoice, JudgeFailure, JudgeSettings, Notice, Verdict, WhenAlone,
};
use crate::judge_claude::HaikuJudge;
use crate::judge_route;
use crate::terminal::{BlockKind, State};
use crate::Program;

/// Default debounce window after `Working -> Done` before sending a nudge.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(1500);

/// Default nudge prompt sent to Claude Code when a plain-text question is detected.
pub const DEFAULT_NUDGE_PROMPT: &str = "Please present the pending choice or confirmation using the AskUserQuestion tool instead of plain text (unless it requires the user to run manual terminal commands).";

/// Lightweight notice attached to a session when Rusterm auto-nudges it,
/// rendered in the 40px inline strip above the terminal (Stitch Screen `c63ede278bcb4b7792ba368670c0f8aa`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoNudgeNotice {
    pub reason: String,
    pub debounce_ms: u64,
}

/// Configuration for [`attach_auto_nudge`].
#[derive(Clone, Debug)]
pub struct AutoNudgeConfig {
    pub enabled: bool,
    pub debounce: Duration,
    pub prompt: String,
    /// Optional override for `~/.claude/projects` (used by isolated tests).
    pub projects_dir: Option<PathBuf>,
}

impl Default for AutoNudgeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            debounce: DEFAULT_DEBOUNCE,
            prompt: DEFAULT_NUDGE_PROMPT.to_owned(),
            projects_dir: None,
        }
    }
}

/// Classification output from a [`QuestionClassifier`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub should_nudge: bool,
    pub reason: &'static str,
}

impl Decision {
    pub const fn yes(reason: &'static str) -> Self {
        Self {
            should_nudge: true,
            reason,
        }
    }

    pub const fn no(reason: &'static str) -> Self {
        Self {
            should_nudge: false,
            reason,
        }
    }
}

/// Pluggable classifier interface (Phase 1: [`HeuristicQuestionClassifier`];
/// Phase 2: optional local LLM classifier).
pub trait QuestionClassifier: Send + Sync {
    fn classify(&self, text: &str) -> Decision;
}

/// Zero-dependency, fail-closed heuristic classifier (Phase 1 MVP).
#[derive(Clone, Copy, Debug, Default)]
pub struct HeuristicQuestionClassifier;

impl QuestionClassifier for HeuristicQuestionClassifier {
    fn classify(&self, text: &str) -> Decision {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Decision::no("empty");
        }
        let lower = trimmed.to_lowercase();

        // 1. Strict exclusions FIRST (fail-closed).
        if has_manual_command_checklist(trimmed, &lower) {
            return Decision::no("manual_terminal_commands");
        }
        if has_explicit_fallback_explanation(&lower) {
            return Decision::no("explicit_plain_text_fallback");
        }
        if is_polite_sign_off(trimmed, &lower) {
            return Decision::no("polite_sign_off");
        }

        // 2. Positive triggers: explicit choice prompts.
        if has_explicit_choice_prompt(trimmed, &lower) {
            return Decision::yes("explicit_choice_prompt");
        }

        // 3. Positive triggers: 2+ numbered/lettered/bulleted options with a question.
        if has_option_list_with_question(trimmed) {
            return Decision::yes("option_list_question");
        }

        // 4. Positive triggers: binary proceed/action confirmation question.
        if has_binary_confirmation_question(trimmed) {
            return Decision::yes("binary_confirmation_question");
        }

        // 5. Fail-closed default.
        Decision::no("no_actionable_plain_text_question")
    }
}

fn has_manual_command_checklist(text: &str, lower: &str) -> bool {
    // Claude Code `! <cmd>` manual shell instructions or explicit manual-run checklists.
    if text.contains("`! ") || lower.contains("run manually") || text.contains("手動執行") {
        return true;
    }
    text.lines().any(|line| {
        let l = line.trim_start();
        l.starts_with("! ")
            || l.starts_with("- `! ")
            || l.starts_with("* `! ")
            || l.contains("請在終端機執行")
            || l.contains("run these commands")
            || l.contains("run the following command")
    })
}

fn has_explicit_fallback_explanation(lower: &str) -> bool {
    lower.contains("askuserquestion")
        && (lower.contains("fallback")
            || lower.contains("plain text")
            || lower.contains("permission")
            || lower.contains("instead")
            || lower.contains("無法使用")
            || lower.contains("改用純文字"))
}

fn is_polite_sign_off(text: &str, lower: &str) -> bool {
    let last_non_empty = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let last_lower = last_non_empty.to_lowercase();

    let sign_offs = [
        "還有什麼需要幫忙的嗎",
        "還有其他需要幫忙",
        "還有什麼我可以幫忙",
        "有需要我幫忙",
        "如果有其他問題",
        "有任何問題隨時告訴我",
        "let me know if you need anything else",
        "anything else i can help",
        "is there anything else",
        "how else can i help",
        "feel free to ask",
        "what would you like to do next",
    ];
    sign_offs
        .iter()
        .any(|phrase| last_lower.contains(phrase) || (lower.len() < 120 && lower.contains(phrase)))
}

fn has_explicit_choice_prompt(text: &str, lower: &str) -> bool {
    let zh_markers = [
        "請回「",
        "請回覆「",
        "請選擇",
        "要哪一種",
        "要選哪個",
        "要選哪一",
        "你想選哪",
        "你要哪個",
        "傾向哪一種",
        "偏好哪一種",
        "請告訴我你要選",
    ];
    if zh_markers.iter().any(|m| text.contains(m)) {
        return true;
    }
    let en_markers = [
        "which option",
        "which approach",
        "which one would you",
        "which would you prefer",
        "please choose",
        "please select",
        "option a",
        "option 1",
    ];
    let has_option_pair = (lower.contains("option a") && lower.contains("option b"))
        || (lower.contains("option 1") && lower.contains("option 2"));
    if has_option_pair && (text.contains('?') || text.contains('？')) {
        return true;
    }
    en_markers.iter().take(6).any(|m| lower.contains(m))
}

fn has_option_list_with_question(text: &str) -> bool {
    let non_empty: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let Some(&last_line) = non_empty.last() else {
        return false;
    };
    if !(last_line.ends_with('?') || last_line.ends_with('？')) {
        return false;
    }
    // Exclude generic summary + soft check-in sign-offs ("這樣可以嗎？", "looks good?").
    let last_lower = last_line.to_lowercase();
    let soft_checkins = [
        "這樣可以嗎",
        "這樣行嗎",
        "這樣ok嗎",
        "這樣 ok 嗎",
        "看起來可以嗎",
        "看起來 ok 嗎",
        "looks good?",
        "sound good?",
        "does that look good?",
        "does this look good?",
    ];
    if soft_checkins.iter().any(|p| last_lower.contains(p)) {
        return false;
    }
    // Count option bullets within the trailing 12 non-empty lines adjacent to the question.
    let window_start = non_empty.len().saturating_sub(13);
    let option_lines = non_empty[window_start..non_empty.len().saturating_sub(1)]
        .iter()
        .filter(|l| is_option_bullet(l))
        .count();
    option_lines >= 2
}

fn is_option_bullet(line: &str) -> bool {
    let bytes = line.as_bytes();
    if bytes.len() >= 3
        && (bytes[0].is_ascii_digit() || matches!(bytes[0], b'A'..=b'E'))
        && matches!(bytes[1], b'.' | b')')
        && bytes[2] == b' '
    {
        return true;
    }
    line.starts_with("- ") || line.starts_with("* ") || line.starts_with("• ")
}

fn has_binary_confirmation_question(text: &str) -> bool {
    let last_line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if !(last_line.ends_with('?') || last_line.ends_with('？')) {
        return false;
    }
    let last_lower = last_line.to_lowercase();
    let zh_confirm = [
        "要繼續嗎",
        "要我直接",
        "是否要我",
        "要不要我",
        "要現在",
        "確定要",
    ];
    if zh_confirm.iter().any(|p| last_line.contains(p)) {
        return true;
    }
    let en_confirm = [
        "should i proceed",
        "should i go ahead",
        "would you like me to",
        "do you want me to",
        "shall i ",
    ];
    en_confirm.iter().any(|p| last_lower.contains(p))
}

/// A line that is due to be typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub prompt: String,
    pub reason: String,
}

/// A question that the judge was asked about, until its answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub session_id: u64,
    /// The message of the agent.
    pub text: String,
    turn_key: String,
    input_seq: u64,
    serial: u64,
}

/// What a due nudge needs next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Due {
    Nothing,
    Send(Line),
    Ask(Ticket),
}

/// What follows from the answer of the judge.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Judged {
    pub line: Option<Line>,
    /// A failure that the user has not heard of yet.
    pub failed: Option<JudgeFailure>,
}

#[derive(Clone, Debug)]
struct PendingNudge {
    scheduled_at: Instant,
    input_seq_at_schedule: u64,
}

/// A question that waits for the judge. Its call is ended when the question no
/// longer waits: a key, a new turn, a closed tab, a switch that goes off.
#[derive(Debug)]
struct Asking {
    serial: u64,
    cancel: Arc<AtomicBool>,
}

impl Drop for Asking {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[derive(Debug, Default)]
struct SessionNudgeState {
    prev_state: Option<State>,
    pending: Option<PendingNudge>,
    last_nudged_turn_key: Option<String>,
    nudged_since_human_input: bool,
    last_user_input_seq: u64,
    nudge_count: u64,
    /// The question that the judge has now.
    asked: Option<Asking>,
    last_judged_turn_key: Option<String>,
}

impl SessionNudgeState {
    /// Nothing that waits for this tab counts any more.
    fn drop_pending(&mut self) {
        self.pending = None;
        self.asked = None;
    }

    fn nudge(&mut self, turn_key: &str) {
        self.last_nudged_turn_key = Some(turn_key.to_owned());
        self.nudged_since_human_input = true;
        self.nudge_count += 1;
    }
}

/// Per-session debounce and anti-loop state machine for auto-nudge.
pub struct AutoNudgeEngine {
    enabled: bool,
    session_enabled: HashMap<u64, bool>,
    debounce: Duration,
    prompt: String,
    classifier: Box<dyn QuestionClassifier>,
    sessions: HashMap<u64, SessionNudgeState>,
    asking: HashSet<u64>,
    judge: JudgeSettings,
    asked: u64,
    /// The user has heard that the judge does not answer.
    failure_told: bool,
}

impl Default for AutoNudgeEngine {
    fn default() -> Self {
        Self::new(Box::new(HeuristicQuestionClassifier))
    }
}

impl AutoNudgeEngine {
    pub fn new(classifier: Box<dyn QuestionClassifier>) -> Self {
        Self {
            enabled: true,
            session_enabled: HashMap::new(),
            debounce: DEFAULT_DEBOUNCE,
            prompt: DEFAULT_NUDGE_PROMPT.to_owned(),
            classifier,
            sessions: HashMap::new(),
            asking: HashSet::new(),
            judge: JudgeSettings::default(),
            asked: 0,
            failure_told: false,
        }
    }

    pub fn effective_enabled(&self, session_id: u64) -> bool {
        self.session_enabled
            .get(&session_id)
            .copied()
            .unwrap_or(self.enabled)
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        for (&id, state) in &mut self.sessions {
            let eff = self.session_enabled.get(&id).copied().unwrap_or(enabled);
            if !eff {
                state.drop_pending();
            }
        }
    }

    /// Updates global default (if `Some`) and per-session effective enabled
    /// flags, immediately cancelling any in-flight debounce for sessions that
    /// become disabled.
    pub fn sync_enabled(&mut self, global: Option<bool>, sessions: &[(u64, bool)]) {
        if let Some(g) = global {
            self.enabled = g;
        }
        for &(id, eff) in sessions {
            self.session_enabled.insert(id, eff);
            if !eff {
                if let Some(state) = self.sessions.get_mut(&id) {
                    state.drop_pending();
                }
            }
        }
        let global_now = self.enabled;
        for (&id, state) in &mut self.sessions {
            let eff = self.session_enabled.get(&id).copied().unwrap_or(global_now);
            if !eff {
                state.drop_pending();
            }
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_debounce(&mut self, debounce: Duration) {
        self.debounce = debounce;
    }

    pub fn set_prompt(&mut self, prompt: impl Into<String>) {
        self.prompt = prompt.into();
    }

    pub fn nudge_count(&self, session_id: u64) -> u64 {
        self.sessions.get(&session_id).map_or(0, |s| s.nudge_count)
    }

    pub fn has_pending(&self, session_id: u64) -> bool {
        self.sessions
            .get(&session_id)
            .is_some_and(|s| s.pending.is_some())
    }

    /// Records a status/input observation for `session_id`.
    /// Schedules a debounced nudge on `Working -> Done` (non-`BlockKind::Question`)
    /// for Claude Code tabs; cancels any pending nudge on human input or state change.
    pub fn observe(
        &mut self,
        session_id: u64,
        program: Program,
        state: State,
        block_kind: Option<BlockKind>,
        user_input_seq: u64,
        now: Instant,
    ) {
        let effective = self.effective_enabled(session_id);
        let entry = self.sessions.entry(session_id).or_default();

        if user_input_seq > entry.last_user_input_seq {
            entry.last_user_input_seq = user_input_seq;
            entry.nudged_since_human_input = false;
            entry.drop_pending();
        }

        if block_kind == Some(BlockKind::Question) {
            entry.nudged_since_human_input = false;
            entry.drop_pending();
        }

        let prev = entry.prev_state.replace(state);

        if state != State::Done {
            entry.drop_pending();
            return;
        }

        if effective
            && !self.asking.contains(&session_id)
            && program == Program::Claude
            && prev == Some(State::Working)
            && block_kind.is_none()
            && !entry.nudged_since_human_input
        {
            entry.pending = Some(PendingNudge {
                scheduled_at: now + self.debounce,
                input_seq_at_schedule: user_input_seq,
            });
        }
    }

    /// Cancels and forgets all state for a closed tab.
    pub fn on_tab_closed(&mut self, session_id: u64) {
        self.sessions.remove(&session_id);
        self.session_enabled.remove(&session_id);
    }

    /// Evaluates a due pending nudge for `session_id`.
    /// Returns `Some((prompt, reason))` when a nudge should be sent now.
    pub fn evaluate_due(
        &mut self,
        session_id: u64,
        now: Instant,
        current_state: State,
        current_block_kind: Option<BlockKind>,
        current_user_input_seq: u64,
        turn: Option<&AssistantTurn>,
    ) -> Option<(String, &'static str)> {
        let turn = self.take_due(
            session_id,
            now,
            current_state,
            current_block_kind,
            current_user_input_seq,
            turn,
        )?;
        let decision = self.classifier.classify(&turn.text);
        if !decision.should_nudge {
            return None;
        }
        self.sessions.get_mut(&session_id)?.nudge(&turn.turn_key);
        Some((self.prompt.clone(), decision.reason))
    }

    /// Consumes a nudge that is due, and gives the turn that it is about when
    /// nothing speaks against it.
    fn take_due<'a>(
        &mut self,
        session_id: u64,
        now: Instant,
        current_state: State,
        current_block_kind: Option<BlockKind>,
        current_user_input_seq: u64,
        turn: Option<&'a AssistantTurn>,
    ) -> Option<&'a AssistantTurn> {
        if !self.effective_enabled(session_id) {
            if let Some(entry) = self.sessions.get_mut(&session_id) {
                entry.drop_pending();
            }
            return None;
        }
        let entry = self.sessions.get_mut(&session_id)?;
        let pending = entry.pending.as_ref()?;
        if now < pending.scheduled_at {
            return None;
        }
        let scheduled_seq = pending.input_seq_at_schedule;
        // Consume the pending slot regardless of outcome.
        entry.pending = None;

        // Abort if human typed, tab left Done, or tab already entered a block state.
        if current_user_input_seq != scheduled_seq
            || current_state != State::Done
            || current_block_kind.is_some()
        {
            if current_user_input_seq > entry.last_user_input_seq {
                entry.last_user_input_seq = current_user_input_seq;
                entry.nudged_since_human_input = false;
            }
            return None;
        }

        let turn = turn?;
        if turn.used_ask_user_question {
            entry.nudged_since_human_input = false;
            return None;
        }
        if entry.nudged_since_human_input
            || entry.last_nudged_turn_key.as_deref() == Some(turn.turn_key.as_str())
        {
            return None;
        }

        Some(turn)
    }

    /// The tabs that have a panel of a question in the window (#466). Auto-Ask
    /// leaves them alone: the agent has asked already, and a line in the
    /// terminal would answer beside the user. A question there is also the
    /// user's turn, as one of `AskUserQuestion` is.
    pub fn set_asking(&mut self, sessions: &[u64]) {
        self.asking = sessions.iter().copied().collect();
        for id in &self.asking {
            if let Some(state) = self.sessions.get_mut(id) {
                state.nudged_since_human_input = false;
                state.drop_pending();
            }
        }
    }

    pub fn set_judge(&mut self, settings: JudgeSettings) {
        if settings.judge != self.judge.judge {
            // What the judge of before still answers does not count.
            self.drop_questions();
        }
        self.judge = settings;
    }

    /// Like [`Self::evaluate_due`], but a judge that is chosen is asked first.
    /// `not_to_send` says that the text is not from the transcript of this tab,
    /// or that the call would go around a gateway: such a text is never sent out.
    #[allow(clippy::too_many_arguments)]
    pub fn due(
        &mut self,
        session_id: u64,
        now: Instant,
        state: State,
        block_kind: Option<BlockKind>,
        user_input_seq: u64,
        turn: Option<&AssistantTurn>,
        not_to_send: bool,
    ) -> Due {
        if self.judge.judge == JudgeChoice::Rules || not_to_send {
            let line = self.evaluate_due(session_id, now, state, block_kind, user_input_seq, turn);
            return line.map_or(Due::Nothing, |(prompt, reason)| {
                Due::Send(Line {
                    prompt,
                    reason: reason.to_owned(),
                })
            });
        }
        let Some(turn) = self.take_due(session_id, now, state, block_kind, user_input_seq, turn)
        else {
            return Due::Nothing;
        };
        // What the rules leave alone for a reason of its own is not asked about.
        let decision = self.classifier.classify(&turn.text);
        let left_alone = matches!(
            decision.reason,
            "manual_terminal_commands" | "explicit_plain_text_fallback" | "polite_sign_off"
        );
        if left_alone || !(decision.should_nudge || judge::has_sign(&turn.text)) {
            return Due::Nothing;
        }
        let Some(entry) = self.sessions.get_mut(&session_id) else {
            return Due::Nothing;
        };
        if entry.last_judged_turn_key.as_deref() == Some(turn.turn_key.as_str()) {
            return Due::Nothing;
        }
        self.asked += 1;
        entry.last_judged_turn_key = Some(turn.turn_key.clone());
        entry.asked = Some(Asking {
            serial: self.asked,
            cancel: Arc::default(),
        });
        Due::Ask(Ticket {
            session_id,
            text: turn.text.clone(),
            turn_key: turn.turn_key.clone(),
            input_seq: user_input_seq,
            serial: self.asked,
        })
    }

    /// The answer for `ticket`, with the tab as it is now.
    pub fn judged(
        &mut self,
        ticket: &Ticket,
        state: State,
        block_kind: Option<BlockKind>,
        user_input_seq: u64,
        answer: Result<Verdict, JudgeFailure>,
    ) -> Judged {
        let Some(entry) = self.sessions.get_mut(&ticket.session_id) else {
            return Judged::default();
        };
        if entry.asked.as_ref().map(|asked| asked.serial) != Some(ticket.serial) {
            return Judged::default();
        }
        entry.asked = None;
        // A switch that went off has taken the question away above.
        if state != State::Done || block_kind.is_some() || user_input_seq != ticket.input_seq {
            return Judged::default();
        }
        // What Auto-Ask does when the user is needed. The question panel of
        // #466 takes this place.
        let needed = |reason: String| {
            Some(Line {
                prompt: self.prompt.clone(),
                reason,
            })
        };
        let mut judged = Judged::default();
        match answer {
            Ok(Verdict::Needed) => judged.line = needed(Notice::Nudged.reason()),
            // The rules outside the model win over its answers: the wide list
            // over "decide alone", the narrow one over "no question".
            Ok(Verdict::Alone) if judge::must_ask(&ticket.text) => {
                judged.line = needed(Notice::Nudged.reason());
            }
            Ok(Verdict::NoQuestion) if judge::must_show(&ticket.text) => {
                judged.line = needed(Notice::Nudged.reason());
            }
            Ok(Verdict::Alone) if self.judge.alone == WhenAlone::Decide => {
                let question = judge::short_question(&ticket.text);
                judged.line = Some(Line {
                    prompt: judge::DECIDE_PROMPT.to_owned(),
                    reason: Notice::Decided { question }.reason(),
                });
            }
            Ok(Verdict::Alone | Verdict::NoQuestion) => {}
            Err(why) => {
                let decision = self.classifier.classify(&ticket.text);
                if decision.should_nudge {
                    judged.line = needed(decision.reason.to_owned());
                }
                let silent = matches!(why, JudgeFailure::Busy | JudgeFailure::Gateway);
                if !silent && !self.failure_told {
                    self.failure_told = true;
                    judged.failed = Some(why);
                }
            }
        }
        if answer.is_ok() {
            self.failure_told = false;
        }
        if judged.line.is_some() {
            entry.nudge(&ticket.turn_key);
        }
        judged
    }

    /// Where the call for `ticket` learns that nobody waits for it any more.
    fn cancel_of(&self, ticket: &Ticket) -> Option<Arc<AtomicBool>> {
        let asked = self.sessions.get(&ticket.session_id)?.asked.as_ref()?;
        (asked.serial == ticket.serial).then(|| Arc::clone(&asked.cancel))
    }

    /// Takes every question away, which ends its call.
    fn drop_questions(&mut self) {
        for state in self.sessions.values_mut() {
            state.asked = None;
        }
    }

    /// Forgets the nudge that was due at `at`, because the look at its tab
    /// failed. One of a later turn stays.
    fn give_up(&mut self, session_id: u64, at: Instant) {
        if let Some(entry) = self.sessions.get_mut(&session_id) {
            entry.pending.take_if(|pending| pending.scheduled_at <= at);
        }
    }

    /// Returns the earliest scheduled pending nudge `(session_id, scheduled_at)`.
    pub fn next_due(&self) -> Option<(u64, Instant)> {
        self.sessions
            .iter()
            .filter_map(|(&id, s)| s.pending.as_ref().map(|p| (id, p.scheduled_at)))
            .min_by_key(|(_, at)| *at)
    }
}

/// The lock, also after a thread failed while it had it. The engine is changed
/// in steps that each leave it whole, so what it knows still counts.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

thread_local! {
    /// This thread looks at a tab.
    static LOOKING: Cell<bool> = const { Cell::new(false) };
    /// Where the look failed.
    static FAILED_AT: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Runs `look`, and says where in the code it failed if it did.
///
/// Rust itself writes the message of a failure to the error output, and that can
/// quote the text of the tab. So during a look only the place is kept. A second
/// failure on top of the first ends the process, and is written as any other.
fn guarded(look: impl FnOnce()) -> Result<(), String> {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let usual = panic::take_hook();
        panic::set_hook(Box::new(move |failure| {
            if !LOOKING.replace(false) {
                return usual(failure);
            }
            let place = failure.location();
            let place = place.map(|at| format!("{}:{}", at.file(), at.line()));
            FAILED_AT.set(place);
        }));
    });
    LOOKING.set(true);
    let done = panic::catch_unwind(AssertUnwindSafe(look));
    LOOKING.set(false);
    done.map_err(|_| {
        FAILED_AT
            .take()
            .unwrap_or_else(|| "an unknown place".into())
    })
}

/// One line about a look that failed, without text of the tab. When it cannot
/// be written, the nudges still go on.
fn report(session_id: u64, place: &str) {
    let name = crate::names::DAEMON;
    let line = format!("{name}: auto-nudge could not look at tab {session_id}: failed at {place}");
    let _ = writeln!(io::stderr(), "{line}");
}

/// What [`AutoNudgeHandle::before_due`] runs.
type BeforeDue = Arc<Mutex<Option<Box<dyn FnMut(u64) + Send>>>>;

type SharedJudge = Arc<Mutex<Arc<dyn Judge>>>;

/// The threads of the calls that may still run.
type Calls = Arc<Mutex<Vec<thread::JoinHandle<()>>>>;

/// Types `line` when the input box is empty, and says so to the window.
/// Holds the shared per-tab delivery lock across the box re-check, paste,
/// delayed Enter (`CONTROL_SUBMIT_DELAY`), and buffered human-key replay.
fn nudge_status_blocks(transport: &dyn crate::transport::SessionTransport) -> bool {
    let (exit, status) = transport.program_status();
    if exit.is_some() {
        return true;
    }
    status.as_ref().is_some_and(|s| {
        s.app.is_some() && matches!(s.state, State::Blocked | State::Working | State::Error)
    })
}

fn type_line(state: &DaemonState, id: u64, line: &Line, debounce_ms: u64) {
    let Some(_guard) = state.try_acquire_loop_delivery_lock(id) else {
        return;
    };
    let Some(transport) = state.get_transport(id) else {
        return;
    };
    // Re-check status, asking state, and input box while holding the delivery
    // lock so a permission wait, question panel, draft, menu, shell mode, cut
    // box, or stashed draft that arrived before lock acquisition is never overwritten.
    if state.is_session_asking(id) || nudge_status_blocks(transport.as_ref()) {
        return;
    }
    let initial_job = state.session_live_job(id);
    let screen = transport.snapshot();
    let empty = input_box::read(&screen).is_some_and(|b| {
        b.content == Content::Empty && !b.shell && !b.stashed && !b.cut && !b.menu
    });
    if !empty {
        return;
    }
    let res = transport
        .send_control_input(&line.prompt, false)
        .and_then(|()| {
            thread::sleep(crate::transport::CONTROL_SUBMIT_DELAY);
            // Re-verify target job/generation, asking state, and permission/work
            // status before submitting Enter. Human keys buffered after paste
            // while `_guard` is held are preserved and replayed after Enter.
            if state.is_session_asking(id)
                || nudge_status_blocks(transport.as_ref())
                || (initial_job.is_some() && state.session_live_job(id) != initial_job)
            {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "auto-nudge target or status changed before Enter",
                ));
            }
            transport.send_control_input("", true)
        });
    if res.is_ok() {
        state.notify_auto_nudge_fired(id, line.reason.clone(), debounce_ms);
    }
}

/// Asks the judge on a thread of its own, so that a slow one holds up no other
/// tab, and types what follows from the answer.
#[allow(clippy::too_many_arguments)]
fn ask_judge(
    calls: &Calls,
    state: Arc<DaemonState>,
    engine: Arc<Mutex<AutoNudgeEngine>>,
    stop: Arc<AtomicBool>,
    judge: Arc<dyn Judge>,
    ticket: Ticket,
    binding: crate::profiles::Binding,
    debounce_ms: u64,
) {
    let Some(cancel) = locked(&engine).cancel_of(&ticket) else {
        return;
    };
    let ask = move || {
        let id = ticket.session_id;
        let mut ticket_and_answer = None;
        // A failure in here counts as no answer. Its message could quote the
        // text of the tab, so it is kept back.
        let asked = guarded(|| {
            let answer = judge.judge_until(judge::cut(&ticket.text), &binding, &cancel);
            ticket_and_answer = Some(answer);
        });
        if let Err(place) = asked {
            report(id, &place);
        }
        let answer = ticket_and_answer.unwrap_or(Err(JudgeFailure::Failed));
        if stop.load(Ordering::Relaxed) || state.is_shutting_down() {
            return;
        }
        let Some(transport) = state.get_transport(id) else {
            return;
        };
        let (_, now) = transport.program_status();
        let judged = locked(&engine).judged(
            &ticket,
            now.as_ref().map_or(State::Idle, |r| r.state),
            now.as_ref().and_then(|r| r.kind),
            transport.user_input_seq(),
            answer,
        );
        if let Some(line) = judged.line {
            type_line(&state, id, &line, debounce_ms);
        }
        // After the line, whose notice this one takes the place of. Also when
        // nothing could be typed: it comes only once.
        if let Some(why) = judged.failed {
            state.notify_auto_nudge_fired(id, Notice::Failed(why).reason(), debounce_ms);
        }
    };
    // Without a thread the question stays unanswered, which types nothing.
    let call = thread::Builder::new()
        .name(concat!(crate::names::cli!(), "-judge").to_owned())
        .spawn(ask);
    let mut calls = locked(calls);
    calls.retain(|call| !call.is_finished());
    calls.extend(call.ok());
}

/// Background worker handle for daemon-attached auto-nudge (`#36`).
pub struct AutoNudgeHandle {
    engine: Arc<Mutex<AutoNudgeEngine>>,
    wake: Arc<Condvar>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    before_due: BeforeDue,
    judge: SharedJudge,
    calls: Calls,
}

impl AutoNudgeHandle {
    pub fn set_enabled(&self, enabled: bool) {
        locked(&self.engine).set_enabled(enabled);
        self.wake.notify_all();
    }

    pub fn is_enabled(&self) -> bool {
        locked(&self.engine).is_enabled()
    }

    pub fn nudge_count(&self, session_id: u64) -> u64 {
        locked(&self.engine).nudge_count(session_id)
    }

    /// Takes the place of Claude Haiku.
    pub fn judge_with(&self, judge: Arc<dyn Judge>) {
        *locked(&self.judge) = judge;
    }

    /// For tests: `gate` gets the session on the worker when its nudge is due,
    /// before anything about it is read.
    pub fn before_due(&self, gate: impl FnMut(u64) + Send + 'static) {
        *locked(&self.before_due) = Some(Box::new(gate));
    }
}

impl Drop for AutoNudgeHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.wake.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        // No call outlives this process: each one is ended, and waited for.
        locked(&self.engine).drop_questions();
        for call in std::mem::take(&mut *locked(&self.calls)) {
            let _ = call.join();
        }
    }
}

/// Attaches the auto-nudge worker to a running `rustermd` [`DaemonState`].
/// Transcript reads and classification run entirely off the UI thread.
pub fn attach_auto_nudge(state: Arc<DaemonState>, config: AutoNudgeConfig) -> AutoNudgeHandle {
    attach(state, config, AutoNudgeEngine::default())
}

fn attach(
    state: Arc<DaemonState>,
    config: AutoNudgeConfig,
    mut engine: AutoNudgeEngine,
) -> AutoNudgeHandle {
    engine.set_enabled(config.enabled);
    engine.set_debounce(config.debounce);
    engine.set_prompt(config.prompt);
    let projects_dir = config.projects_dir;

    let engine = Arc::new(Mutex::new(engine));
    let wake = Arc::new(Condvar::new());
    let stop = Arc::new(AtomicBool::new(false));

    // Subscribe to daemon lifecycle & status transitions.
    let listener_engine = Arc::clone(&engine);
    let listener_wake = Arc::clone(&wake);
    let listener_stop = Arc::clone(&stop);
    let listener_state = Arc::clone(&state);
    state.add_event_listener(Arc::new(move |event| match event {
        DaemonEvent::StatusChanged { id, exit, status } => {
            let (program, _) = crate::shown_state(exit, status.as_ref());
            let term_state = status.as_ref().map_or(State::Idle, |s| s.state);
            let block_kind = status.as_ref().and_then(|s| s.kind);
            let input_seq = listener_state
                .get_transport(id)
                .map_or(0, |t| t.user_input_seq());
            locked(&listener_engine).observe(
                id,
                program,
                term_state,
                block_kind,
                input_seq,
                Instant::now(),
            );
            listener_wake.notify_all();
        }
        DaemonEvent::SessionClosed { id } => {
            locked(&listener_engine).on_tab_closed(id);
            listener_wake.notify_all();
        }
        DaemonEvent::AutoNudgeConfigChanged { global, sessions } => {
            locked(&listener_engine).sync_enabled(global, &sessions);
            listener_wake.notify_all();
        }
        DaemonEvent::AskingChanged { sessions } => {
            locked(&listener_engine).set_asking(&sessions);
        }
        DaemonEvent::JudgeChanged { settings } => {
            locked(&listener_engine).set_judge(settings);
        }
        DaemonEvent::ShuttingDown => {
            // Here and in the drop of the handle: a stop that takes too long
            // ends the process before that drop, and a handle can be dropped
            // while the daemon goes on.
            locked(&listener_engine).drop_questions();
            listener_stop.store(true, Ordering::Relaxed);
            listener_wake.notify_all();
        }
        _ => {}
    }));

    let worker_engine = Arc::clone(&engine);
    let worker_wake = Arc::clone(&wake);
    let worker_stop = Arc::clone(&stop);
    let before_due = BeforeDue::default();
    let worker_gate = Arc::clone(&before_due);
    let judge: SharedJudge = Arc::new(Mutex::new(Arc::new(HaikuJudge::installed())));
    let worker_judge = Arc::clone(&judge);
    let calls = Calls::default();
    let worker_calls = Arc::clone(&calls);
    let worker = thread::Builder::new()
        .name("rusterm-auto-nudge".to_owned())
        .spawn(move || loop {
            if worker_stop.load(Ordering::Relaxed) || state.is_shutting_down() {
                break;
            }
            let (due_id, due_at) = {
                let mut guard = locked(&worker_engine);
                loop {
                    if worker_stop.load(Ordering::Relaxed) || state.is_shutting_down() {
                        return;
                    }
                    match guard.next_due() {
                        Some((id, at)) => {
                            let now = Instant::now();
                            if now >= at {
                                break (id, at);
                            }
                            let wait = at.saturating_duration_since(now);
                            let (next, _) = worker_wake
                                .wait_timeout(guard, wait)
                                .unwrap_or_else(PoisonError::into_inner);
                            guard = next;
                        }
                        None => {
                            guard = worker_wake
                                .wait(guard)
                                .unwrap_or_else(PoisonError::into_inner);
                        }
                    }
                }
            };

            let look = || {
                if let Some(gate) = locked(&worker_gate).as_mut() {
                    gate(due_id);
                }

                // Read transcript / tail lines OUTSIDE the engine lock.
                let Some(info) = state.get_session_info(due_id) else {
                    locked(&worker_engine).on_tab_closed(due_id);
                    return;
                };
                let Some(transport) = state.get_transport(due_id) else {
                    locked(&worker_engine).on_tab_closed(due_id);
                    return;
                };
                let (_, current_report) = transport.program_status();
                let current_state = current_report.as_ref().map_or(State::Idle, |r| r.state);
                let current_block_kind = current_report.as_ref().and_then(|r| r.kind);
                let current_input_seq = transport.user_input_seq();

                // A test has both folders of its own, side by side.
                let sessions = match &projects_dir {
                    Some(projects) => Some(projects.with_file_name("sessions")),
                    None => info.binding.directory().map(|dir| dir.join("sessions")),
                };
                let claude_sid = info
                    .pid
                    .zip(sessions.as_deref())
                    .and_then(|(pid, dir)| claude_session::for_process_tree_in(pid, dir))
                    .map(|s| s.id);
                let projects = match &projects_dir {
                    Some(projects) => Some(projects.clone()),
                    None => info.binding.directory().map(|dir| dir.join("projects")),
                };
                // Only the transcript of this tab counts, for the rules too:
                // two tabs can share a folder, and then the newest file there
                // can be the other one. Without it the screen of the tab is
                // looked at, which is never sent out.
                let own = projects
                    .as_ref()
                    .zip(claude_sid.as_deref())
                    .and_then(|(base, id)| {
                        claude_session::assistant_turn_of(base, &info.folder, id)
                    });
                // The text goes out only when the call takes the way that the
                // `claude` of this tab takes.
                let claude = info
                    .pid
                    .zip(sessions.as_deref())
                    .zip(claude_sid.as_deref())
                    .and_then(|((pid, dir), id)| claude_session::pid_of_session(pid, dir, id));
                let not_to_send = own.is_none()
                    || judge_route::tab_goes_elsewhere(claude, &info.folder, &info.binding);
                let turn =
                    own.or_else(|| claude_session::from_tail_lines(&transport.tail_lines(40)));

                let debounce_ms = config.debounce.as_millis() as u64;
                let due = locked(&worker_engine).due(
                    due_id,
                    Instant::now(),
                    current_state,
                    current_block_kind,
                    current_input_seq,
                    turn.as_ref(),
                    not_to_send,
                );
                match due {
                    Due::Nothing => {}
                    Due::Send(line) => type_line(&state, due_id, &line, debounce_ms),
                    Due::Ask(ticket) => ask_judge(
                        &worker_calls,
                        Arc::clone(&state),
                        Arc::clone(&worker_engine),
                        Arc::clone(&worker_stop),
                        Arc::clone(&locked(&worker_judge)),
                        ticket,
                        info.binding.clone(),
                        debounce_ms,
                    ),
                }
            };
            // One tab must not end this thread, which serves all of them.
            if let Err(place) = guarded(look) {
                locked(&worker_engine).give_up(due_id, due_at);
                report(due_id, &place);
            }
        })
        .expect(concat!(
            "spawn ",
            crate::names::cli!(),
            "-auto-nudge thread"
        ));

    AutoNudgeHandle {
        engine,
        wake,
        stop,
        worker: Some(worker),
        before_due,
        judge,
        calls,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home::Alone;

    #[test]
    fn heuristic_classifier_positive_cases() {
        let c = HeuristicQuestionClassifier;
        for sample in [
            "請回「A」、「B」或「C」讓我知道要走哪個方案。",
            "請選擇你要哪一種實作方式？",
            "We can do this two ways:\n1. Fast path\n2. Full rewrite\nWhich option do you prefer?",
            "Option A: keep SQLite\nOption B: migrate to Postgres\nWhich one?",
            "已完成分析，要我直接修改這三個檔案嗎？",
            "Everything is staged. Should I proceed with the deploy?",
        ] {
            let d = c.classify(sample);
            assert!(d.should_nudge, "expected nudge for {sample:?}, got {d:?}");
        }
    }

    #[test]
    fn heuristic_classifier_negative_and_fail_closed_cases() {
        let c = HeuristicQuestionClassifier;
        for sample in [
            "Done! All 42 tests pass.",
            "修改完成了，還有什麼需要幫忙的嗎？",
            "All checks are green. Let me know if you need anything else!",
            "Option A uses SQLite and Option B uses Postgres in the architecture doc.",
            "我修了三件事：\n- 修了 A\n- 修了 B\n- 修了 C\n這樣可以嗎？",
            "請先手動執行以下指令：\n`! idp login`\n然後再告訴我結果。",
            "! git push origin main\nRun manually in your shell.",
            "I intentionally fell back to plain text instead of AskUserQuestion due to permission rules.",
            "",
        ] {
            let d = c.classify(sample);
            assert!(
                !d.should_nudge,
                "expected NO nudge for {sample:?}, got {d:?}"
            );
        }
    }

    #[test]
    fn debounce_anti_loop_and_user_input_cancellation() {
        let mut engine = AutoNudgeEngine::default();
        engine.set_debounce(Duration::from_millis(100));
        let t0 = Instant::now();

        let turn1 = AssistantTurn {
            turn_key: "turn-1".into(),
            text: "請選擇：\n1. A\n2. B\n要選哪個？".into(),
            used_ask_user_question: false,
        };

        // Working -> Done schedules a pending nudge.
        engine.observe(1, Program::Claude, State::Working, None, 0, t0);
        engine.observe(1, Program::Claude, State::Done, None, 0, t0);
        assert!(engine.has_pending(1));

        // Too early -> None.
        assert!(engine
            .evaluate_due(
                1,
                t0 + Duration::from_millis(50),
                State::Done,
                None,
                0,
                Some(&turn1)
            )
            .is_none());

        // Due -> fires once.
        let fired = engine.evaluate_due(
            1,
            t0 + Duration::from_millis(120),
            State::Done,
            None,
            0,
            Some(&turn1),
        );
        assert!(fired.is_some());
        assert_eq!(engine.nudge_count(1), 1);

        // Consecutive Working -> Done without human input -> anti-loop blocks second nudge!
        let t1 = t0 + Duration::from_millis(200);
        engine.observe(1, Program::Claude, State::Working, None, 0, t1);
        engine.observe(1, Program::Claude, State::Done, None, 0, t1);
        assert!(!engine.has_pending(1), "anti-loop blocks consecutive nudge");

        // Human types (user_input_seq = 1) -> resets anti-loop, schedules on next Working -> Done.
        let t2 = t0 + Duration::from_millis(300);
        engine.observe(1, Program::Claude, State::Working, None, 1, t2);
        engine.observe(1, Program::Claude, State::Done, None, 1, t2);
        assert!(engine.has_pending(1));

        // Human types again during debounce (user_input_seq = 2) -> cancels pending nudge!
        let turn2 = AssistantTurn {
            turn_key: "turn-2".into(),
            text: "Option A or Option B?".into(),
            used_ask_user_question: false,
        };
        assert!(engine
            .evaluate_due(
                1,
                t2 + Duration::from_millis(120),
                State::Done,
                None,
                2,
                Some(&turn2)
            )
            .is_none());
        assert_eq!(engine.nudge_count(1), 1);
    }

    #[test]
    fn sync_enabled_on_tab_closed_handle_and_daemon_events() {
        let mut engine = AutoNudgeEngine::default();
        let t0 = Instant::now();
        engine.set_debounce(Duration::from_millis(20));
        engine.set_enabled(true);
        assert!(engine.is_enabled());

        // Schedule a pending nudge for session 10 and 11.
        engine.observe(10, Program::Claude, State::Working, None, 0, t0);
        engine.observe(10, Program::Claude, State::Done, None, 0, t0);
        engine.observe(11, Program::Claude, State::Working, None, 0, t0);
        engine.observe(11, Program::Claude, State::Done, None, 0, t0);
        assert!(engine.has_pending(10));
        assert!(engine.has_pending(11));

        // sync_enabled disables session 10 explicitly and keeps 11 enabled, then disables global.
        engine.sync_enabled(Some(true), &[(10, false), (11, true)]);
        assert!(!engine.has_pending(10));
        assert!(engine.has_pending(11));
        assert!(engine
            .evaluate_due(
                10,
                t0 + Duration::from_millis(50),
                State::Done,
                None,
                0,
                None
            )
            .is_none());

        // Disabling global cancels any non-overridden session's pending nudge.
        engine.observe(12, Program::Claude, State::Working, None, 0, t0);
        engine.observe(12, Program::Claude, State::Done, None, 0, t0);
        assert!(engine.has_pending(12));
        engine.sync_enabled(Some(false), &[]);
        assert!(!engine.has_pending(12));

        // on_tab_closed cleans up session state and override.
        engine.on_tab_closed(11);
        assert!(!engine.has_pending(11));
        assert_eq!(engine.nudge_count(11), 0);

        // `evaluate_due` edge branches: BlockKind::Question resets anti-loop,
        // non-Done state skips, and `turn == None` fails closed.
        engine.sync_enabled(Some(true), &[]);
        engine.observe(20, Program::Claude, State::Working, None, 0, t0);
        engine.observe(20, Program::Claude, State::Done, None, 0, t0);
        assert!(engine
            .evaluate_due(
                20,
                t0 + Duration::from_millis(50),
                State::Done,
                Some(BlockKind::Question),
                0,
                None
            )
            .is_none());
        engine.observe(21, Program::Claude, State::Working, None, 0, t0);
        engine.observe(21, Program::Claude, State::Done, None, 0, t0);
        assert!(engine
            .evaluate_due(
                21,
                t0 + Duration::from_millis(50),
                State::Working,
                None,
                0,
                None
            )
            .is_none());
        engine.observe(22, Program::Claude, State::Working, None, 0, t0);
        engine.observe(22, Program::Claude, State::Done, None, 0, t0);
        assert!(engine
            .evaluate_due(
                22,
                t0 + Duration::from_millis(50),
                State::Done,
                None,
                0,
                None
            )
            .is_none());

        // Heuristic fallback explanation exclusions (`askuserquestion` + permission/instead/zh).
        for sample in [
            "AskUserQuestion permission denied, asking here?",
            "AskUserQuestion is unavailable, asking instead?",
            "AskUserQuestion 無法使用，請問選哪一個？",
            "AskUserQuestion 改用純文字詢問？",
        ] {
            let d = HeuristicQuestionClassifier.classify(sample);
            assert!(!d.should_nudge);
            assert_eq!(d.reason, "explicit_plain_text_fallback");
        }

        // Live AutoNudgeHandle attached to a DaemonState handles set_enabled,
        // AutoNudgeConfigChanged, real SessionClosed, and clean Shutdown.
        let daemon = Arc::new(DaemonState::new());
        let handle = attach_auto_nudge(
            Arc::clone(&daemon),
            AutoNudgeConfig {
                enabled: false,
                debounce: Duration::from_millis(10),
                prompt: "go".into(),
                projects_dir: None,
            },
        );
        assert!(!handle.is_enabled());
        handle.set_enabled(true);
        assert!(handle.is_enabled());
        assert_eq!(handle.nudge_count(999), 0);
        daemon.set_auto_nudge(Some(false), vec![(1, true)]);
        let mut opts = crate::terminal::SpawnOptions::new("/bin/sh", "/tmp").args(["-c", "read x"]);
        opts.alone();
        let spawned = daemon
            .spawn_session(crate::daemon::SpawnSessionRequest::from_options(
                "ws".into(),
                opts,
                true,
            ))
            .unwrap();
        daemon.close_session(spawned.id);
        daemon.shutdown();
        drop(handle);
    }

    #[test]
    fn auto_nudge_type_line_refuses_to_interleave_while_loop_delivery_lock_is_held() {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

        // Isolated 0700 dir + 0600 create_new capture file (no shared fixed path).
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("rusterm-nudge-lock-{}-{nanos}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .expect("create 0700 dir");
        let cap_path = dir.join("pty_in.bin");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&cap_path)
            .expect("create 0600 capture file");

        let daemon = Arc::new(DaemonState::new());
        let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fired_cb = Arc::clone(&fired);
        daemon.add_event_listener(Arc::new(move |ev| {
            if matches!(ev, crate::daemon::DaemonEvent::AutoNudgeFired { .. }) {
                fired_cb.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            }
        }));

        let edge = "─".repeat(80);
        let script = format!(
            "stty -echo -icanon -isig -icrnl || exit 1; \
             printf '\\033[?2004h\\033]7501;state=done:app=claude-code\\007\\033[2J\\033[H%s\\r\\n❯ \\r\\n%s\\r\\nready\\033[2;3H' '{edge}' '{edge}'; \
             exec /bin/cat >> \"$1\""
        );
        let mut opts = crate::terminal::SpawnOptions::new("/bin/sh", "/tmp").args([
            "-c",
            &script,
            "rusterm-nudge-tui",
            cap_path.to_str().expect("utf8 path"),
        ]);
        opts.alone();
        let info = daemon
            .spawn_session(crate::daemon::SpawnSessionRequest::from_options(
                "ws".into(),
                opts,
                false,
            ))
            .expect("spawn synthetic claude box");
        let transport = daemon.get_transport(info.id).expect("transport");
        let notifier = daemon.status_notifier();
        let (lock, cv) = &*notifier;
        let deadline = Instant::now() + Duration::from_secs(2);
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                let screen = transport.snapshot();
                if input_box::read(&screen).is_some_and(|b| b.content == Content::Empty) {
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (next, _) = cv
                    .wait_timeout(guard, (deadline - now).min(Duration::from_millis(20)))
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
            }
        }
        assert!(
            input_box::read(&transport.snapshot()).is_some_and(|b| b.content == Content::Empty),
            "synthetic box must be recognized as Empty before calling type_line"
        );

        let _guard = daemon
            .try_acquire_loop_delivery_lock(info.id)
            .expect("acquire loop delivery lock");
        let line = Line {
            prompt: "NUDGE".into(),
            reason: "test".into(),
        };
        type_line(&daemon, info.id, &line, 0);

        let fired_count = fired.load(std::sync::atomic::Ordering::Acquire);
        let bytes = std::fs::read(&cap_path).unwrap_or_default();
        daemon.shutdown();
        let _ = std::fs::remove_file(&cap_path);
        let _ = std::fs::remove_dir(&dir);

        assert_eq!(
            fired_count, 0,
            "auto_nudge::type_line must NOT fire AutoNudgeFired while loop delivery lock is held"
        );
        assert!(
            bytes.is_empty(),
            "auto_nudge::type_line must NOT write bytes to PTY while loop delivery lock is held"
        );
    }

    #[test]
    fn auto_nudge_holds_delivery_lock_across_paste_and_delayed_enter_and_orders_human_key_after() {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("rusterm-nudge-rev-{}-{nanos}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .expect("create 0700 dir");
        let cap_path = dir.join("pty_in.bin");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&cap_path)
            .expect("create 0600 capture file");

        let daemon = Arc::new(DaemonState::new());
        let edge = "─".repeat(80);
        let script = format!(
            "stty -echo -icanon -isig -icrnl || exit 1; \
             printf '\\033[?2004h\\033]7501;state=done:app=claude-code\\007\\033[2J\\033[H%s\\r\\n❯ \\r\\n%s\\r\\nready\\033[2;3H' '{edge}' '{edge}'; \
             exec /bin/cat >> \"$1\""
        );
        let mut opts = crate::terminal::SpawnOptions::new("/bin/sh", "/tmp").args([
            "-c",
            &script,
            "rusterm-nudge-rev-tui",
            cap_path.to_str().expect("utf8 path"),
        ]);
        opts.alone();
        let info = daemon
            .spawn_session(crate::daemon::SpawnSessionRequest::from_options(
                "ws".into(),
                opts,
                false,
            ))
            .expect("spawn synthetic claude box");
        let transport = daemon.get_transport(info.id).expect("transport");
        let notifier = daemon.status_notifier();
        let (lock, cv) = &*notifier;
        let deadline = Instant::now() + Duration::from_secs(2);
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                let screen = transport.snapshot();
                if input_box::read(&screen).is_some_and(|b| b.content == Content::Empty)
                    && screen.cursor_cell.is_some()
                {
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (next, _) = cv
                    .wait_timeout(guard, (deadline - now).min(Duration::from_millis(20)))
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
            }
        }
        assert!(
            input_box::read(&transport.snapshot()).is_some_and(|b| b.content == Content::Empty),
            "synthetic box must be recognized as Empty before calling type_line"
        );

        let daemon_cb = Arc::clone(&daemon);
        let sid = info.id;
        let hook_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_fired_cb = Arc::clone(&hook_fired);
        let loop_acquired_mid_nudge = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let loop_acquired_cb = Arc::clone(&loop_acquired_mid_nudge);
        daemon.set_test_after_control_paste_hook(
            sid,
            Some(Box::new(move || {
                hook_fired_cb.store(true, std::sync::atomic::Ordering::Release);
                // Probe shared delivery lock strictly AFTER paste and BEFORE delayed `\r`.
                let mid_guard = daemon_cb.try_acquire_loop_delivery_lock(sid);
                loop_acquired_cb.store(mid_guard.is_some(), std::sync::atomic::Ordering::Release);
                drop(mid_guard);
                // Human key arriving mid-nudge MUST be buffered and land strictly AFTER `\r`.
                let _ = daemon_cb.test_dispatch_write_user(sid, b"H");
            })),
        );

        let line = Line {
            prompt: "NUDGE".into(),
            reason: "test".into(),
        };
        type_line(&daemon, sid, &line, 0);

        let expected = b"\x1b[200~NUDGE\x1b[201~\rH";
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        let received = loop {
            let b = std::fs::read(&cap_path).unwrap_or_default();
            if b.len() >= expected.len() || Instant::now() >= wait_deadline {
                break b;
            }
            thread::sleep(Duration::from_millis(10));
        };
        daemon.shutdown();
        let _ = std::fs::remove_file(&cap_path);
        let _ = std::fs::remove_dir(&dir);

        assert!(
            hook_fired.load(std::sync::atomic::Ordering::Acquire),
            "after-control-paste hook must have fired between paste and delayed Enter"
        );
        assert!(
            !loop_acquired_mid_nudge.load(std::sync::atomic::Ordering::Acquire),
            "loop delivery lock must NOT be acquirable between nudge paste and delayed Enter"
        );
        assert_eq!(
            received, expected,
            "human key `H` typed between nudge paste and delayed Enter must arrive strictly AFTER `\\r`, once, in order"
        );
    }

    fn spawn_nudge_boundary_box(
        label: &str,
    ) -> (
        Arc<DaemonState>,
        u64,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = (0..64)
            .find_map(|_| {
                let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let d = std::path::PathBuf::from(format!(
                    "/tmp/rnb-{}-{label}-{n}",
                    std::process::id()
                ));
                match std::fs::DirBuilder::new().mode(0o700).create(&d) {
                    Ok(()) => Some(d),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create 0700 nudge dir: {e}"),
                }
            })
            .expect("allocate unique 0700 nudge dir");
        let cap_path = dir.join("pty_in.bin");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&cap_path)
            .expect("create 0600 nudge capture file");

        let daemon = Arc::new(DaemonState::new());
        let edge = "─".repeat(80);
        let inner = format!(
            "stty -echo -icanon -isig -icrnl || exit 1; \
             printf '\\033[?2004h\\033]7501;state=done:app=claude-code\\007\\033[2J\\033[H%s\\r\\n❯ \\r\\n%s\\r\\nready\\033[2;3H' '{edge}' '{edge}'; \
             exec /bin/cat >> \"$1\""
        );
        let mut opts = crate::terminal::SpawnOptions::new("/bin/sh", "/tmp").args([
            "-c",
            "set -m; /bin/sh -c \"$1\" rusterm-nudge-fg \"$2\"",
            "rusterm-nudge-shell",
            &inner,
            cap_path.to_str().expect("utf8 path"),
        ]);
        opts.alone();
        let info = daemon
            .spawn_session(crate::daemon::SpawnSessionRequest::from_options(
                "ws".into(),
                opts,
                false,
            ))
            .expect("spawn synthetic claude box");
        let transport = daemon.get_transport(info.id).expect("transport");
        let notifier = daemon.status_notifier();
        let (lock, cv) = &*notifier;
        let deadline = Instant::now() + Duration::from_secs(2);
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                let screen = transport.snapshot();
                if input_box::read(&screen).is_some_and(|b| b.content == Content::Empty)
                    && screen.cursor_cell.is_some()
                    && daemon.session_live_job(info.id).is_some()
                {
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (next, _) = cv
                    .wait_timeout(guard, (deadline - now).min(Duration::from_millis(20)))
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
            }
        }
        assert!(
            input_box::read(&transport.snapshot()).is_some_and(|b| b.content == Content::Empty),
            "synthetic box must be recognized as Empty before calling type_line"
        );
        let (_, init_status) = transport.program_status();
        assert_eq!(
            init_status.as_ref().and_then(|s| s.app.as_deref()),
            Some("claude-code"),
            "initial synthetic foreground status must report app=claude-code"
        );
        assert_eq!(
            init_status.as_ref().map(|s| s.state),
            Some(State::Done),
            "initial synthetic foreground status must report State::Done"
        );
        assert!(
            daemon.session_live_job(info.id).is_some(),
            "synthetic independent foreground job (PGID, generation) must be observed before injecting Blocked"
        );
        (daemon, info.id, dir, cap_path)
    }

    #[test]
    fn auto_nudge_type_line_refuses_when_permission_wait_before_lock() {
        let (daemon, sid, dir, cap_path) = spawn_nudge_boundary_box("pre");
        let (pgid, gen) = daemon
            .session_live_job(sid)
            .expect("observed live foreground job");
        daemon.test_apply_osc_status(sid, "state=blocked:app=claude-code", Some(pgid as i32));
        let (_, status) = daemon
            .get_transport(sid)
            .expect("transport")
            .program_status();
        assert_eq!(
            status.as_ref().and_then(|s| s.app.as_deref()),
            Some("claude-code"),
            "injected Blocked status must keep app=claude-code"
        );
        assert_eq!(
            status.as_ref().map(|s| s.state),
            Some(State::Blocked),
            "program_status() must report State::Blocked before type_line"
        );
        assert_eq!(
            daemon.session_live_job(sid),
            Some((pgid, gen)),
            "foreground job (PGID, generation) must match after Blocked injection"
        );

        let line = Line {
            prompt: "NUDGE".into(),
            reason: "test".into(),
        };
        type_line(&daemon, sid, &line, 0);

        let deadline = Instant::now() + Duration::from_millis(200);
        let received = loop {
            let b = std::fs::read(&cap_path).unwrap_or_default();
            if !b.is_empty() || Instant::now() >= deadline {
                break b;
            }
            thread::sleep(Duration::from_millis(10));
        };
        daemon.shutdown();
        let _ = std::fs::remove_file(&cap_path);
        let _ = std::fs::remove_dir(&dir);

        assert!(
            received.is_empty(),
            "auto_nudge::type_line must write 0 bytes when state is Blocked before lock (got {received:?})"
        );
    }

    #[test]
    fn auto_nudge_type_line_aborts_enter_when_permission_wait_arrives_after_paste() {
        let (daemon, sid, dir, cap_path) = spawn_nudge_boundary_box("mid");
        let (pgid, gen) = daemon
            .session_live_job(sid)
            .expect("observed live foreground job");
        let hook_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_fired_cb = Arc::clone(&hook_fired);
        let daemon_cb = Arc::clone(&daemon);
        daemon.set_test_after_control_paste_hook(
            sid,
            Some(Box::new(move || {
                hook_fired_cb.store(true, std::sync::atomic::Ordering::Release);
                daemon_cb.test_apply_osc_status(
                    sid,
                    "state=blocked:app=claude-code",
                    Some(pgid as i32),
                );
                let (_, status) = daemon_cb
                    .get_transport(sid)
                    .expect("transport")
                    .program_status();
                assert_eq!(
                    status.as_ref().and_then(|s| s.app.as_deref()),
                    Some("claude-code"),
                    "injected mid-nudge Blocked status must keep app=claude-code"
                );
                assert_eq!(
                    status.as_ref().map(|s| s.state),
                    Some(State::Blocked),
                    "program_status() must report State::Blocked after paste"
                );
                assert_eq!(
                    daemon_cb.session_live_job(sid),
                    Some((pgid, gen)),
                    "foreground job (PGID, generation) must match after mid-nudge Blocked injection"
                );
            })),
        );

        let line = Line {
            prompt: "NUDGE".into(),
            reason: "test".into(),
        };
        type_line(&daemon, sid, &line, 0);

        let deadline = Instant::now() + Duration::from_millis(250);
        let received = loop {
            let b = std::fs::read(&cap_path).unwrap_or_default();
            if b.contains(&b'\r') || Instant::now() >= deadline {
                break b;
            }
            thread::sleep(Duration::from_millis(10));
        };
        daemon.shutdown();
        let _ = std::fs::remove_file(&cap_path);
        let _ = std::fs::remove_dir(&dir);

        assert!(
            hook_fired.load(std::sync::atomic::Ordering::Acquire),
            "after-control-paste hook must have fired between paste and delayed Enter"
        );
        assert!(
            !received.contains(&b'\r'),
            "auto_nudge::type_line must NOT send Enter when state becomes Blocked after paste (got {received:?})"
        );
    }
}

#[cfg(test)]
#[path = "auto_nudge_fail_tests.rs"]
mod fail_tests;
