//! The questions that the window has, and what the user does with them. A
//! question belongs to the terminal that asked (`session_id`). It lives only
//! here and only while its caller is connected.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use surface_app::AccessibilityPress;
use weave_desktop::Action;

use super::held::TOKEN;
use super::Question;
use crate::control::{ControlEnvelope, ControlResponse};
use crate::live::{RepeatKey, SessionId};
use crate::sessions::Sessions;
use crate::{Program, Rusterm, Session, Shared};

/// The most calls of one terminal that wait, and of the window.
const OF_A_TAB: usize = 4;
const OF_THE_WINDOW: usize = 64;
/// How long "Answered: …" is shown.
const ANSWERED: Duration = Duration::from_secs(3);
/// How long a question that took the place of another one takes nothing: a
/// click or a key was still meant for the other.
const FRESH: Duration = Duration::from_millis(500);
/// Brief Enter guard after Enter-driven transitions and on entering review.
const ENTER_GUARD: Duration = Duration::from_millis(220);
/// Same-spot rapid double-click window across step transitions.
const DOUBLE_CLICK_TIME: Duration = Duration::from_millis(380);
/// Maximum pointer distance (logical px) treated as the same spot.
const DOUBLE_CLICK_DIST: f32 = 28.0;

#[derive(Default)]
pub(crate) struct Asks {
    /// In the order of arrival.
    waiting: Vec<Waiting>,
    /// What a tab says of the questions whose callers left, with their texts
    /// to copy.
    pub notices: HashMap<SessionId, Vec<String>>,
    /// The tabs whose notice is of a question that went back to the agent.
    pub went_back: HashSet<SessionId>,
    /// Tracks whether the active cancellation notice on a tab refers to a local
    /// question or a forwarded question from another source tab (#499).
    pub notice_origin: HashMap<SessionId, NoticeOrigin>,
    /// Answering tabs where a caller cancelled while another question waits
    /// behind it. Keyboard stays locked on the notice until `⌘J`, `Esc`, or
    /// dismissing the notice.
    pub notice_locked: HashSet<SessionId>,
    /// Brief return notice shown on an origin tab when a console closes,
    /// switches, or unsets and sends an unanswered question back (#499).
    pub returned: HashMap<SessionId, String>,
    /// What a tab says of the answer that was just sent.
    pub answered: HashMap<SessionId, (u64, String)>,
    /// Brief non-answer feedback after `asked_back` or `stopped` (#537).
    pub outcome: HashMap<SessionId, (u64, Outcome)>,
    /// Originating tabs stopped by the user (#537): kept in `panels()` so
    /// Auto-Ask stays silent until the next user input or message.
    pub stopped: HashMap<SessionId, u64>,
    count: u64,
    /// The tabs whose question came or went since the window last looked.
    pub news: Vec<SessionId>,
}

/// Non-answer outcome shown briefly after sending `asked_back` or `stopped` (#537).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    AskedBack,
    Stopped,
}

/// Source metadata for the cancellation notice shown on a tab (#499).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoticeOrigin {
    Local,
    Forwarded(Option<SessionId>),
}

/// The question step and edit state that a panel control was drawn for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StepContext {
    pub at: usize,
    pub editing: bool,
}

/// Press leases scoped to one `(answering, generation, draft.at, draft.editing.is_some())`.
/// Replacing them on every transfer or step change makes Surface cancel any held pointer
/// or Space press and ensures cached `Action` closures never carry a stale tab or generation.
#[derive(Default)]
struct StepPresses {
    key: Option<(SessionId, u64, StepContext)>,
    handles: HashMap<String, AccessibilityPress<Action>>,
}

pub(crate) struct Waiting {
    /// Names this question. Whatever the panel does carries it.
    pub token: String,
    /// Monotonic transfer generation; incremented on every ownership change (#499).
    pub generation: u64,
    /// Set for a moment after it took the place of another one.
    pub fresh: Option<u64>,
    /// The tab whose caller holds the open reply connection (immutable).
    pub origin: SessionId,
    /// The single tab currently allowed to answer or dismiss this request.
    pub answering: SessionId,
    pub questions: Rc<[Question]>,
    pub draft: Draft,
    pub since: Instant,
    pub program: Program,
    /// Most recent primary pointer-down `(control_id, position)` on a panel control.
    pending_pointer: RefCell<Option<(String, (f32, f32))>>,
    /// Per-step leased press handles for controls that share IDs across steps.
    presses: RefCell<StepPresses>,
    /// Set while `asked_back` or `stopped` waits for `ask.sent` from `held.rs` (#537).
    pub pending_send: Option<PendingSend>,
    reply: SyncSender<ControlResponse>,
    request: Value,
}

/// Metadata for an `asked_back` or `stopped` result awaiting socket write confirmation (#537).
#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingSend {
    pub outcome: Outcome,
    pub origin_input_seq: u64,
    pub key: Option<RepeatKey>,
}

/// Backup of a question's draft while editing it from the review list.
#[derive(Clone)]
pub(crate) struct EditBackup {
    pub at: usize,
    pub picks: BTreeSet<usize>,
    pub own: String,
}

/// What the user has chosen so far.
#[derive(Clone, Default)]
pub(crate) struct Draft {
    /// The question that is shown; the number of them for the list at the end.
    pub at: usize,
    pub picks: Vec<BTreeSet<usize>>,
    pub own: Vec<String>,
    /// Remembered option focus index for each question.
    pub focus: Vec<usize>,
    /// Set while editing a question from the review list.
    pub editing: Option<EditBackup>,
    /// Brief Enter guard armed after Enter-driven transitions and on entering review.
    pub enter_guard_until: Option<Instant>,
    /// Last pointer click that triggered a step transition.
    pub last_transition_click: Option<(Instant, (f32, f32))>,
    /// Inline reminder (e.g. when jumping back to an unanswered question).
    pub notice: Option<String>,
    /// True while confirming a manual **Forward to console** action (#499).
    pub confirming_forward: bool,
    /// Monotonic token for each forward confirmation bar open/close so a stale
    /// confirm action delivered after `Esc` is ignored (#499).
    pub confirm_forward_seq: u64,
    /// True while writing a clarification question back to the agent (#537).
    pub ask_back_open: bool,
    /// Per-question text written back to the agent, kept apart from `own` (#537).
    pub ask_back_text: Vec<String>,
    /// Monotonic guard token for each ask-back open/close (#537).
    pub ask_back_seq: u64,
    /// True while confirming **Tell the agent to stop** (#537).
    pub confirming_stop: bool,
    /// Monotonic guard token for each stop confirmation open/close (#537).
    pub confirm_stop_seq: u64,
    /// Whether `ask_back_open` was active when ✕ opened stop confirmation (#537).
    pub stop_return_ask_back: bool,
    pub folded: bool,
}

impl Waiting {
    pub(crate) fn can_confirm_forward(&self, seq: u64) -> bool {
        !self.is_forwarded()
            && self.draft.confirming_forward
            && self.draft.confirm_forward_seq == seq
    }

    pub(crate) fn can_confirm_stop(&self, seq: u64) -> bool {
        self.draft.confirming_stop && self.draft.confirm_stop_seq == seq
    }

    pub(crate) fn ask_back_text_at(&self, at: usize) -> &str {
        self.draft.ask_back_text.get(at).map_or("", String::as_str)
    }

    pub(crate) fn can_send_ask_back(&self, seq: u64) -> bool {
        self.draft.ask_back_open
            && self.draft.ask_back_seq == seq
            && self.draft.at < self.questions.len()
            && !self.ask_back_text_at(self.draft.at).trim().is_empty()
    }
    pub(crate) fn is_forwarded(&self) -> bool {
        self.origin != self.answering
    }

    pub(crate) fn step_context(&self) -> StepContext {
        StepContext {
            at: self.draft.at,
            editing: self.draft.editing.is_some(),
        }
    }

    pub(crate) fn matches_step(&self, ctx: StepContext) -> bool {
        self.step_context() == ctx
    }

    pub(crate) fn record_pending_pointer(&self, control_id: &str, pos: (f32, f32)) {
        *self.pending_pointer.borrow_mut() = Some((control_id.to_owned(), pos));
    }

    pub(crate) fn clear_pending_pointer(&self) {
        *self.pending_pointer.borrow_mut() = None;
    }

    fn take_pointer_for(&self, control_id: Option<&str>) -> Option<(f32, f32)> {
        let recorded = self.pending_pointer.borrow_mut().take()?;
        let id = control_id?;
        (recorded.0 == id).then_some(recorded.1)
    }

    /// Returns a transfer- and step-scoped press lease for `control_id`.
    pub(crate) fn press_handle(
        &self,
        control_id: &str,
        build: impl FnOnce() -> Action,
    ) -> AccessibilityPress<Action> {
        let key = (self.answering, self.generation, self.step_context());
        let mut presses = self.presses.borrow_mut();
        if presses.key != Some(key) {
            presses.key = Some(key);
            presses.handles.clear();
        }
        presses
            .handles
            .entry(control_id.to_owned())
            .or_insert_with(|| AccessibilityPress::new(build()))
            .clone()
    }

    /// Whether the question `at` has an answer.
    pub(crate) fn is_answered(&self, at: usize) -> bool {
        !self.draft.picks[at].is_empty() || !self.draft.own[at].trim().is_empty()
    }

    /// Whether a pointer-down at `pos` looks like a rapid same-spot double-click
    /// right after a step transition.
    pub(crate) fn is_same_spot_double_click(&self, pos: (f32, f32), click_count: u8) -> bool {
        let Some((when, prev)) = self.draft.last_transition_click else {
            return false;
        };
        if when.elapsed() > DOUBLE_CLICK_TIME {
            return false;
        }
        let dist = ((pos.0 - prev.0).powi(2) + (pos.1 - prev.1).powi(2)).sqrt();
        dist <= DOUBLE_CLICK_DIST || (click_count >= 2 && dist <= DOUBLE_CLICK_DIST * 2.0)
    }

    pub(crate) fn enter_guarded(&self, now: Instant) -> bool {
        self.draft
            .enter_guard_until
            .is_some_and(|until| now < until)
    }

    /// The labels that are chosen, and the own answer.
    fn answer(&self, at: usize) -> (Vec<&str>, Option<&str>) {
        let options = &self.questions[at].options;
        let chosen = self.draft.picks[at]
            .iter()
            .map(|&n| options[n].label.as_str())
            .collect();
        let own = self.draft.own[at].trim();
        (chosen, Some(own).filter(|own| !own.is_empty()))
    }

    /// The answer of the question `at` in one line.
    pub(crate) fn said(&self, at: usize) -> String {
        let (mut chosen, own) = self.answer(at);
        chosen.extend(own);
        chosen.join(", ")
    }

    /// The questions as a text, to copy.
    fn copy(&self) -> String {
        let one = |question: &Question| {
            let options = question.options.iter().map(|choice| {
                let about = choice.description.as_deref();
                let about = about.map_or(String::new(), |about| format!(": {about}"));
                format!("- {}{about}", choice.label)
            });
            format!(
                "{}\n{}",
                question.text,
                options.collect::<Vec<_>>().join("\n")
            )
        };
        let all: Vec<_> = self.questions.iter().map(one).collect();
        all.join("\n\n")
    }

    fn send(&self, result: Value) {
        let _ = self.send_result(result);
    }

    fn send_result(&self, result: Value) -> bool {
        // A caller that left does not listen.
        self.reply
            .try_send(ControlResponse::ok(self.request.clone(), result))
            .is_ok()
    }
}

impl Asks {
    /// Keeps the text of a question whose caller left on `target`, and of
    /// those before it, as many as a tab can have waiting.
    fn keep_on(&mut self, target: SessionId, one: &Waiting, back: bool) {
        // The notice says of all its questions that they went back, or of
        // none.
        if back && !self.notices.contains_key(&target) {
            self.went_back.insert(target);
        } else if !back {
            self.went_back.remove(&target);
        }
        let incoming = if target == one.origin {
            NoticeOrigin::Local
        } else {
            NoticeOrigin::Forwarded(Some(one.origin))
        };
        self.notice_origin
            .entry(target)
            .and_modify(|existing| {
                if *existing != incoming {
                    *existing = if matches!(
                        (*existing, incoming),
                        (NoticeOrigin::Forwarded(_), _) | (_, NoticeOrigin::Forwarded(_))
                    ) {
                        NoticeOrigin::Forwarded(None)
                    } else {
                        NoticeOrigin::Local
                    };
                }
            })
            .or_insert(incoming);
        let texts = self.notices.entry(target).or_default();
        texts.push(one.copy());
        let over = texts.len().saturating_sub(OF_A_TAB);
        texts.drain(..over);
    }

    fn keep(&mut self, one: &Waiting, back: bool) {
        self.keep_on(one.answering, one, back);
    }

    /// The question that the terminal `session` shows now.
    pub(crate) fn of(&self, session: SessionId) -> Option<&Waiting> {
        self.waiting.iter().find(|one| one.answering == session)
    }

    fn of_mut(&mut self, session: SessionId) -> Option<&mut Waiting> {
        self.waiting.iter_mut().find(|one| one.answering == session)
    }

    /// Number of queued questions currently assigned to `answering`.
    pub(crate) fn queue_len(&self, answering: SessionId) -> usize {
        self.waiting
            .iter()
            .filter(|one| one.answering == answering)
            .count()
    }

    #[cfg(test)]
    pub(crate) fn push_test_waiting(&mut self, token: &str, session: SessionId) {
        let (reply, _) = std::sync::mpsc::sync_channel(1);
        let q = Question {
            name: "H".to_owned(),
            text: "Q?".to_owned(),
            multiple: false,
            options: Vec::new(),
        };
        self.waiting.push(Waiting {
            token: token.to_owned(),
            generation: 1,
            fresh: None,
            origin: session,
            answering: session,
            questions: Rc::from([q]),
            draft: Draft::default(),
            since: Instant::now(),
            program: Program::Claude,
            pending_pointer: RefCell::new(None),
            presses: RefCell::new(StepPresses::default()),
            pending_send: None,
            reply,
            request: Value::Null,
        });
    }

    #[cfg(test)]
    pub(crate) fn clear_test_waiting(&mut self) {
        self.waiting.clear();
    }

    /// Number of active questions originated by `origin`.
    pub(crate) fn origin_count(&self, origin: SessionId) -> usize {
        self.waiting
            .iter()
            .filter(|one| one.origin == origin)
            .count()
    }

    /// 1-based position `(pos, total)` of `token` in `answering`'s FIFO queue.
    pub(crate) fn queue_position(
        &self,
        answering: SessionId,
        token: &str,
    ) -> Option<(usize, usize)> {
        let mut total = 0;
        let mut pos = None;
        for one in self.waiting.iter().filter(|one| one.answering == answering) {
            total += 1;
            if one.token == token {
                pos = Some(total);
            }
        }
        pos.map(|p| (p, total))
    }

    /// The next queued question on `answering` after the currently shown one.
    pub(crate) fn next_after(&self, answering: SessionId) -> Option<&Waiting> {
        self.waiting
            .iter()
            .filter(|one| one.answering == answering)
            .nth(1)
    }

    /// The first active question originated by `origin` currently answered elsewhere.
    pub(crate) fn forwarded_from(&self, origin: SessionId) -> Option<&Waiting> {
        self.waiting
            .iter()
            .find(|one| one.origin == origin && one.answering != origin)
    }

    /// Moves all forwarded requests (`origin != from`) currently on `from` to
    /// the back of `to`'s FIFO queue, bumping generation and arming the fresh
    /// guard. Local questions (`origin == from`) stay on `from`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn move_forwarded(&mut self, from: SessionId, to: SessionId) -> Vec<SessionId> {
        self.move_forwarded_timed(from, to).0
    }

    pub(crate) fn move_forwarded_timed(
        &mut self,
        from: SessionId,
        to: SessionId,
    ) -> (Vec<SessionId>, Vec<(SessionId, u64)>) {
        if from == to {
            return (Vec::new(), Vec::new());
        }
        let from_front_before = self.of(from).map(|w| w.token.clone());
        let to_front_before = self.of(to).map(|w| w.token.clone());
        let mut moved_origins = Vec::new();
        let mut timers = Vec::new();
        let mut stayed = Vec::with_capacity(self.waiting.len());
        let mut moved = Vec::new();
        let prev = std::mem::take(&mut self.waiting);
        for mut one in prev {
            if one.answering == from && one.origin != from {
                one.answering = to;
                one.generation = one.generation.saturating_add(1);
                one.clear_pending_pointer();
                one.presses.borrow_mut().handles.clear();
                one.draft.last_transition_click = None;
                one.draft.enter_guard_until = None;
                one.draft.confirming_forward = false;
                one.draft.confirm_forward_seq = one.draft.confirm_forward_seq.saturating_add(1);
                one.draft.confirming_stop = false;
                one.draft.confirm_stop_seq = one.draft.confirm_stop_seq.saturating_add(1);
                one.draft.stop_return_ask_back = false;
                one.draft.ask_back_seq = one.draft.ask_back_seq.saturating_add(1);
                moved_origins.push(one.origin);
                moved.push(one);
            } else {
                stayed.push(one);
            }
        }
        stayed.extend(moved);
        self.waiting = stayed;
        if !moved_origins.is_empty() {
            let from_front_after = self.of(from).map(|w| w.token.clone());
            if from_front_after.is_some() && from_front_after != from_front_before {
                if let Some(line) = self.freshen(from) {
                    timers.push((from, line));
                }
            }
            let to_front_after = self.of(to).map(|w| w.token.clone());
            if to_front_after.is_some() && to_front_after != to_front_before {
                if let Some(line) = self.freshen(to) {
                    timers.push((to, line));
                }
            }
        }
        (moved_origins, timers)
    }

    /// Returns all forwarded requests (`origin != from`) currently on `from`
    /// back to their own `origin` tabs, preserving full drafts and custom text.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn return_forwarded(&mut self, from: SessionId, reason: &str) -> Vec<SessionId> {
        self.return_forwarded_timed(from, reason).0
    }

    pub(crate) fn return_forwarded_timed(
        &mut self,
        from: SessionId,
        reason: &str,
    ) -> (Vec<SessionId>, Vec<(SessionId, u64)>) {
        let from_front_before = self.of(from).map(|w| w.token.clone());
        let mut front_before: HashMap<SessionId, Option<String>> = HashMap::new();
        for one in &self.waiting {
            if one.answering == from && one.origin != from {
                let origin = one.origin;
                front_before
                    .entry(origin)
                    .or_insert_with(|| self.of(origin).map(|w| w.token.clone()));
            }
        }
        let mut returned_origins = Vec::new();
        let mut fresh_targets = Vec::new();
        let mut timers = Vec::new();
        for one in &mut self.waiting {
            if one.answering == from && one.origin != from {
                let origin = one.origin;
                one.answering = origin;
                one.generation = one.generation.saturating_add(1);
                one.clear_pending_pointer();
                one.presses.borrow_mut().handles.clear();
                one.draft.last_transition_click = None;
                one.draft.enter_guard_until = None;
                one.draft.confirming_forward = false;
                one.draft.confirm_forward_seq = one.draft.confirm_forward_seq.saturating_add(1);
                one.draft.confirming_stop = false;
                one.draft.confirm_stop_seq = one.draft.confirm_stop_seq.saturating_add(1);
                one.draft.stop_return_ask_back = false;
                one.draft.ask_back_seq = one.draft.ask_back_seq.saturating_add(1);
                returned_origins.push(origin);
                fresh_targets.push(origin);
                self.returned.insert(origin, reason.to_owned());
            }
        }
        if !returned_origins.is_empty() {
            let from_front_after = self.of(from).map(|w| w.token.clone());
            if from_front_after.is_some() && from_front_after != from_front_before {
                if let Some(line) = self.freshen(from) {
                    timers.push((from, line));
                }
            }
        }
        fresh_targets.sort_unstable();
        fresh_targets.dedup();
        for target in fresh_targets {
            let after = self.of(target).map(|w| w.token.clone());
            let before = front_before.get(&target).and_then(Clone::clone);
            if after.is_some() && after != before {
                if let Some(line) = self.freshen(target) {
                    timers.push((target, line));
                }
            }
        }
        (returned_origins, timers)
    }

    /// The question `token`, when the terminal still shows it, it takes what
    /// the user does, and (if provided) it is still on `step`.
    fn shown_mut(
        &mut self,
        session: SessionId,
        token: &str,
        step: Option<StepContext>,
    ) -> Option<&mut Waiting> {
        if self.notice_locked.contains(&session) {
            return None;
        }
        let one = self.of_mut(session)?;
        Some(one).filter(|one| {
            one.token == token
                && one.fresh.is_none()
                && step.is_none_or(|ctx| one.matches_step(ctx))
        })
    }

    /// Like `shown_mut`, also verifying transfer `generation`.
    fn shown_mut_gen(
        &mut self,
        session: SessionId,
        token: &str,
        generation: u64,
        step: Option<StepContext>,
    ) -> Option<&mut Waiting> {
        if self.notice_locked.contains(&session) {
            return None;
        }
        let one = self.of_mut(session)?;
        Some(one).filter(|one| {
            one.token == token
                && one.generation == generation
                && one.fresh.is_none()
                && step.is_none_or(|ctx| one.matches_step(ctx))
        })
    }

    /// Another question of `session` came to the front.
    fn freshen(&mut self, session: SessionId) -> Option<u64> {
        let line = self.count + 1;
        self.of_mut(session)?.fresh = Some(line);
        self.count = line;
        Some(line)
    }

    /// The terminals that have a panel: answering, waiting origin, or notice
    /// that a question went without an answer.
    pub(crate) fn panels(&self) -> Vec<SessionId> {
        let answering = self.waiting.iter().map(|one| one.answering);
        let origins = self.waiting.iter().map(|one| one.origin);
        let mut all: Vec<_> = answering
            .chain(origins)
            .chain(
                // A question that went back is one of the agent's own screen.
                self.notices
                    .keys()
                    .filter(|id| !self.went_back.contains(id))
                    .copied(),
            )
            .chain(self.stopped.keys().copied())
            .collect();
        all.sort_unstable();
        all.dedup();
        all
    }

    pub(crate) fn is_stopped(&self, session: SessionId) -> bool {
        self.stopped.contains_key(&session)
    }

    pub(crate) fn stopped_before(&self, session: SessionId, input_seq: u64) -> bool {
        self.stopped
            .get(&session)
            .is_some_and(|&seq| input_seq > seq)
    }

    /// Whether `session` has any visible content for the Inspector Questions page
    /// (an active request, a read-only waiting card, a cancellation notice, a
    /// return banner, or a brief answered/outcome confirmation).
    pub(crate) fn has_tab_panel(&self, session: SessionId) -> bool {
        self.of(session).is_some()
            || self.forwarded_from(session).is_some()
            || self.notices.contains_key(&session)
            || self.returned.contains_key(&session)
            || self.answered.contains_key(&session)
            || self.outcome.contains_key(&session)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }

    pub(crate) fn has_state(&self) -> bool {
        !self.waiting.is_empty()
            || !self.notices.is_empty()
            || !self.went_back.is_empty()
            || !self.notice_origin.is_empty()
            || !self.notice_locked.is_empty()
            || !self.returned.is_empty()
            || !self.answered.is_empty()
            || !self.outcome.is_empty()
            || !self.stopped.is_empty()
    }
}

/// Whether `id` belongs to a live, non-exited, non-temporary terminal tab.
pub(crate) fn session_is_live(app: &Rusterm, id: SessionId) -> bool {
    app.profiles
        .iter()
        .flat_map(|p| &p.workspaces)
        .flat_map(|w| &w.sessions)
        .any(|tab| tab.live == Some(id) && tab.exit.is_none() && tab.tty_parent.is_none())
}

/// Live tabs that currently have a question panel or actionable notice.
pub(crate) fn live_panels(app: &Rusterm) -> Vec<SessionId> {
    let mut panels = app.asks.panels();
    panels.retain(|&id| session_is_live(app, id));
    panels
}

/// The terminals whose question or transient ask state nobody can answer any
/// more: they are closed, or their program ended.
pub(crate) fn orphans(app: &Rusterm) -> Vec<SessionId> {
    let mut gone: Vec<_> = app
        .asks
        .waiting
        .iter()
        .flat_map(|one| [one.origin, one.answering])
        .chain(app.asks.notices.keys().copied())
        .chain(app.asks.went_back.iter().copied())
        .chain(app.asks.notice_origin.keys().copied())
        .chain(app.asks.notice_locked.iter().copied())
        .chain(app.asks.returned.keys().copied())
        .chain(app.asks.answered.keys().copied())
        .chain(app.asks.outcome.keys().copied())
        .chain(app.asks.stopped.keys().copied())
        .collect();
    gone.sort_unstable();
    gone.dedup();
    gone.retain(|&id| !session_is_live(app, id));
    gone
}

pub(crate) fn close_orphans(shared: Shared, sessions: &Rc<Sessions>, gone: Vec<SessionId>) {
    let mut timers = Vec::new();
    shared.1.update(|h| {
        for id in gone {
            timers.extend(handle_dead_session(
                h,
                id,
                "The workspace console closed. Your draft was returned.",
            ));
        }
    });
    for (tab, line) in timers {
        sessions.after(tab, line, FRESH);
    }
}

pub(crate) fn on_tab_closed(shared: Shared, sessions: &Rc<Sessions>, closed: SessionId) {
    close_orphans(shared, sessions, vec![closed]);
    for id in take_news(shared) {
        sessions.wake(id);
    }
}

pub(crate) fn on_console_switched(
    shared: Shared,
    sessions: &Rc<Sessions>,
    old_console: SessionId,
    new_console: SessionId,
) {
    let mut timers = Vec::new();
    shared.1.update(|h| {
        let (moved, fresh) = h.asks.move_forwarded_timed(old_console, new_console);
        timers = fresh;
        if !moved.is_empty() {
            mark(h, old_console);
            mark(h, new_console);
            for origin in moved {
                mark(h, origin);
            }
        }
    });
    for (tab, line) in timers {
        sessions.after(tab, line, FRESH);
    }
    for id in take_news(shared) {
        sessions.wake(id);
    }
}

pub(crate) fn on_console_unset(shared: Shared, sessions: &Rc<Sessions>, old_console: SessionId) {
    let mut timers = Vec::new();
    shared.1.update(|h| {
        let (returned, fresh) = h.asks.return_forwarded_timed(
            old_console,
            "The workspace console was unset. Your draft was returned.",
        );
        timers = fresh;
        if !returned.is_empty() {
            mark(h, old_console);
            for origin in returned {
                mark(h, origin);
            }
        }
    });
    for (tab, line) in timers {
        sessions.after(tab, line, FRESH);
    }
    for id in take_news(shared) {
        sessions.wake(id);
    }
}

/// Releases the safe cancellation notice lock on `id`, clears the fresh lock
/// for this explicit `⌘J` navigation, and arms a short Enter guard so a held
/// key cannot misfire.
pub(crate) fn unlock_notice(app: &mut Rusterm, id: SessionId) -> bool {
    if !app.asks.notice_locked.remove(&id) {
        return false;
    }
    let now = (app.clock)();
    if let Some(one) = app.asks.of_mut(id) {
        one.fresh = None;
        one.draft.enter_guard_until = Some(now + ENTER_GUARD);
        return true;
    }
    false
}

/// Arms the brief Enter confirmation guard on `id`'s front question after an
/// explicit `⌘J` jump so a stray or held key cannot submit immediately.
pub(crate) fn arm_enter_guard(app: &mut Rusterm, id: SessionId) {
    let now = (app.clock)();
    if let Some(one) = app.asks.of_mut(id) {
        one.draft.enter_guard_until = Some(now + ENTER_GUARD);
    }
}

/// Atomically cleans up or returns every question owned by or displayed on `id`.
pub(crate) fn handle_dead_session(
    app: &mut Rusterm,
    id: SessionId,
    return_reason: &str,
) -> Vec<(SessionId, u64)> {
    // 1. Any forwarded request answered on `id` (origin != id) returns atomically to its origin.
    let (returned, mut timers) = app.asks.return_forwarded_timed(id, return_reason);
    for origin in returned {
        mark(app, origin);
    }

    // 2. Snapshot each answering tab's current front token before removing `origin == id`.
    let mut front_before: HashMap<SessionId, String> = HashMap::new();
    for one in &app.asks.waiting {
        front_before
            .entry(one.answering)
            .or_insert_with(|| one.token.clone());
    }

    // 3. Any request whose origin is `id` ends with `tab_closed`.
    let mut affected = Vec::new();
    let mut affected_shown = HashSet::new();
    let prev = std::mem::take(&mut app.asks.waiting);
    for one in prev {
        if one.origin == id {
            let answering = one.answering;
            let was_shown =
                front_before.get(&answering).map(String::as_str) == Some(one.token.as_str());
            one.send(super::not_answered("tab_closed"));
            if answering != id {
                affected.push(answering);
                if was_shown {
                    app.asks.keep(&one, false);
                    affected_shown.insert(answering);
                }
            }
        } else {
            app.asks.waiting.push(one);
        }
    }
    affected.sort_unstable();
    affected.dedup();
    for tab in affected {
        if affected_shown.contains(&tab) {
            app.asks.notice_locked.insert(tab);
            if app.asks.of(tab).is_some() {
                if let Some(line) = app.asks.freshen(tab) {
                    timers.push((tab, line));
                }
            }
        }
        mark(app, tab);
    }
    app.asks.notices.remove(&id);
    app.asks.went_back.remove(&id);
    app.asks.notice_origin.remove(&id);
    app.asks.notice_locked.remove(&id);
    app.asks.returned.remove(&id);
    app.asks.answered.remove(&id);
    app.asks.outcome.remove(&id);
    app.asks.stopped.remove(&id);
    mark(app, id);
    timers
}

/// Clears `stopped` suppression for `id` when a message reaches the tab.
pub(crate) fn clear_stopped(app: &mut Rusterm, id: SessionId) -> bool {
    let removed = app.asks.stopped.remove(&id).is_some();
    if removed {
        app.asks.news.push(id);
    }
    removed
}

/// Clears `stopped` suppression for `id` once `user_input_seq` advances past
/// the sequence recorded when the user confirmed **Tell it to stop**.
pub(crate) fn check_stopped_input(app: &mut Rusterm, id: SessionId, input_seq: u64) -> bool {
    if app.asks.stopped_before(id, input_seq) {
        return clear_stopped(app, id);
    }
    false
}

/// Sets whether the tab of `id` waits for an answer here. The window has to
/// look at it again for what it shows.
fn mark(app: &mut Rusterm, id: SessionId) {
    let asks = app.asks.of(id).is_some();
    let forwarded_waiting = !asks && app.asks.forwarded_from(id).is_some();
    app.in_owner(id, |app| {
        let Some((ws, at)) = crate::find_session_location(app, id) else {
            return;
        };
        let tab = &mut app.workspaces[ws].sessions[at];
        let before = tab.shown_status();
        tab.asking = asks;
        tab.forwarded_waiting = forwarded_waiting;
        if tab.shown_status() != before {
            let seq = app.next_activity_seq();
            app.moved_up(ws, at, seq);
        }
    });
    app.clear_stale_inspector_pin_overrides();
    app.asks.news.push(id);
}

/// The tabs to look at.
pub(crate) fn take_news(shared: Shared) -> Vec<SessionId> {
    if shared.0.with(|h| h.asks.news.is_empty()) {
        return Vec::new();
    }
    let mut news = Vec::new();
    shared.1.update(|h| news = std::mem::take(&mut h.asks.news));
    news
}

/// Takes the request `ask.user`.
pub(crate) fn take(shared: Shared, envelope: ControlEnvelope) {
    let id = envelope.request.id.clone();
    let reply = envelope.reply.clone();
    // The server said that it is too late.
    if envelope.call.is_gone() {
        return;
    }
    match check(shared, &envelope.request.params) {
        Ok((token, origin, answering, program, questions)) => {
            let count = questions.len();
            // Room for this and for the answer.
            let waits = ControlResponse::ok(id.clone(), json!({ "state": "waiting" }));
            if reply.try_send(waits).is_err() {
                return;
            }
            shared.1.update(|h| {
                h.asks.answered.remove(&answering);
                h.asks.outcome.remove(&answering);
                h.asks.waiting.push(Waiting {
                    token,
                    generation: 1,
                    fresh: None,
                    origin,
                    answering,
                    questions: questions.into(),
                    draft: Draft {
                        picks: vec![BTreeSet::new(); count],
                        own: vec![String::new(); count],
                        ask_back_text: vec![String::new(); count],
                        focus: vec![0; count],
                        ..Draft::default()
                    },
                    since: Instant::now(),
                    program,
                    pending_pointer: RefCell::new(None),
                    presses: RefCell::new(StepPresses::default()),
                    pending_send: None,
                    reply,
                    request: id,
                });
                mark(h, answering);
                if origin != answering {
                    mark(h, origin);
                }
            });
        }
        Err(why) => {
            let _ = reply.try_send(ControlResponse::err(id, why));
        }
    }
}

type Checked = (String, SessionId, SessionId, Program, Vec<Question>);

fn check(shared: Shared, params: &Value) -> Result<Checked, String> {
    let token = params[TOKEN].as_str().ok_or("Invalid question")?.to_owned();
    let caller = &params["_caller"];
    let origin = caller["session_id"]
        .as_u64()
        .ok_or("cannot tell which tab asks: unknown originating session")?;
    let to = super::parse_to(params)?;
    let request = json!({ "questions": params["questions"] });
    let questions = match params[super::HOOK] == true {
        true => super::parse_hook(&request)?,
        false => super::parse(&request)?,
    };
    let (program, answering) = shared.0.with(|h| {
        let profile = h.owner(origin).ok_or("Unknown originating session")?;
        if caller["profile_id"] != h.profiles[profile].profile.id {
            return Err("Caller profile mismatch".to_owned());
        }
        let ws_idx = h.profiles[profile]
            .workspaces
            .iter()
            .position(|w| {
                w.sessions
                    .iter()
                    .any(|tab| tab.live == Some(origin) && tab.exit.is_none())
            })
            .ok_or("Unknown originating session")?;
        let ws = &h.profiles[profile].workspaces[ws_idx];
        let origin_tab: &Session = ws
            .sessions
            .iter()
            .find(|tab| tab.live == Some(origin) && tab.exit.is_none())
            .ok_or("Unknown originating session")?;
        if origin_tab.tty_parent.is_some() {
            return Err("Unknown originating session".to_owned());
        }
        let answering = resolve_ask_target(h, profile, ws_idx, origin, to.as_deref())?;
        Ok((origin_tab.program, answering))
    })?;
    shared.0.with(|h| {
        if h.asks.origin_count(origin) >= OF_A_TAB {
            return Err(format!("{OF_A_TAB} questions of this tab wait already"));
        }
        if h.asks.waiting.len() >= OF_THE_WINDOW {
            return Err(format!(
                "{OF_THE_WINDOW} questions wait in the window already"
            ));
        }
        Ok(())
    })?;
    Ok((token, origin, answering, program, questions))
}

/// Resolves where a question from `origin` in `(profile, ws_idx)` should be
/// shown: automatically to the workspace's live console when `to` is omitted,
/// or strictly validating that an explicit `to` names that same workspace's
/// live console.
fn resolve_ask_target(
    app: &Rusterm,
    profile: usize,
    ws_idx: usize,
    origin: SessionId,
    to: Option<&str>,
) -> Result<SessionId, String> {
    let console = app.resolve_workspace_console(profile, ws_idx);
    let Some(raw_to) = to else {
        return Ok(console.live().unwrap_or(origin));
    };
    let target = raw_to.trim();
    if target.is_empty() {
        return Err("target cannot be empty".to_owned());
    }
    if target == "@all" {
        return Err("cannot forward a question to @all".to_owned());
    }
    let Some(console_id) = console.live() else {
        return match console {
            crate::ConsoleResolution::Ambiguous => Err(
                "multiple tabs named 'console' in this workspace; set a workspace console first"
                    .to_owned(),
            ),
            _ => Err("this workspace has no live console tab".to_owned()),
        };
    };
    let ws = &app.profiles[profile].workspaces[ws_idx];
    let console_tab = ws
        .sessions
        .iter()
        .find(|t| t.live == Some(console_id) && t.exit.is_none())
        .ok_or("this workspace has no live console tab")?;

    // 1. Numeric session IDs never fall through to name matching.
    if let Ok(num) = target.parse::<u64>() {
        if num == console_id {
            return Ok(console_id);
        }
        return Err(format!(
            "target '{target}' is not this workspace's live console tab"
        ));
    }

    // 2. UUID tab IDs never fall through to name matching.
    if let Some(uuid) = crate::tab_id::normalized(target) {
        if uuid == console_tab.tab_id {
            return Ok(console_id);
        }
        return Err(format!(
            "target '{target}' is not this workspace's live console tab"
        ));
    }

    // 3. Shared lookup order across all non-exited tabs in this profile
    // (including `not_started` tabs) BEFORE accepting the designated console.
    // Exact numeric ID and UUID remain usable via checks 1 and 2 above.
    let candidates: Vec<crate::find_tab::Candidate<'_>> = app.profiles[profile]
        .workspaces
        .iter()
        .enumerate()
        .flat_map(|(w_idx, w)| {
            w.sessions
                .iter()
                .enumerate()
                .filter(|(_, t)| t.exit.is_none())
                .map(move |(t_idx, t)| crate::find_tab::Candidate {
                    ws_idx: w_idx,
                    tab_idx: t_idx,
                    session_id: t.live,
                    tab_id: &t.tab_id,
                    workspace: &w.name,
                    session_name: t
                        .session_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty()),
                    folder: t.name(),
                })
        })
        .collect();
    let matched = crate::find_tab::find(
        &candidates,
        target,
        Some(crate::find_tab::CallerWorkspace::Index {
            index: ws_idx,
            name: &ws.name,
        }),
    )
    .map_err(|e| e.to_string())?;
    if matched.ws_idx == ws_idx && matched.session_id == Some(console_id) {
        return Ok(console_id);
    }
    Err(format!(
        "target '{target}' is not this workspace's live console tab"
    ))
}

/// The caller of a question left.
pub(crate) fn left(shared: Shared, sessions: &Rc<Sessions>, params: &Value) {
    let token = params[TOKEN].as_str().unwrap_or_default().to_owned();
    if !shared
        .0
        .with(|h| h.asks.waiting.iter().any(|one| one.token == token))
    {
        return;
    }
    let back = params["back"] == true;
    let mut next = None;
    shared.1.update(|h| {
        let Some(at) = h.asks.waiting.iter().position(|one| one.token == token) else {
            return;
        };
        let shown = h
            .asks
            .of(h.asks.waiting[at].answering)
            .is_some_and(|one| one.token == token);
        let one = h.asks.waiting.remove(at);
        let answering = one.answering;
        let origin = one.origin;
        let origin_live = session_is_live(h, origin);
        let answering_live = session_is_live(h, answering);
        if back && origin != answering {
            if origin_live {
                h.asks.keep_on(origin, &one, true);
            }
            if answering_live {
                h.asks.keep_on(answering, &one, false);
            }
        } else if answering_live {
            h.asks.keep_on(answering, &one, back);
        }
        if answering_live && shown && (h.asks.of(answering).is_some() || origin != answering) {
            h.asks.notice_locked.insert(answering);
            if h.asks.of(answering).is_some() {
                next = h.asks.freshen(answering).map(|line| (answering, line));
            }
        }
        mark(h, answering);
        if origin != answering {
            mark(h, origin);
        }
    });
    if let Some((id, line)) = next {
        sessions.after(id, line, FRESH);
    }
}

/// The control server finished writing an `asked_back` or `stopped` result
/// to the caller's socket (#537). Shows the sent note and records `stopped` for
/// Auto-Ask only when `written` is true; otherwise shows the left notice.
/// When the question moved behind another one while pending, removes only it
/// without touching `notice_locked`, `fresh`, or focus on the front question.
pub(crate) fn sent(shared: Shared, sessions: &Rc<Sessions>, params: &Value) {
    let token = params[TOKEN].as_str().unwrap_or_default().to_owned();
    let written = params["written"] == true;
    let mut done = None;
    let mut next = None;
    shared.1.update(|h| {
        let Some(at) = h
            .asks
            .waiting
            .iter()
            .position(|one| one.token == token && one.pending_send.is_some())
        else {
            return;
        };
        let id = h.asks.waiting[at].answering;
        let was_front = h.asks.of(id).is_some_and(|w| w.token == token);
        let mut one = h.asks.waiting.remove(at);
        let pending = one.pending_send.take().expect("pending_send");
        let origin = one.origin;
        let mut outcome_target = None;
        if was_front {
            if written {
                if pending.outcome == Outcome::Stopped {
                    h.asks.stopped.insert(origin, pending.origin_input_seq);
                }
                h.asks.count += 1;
                let out_seq = h.asks.count;
                h.asks.answered.remove(&id);
                h.asks.outcome.insert(id, (out_seq, pending.outcome));
                h.asks.notice_locked.remove(&id);
                outcome_target = Some((id, out_seq));
            } else {
                h.asks.keep(&one, false);
                if h.asks.of(id).is_some() || origin != id {
                    h.asks.notice_locked.insert(id);
                }
            }
            mark(h, id);
            if origin != id {
                mark(h, origin);
            }
            next = h.asks.freshen(id);
            done = Some((id, pending.key, outcome_target, written, true));
        } else {
            // Moved behind another question while pending: remove only it and
            // place the outcome/notice on `origin` (when distinct) so the
            // unrelated front question, its lock, freshness, and focus stay untouched.
            if written {
                if pending.outcome == Outcome::Stopped {
                    h.asks.stopped.insert(origin, pending.origin_input_seq);
                }
                if origin != id {
                    h.asks.count += 1;
                    let out_seq = h.asks.count;
                    h.asks.outcome.insert(origin, (out_seq, pending.outcome));
                    outcome_target = Some((origin, out_seq));
                    mark(h, origin);
                }
            } else if origin != id {
                h.asks.keep_on(origin, &one, false);
                mark(h, origin);
            } else {
                h.asks.keep(&one, false);
            }
            done = Some((id, pending.key, outcome_target, written, false));
        }
    });
    let Some((id, key, outcome_target, written, was_front)) = done else {
        return;
    };
    for woken in take_news(shared) {
        sessions.wake(woken);
    }
    if was_front {
        if written {
            if let Some(key) = key {
                sessions.focus_after_key(id, key);
            } else {
                sessions.focus(Some(id));
            }
        } else {
            sessions.focus_node("ask-notice");
        }
    }
    if let Some((target, seq)) = outcome_target {
        sessions.after(target, seq, ANSWERED);
    }
    if let Some(line) = next {
        sessions.after(id, line, FRESH);
    }
}

/// What the user does with the question of a terminal.
#[derive(Clone)]
pub(crate) enum Act {
    /// Absorbs a blocked repeat key or same-spot double-click.
    Noop,
    /// Focuses option `n` in the current question and clears the Enter guard.
    FocusOption(usize),
    /// Toggles a multi-choice option or selects a single-choice option without advancing.
    Pick(usize),
    /// Single-choice pick + advance (or focus Answer on a single-question call).
    ChooseAndGo {
        option: usize,
        from_key: bool,
    },
    /// Multi-choice Enter on a focused option: add without duplicating/clearing, then advance.
    AddAndGo {
        option: usize,
    },
    /// The text of the own answer field.
    Own(String),
    /// Enter inside the own-answer field. On single-choice with empty own text,
    /// does nothing instead of submitting or advancing with an existing option pick.
    SubmitOwn,
    /// The Next / Answer / Send answers button.
    Go {
        from_key: bool,
        submit_key: Option<RepeatKey>,
    },
    Back,
    /// ArrowLeft / ArrowRight question switch (-1 or +1), optionally recording
    /// the option index that had keyboard focus before leaving.
    Step {
        delta: isize,
        from_option: Option<usize>,
    },
    /// Jump to question `to` (enters edit mode with backup when on Review).
    At(usize),
    /// Enter review edit mode for question `to`, backing up picks and own answer.
    EditFromReview(usize),
    /// Cancel editing from review and restore the backup.
    CancelEdit,
    Fold(bool),
    StartForwardConfirm,
    CancelForwardConfirm,
    ForwardToConsole {
        seq: u64,
        key: Option<RepeatKey>,
    },
    /// Opens the "Ask the agent first" input view (#537).
    StartAskBack,
    /// Closes the "Ask the agent first" input view, keeping its text (#537).
    CancelAskBack,
    /// Updates the text for the current question's "Ask the agent first" field (#537).
    AskBackText(String),
    /// Sends `asked_back` for the active question (#537).
    SendAskBack {
        seq: u64,
        key: Option<RepeatKey>,
    },
    /// Opens the ✕ **Tell the agent to stop?** confirmation bar (#537).
    StartStopConfirm,
    /// Closes the stop confirmation bar and keeps the question (#537).
    CancelStopConfirm,
    /// Confirms stopping the agent and sends `not_answered` with reason `stopped` (#537).
    ConfirmStop {
        seq: u64,
        key: Option<RepeatKey>,
    },
}

fn begin_edit_from_review(one: &mut Waiting, to: usize) {
    let count = one.questions.len();
    let to = to.min(count.saturating_sub(1));
    one.draft.editing = Some(EditBackup {
        at: to,
        picks: one.draft.picks[to].clone(),
        own: one.draft.own[to].clone(),
    });
    one.draft.at = to;
    one.draft.notice = None;
    one.draft.enter_guard_until = None;
}

fn record_transition_click(one: &mut Waiting, from_key: bool, pointer_control: Option<&str>) {
    if from_key {
        one.clear_pending_pointer();
        one.draft.last_transition_click = None;
    } else if let Some(pos) = one.take_pointer_for(pointer_control) {
        one.draft.last_transition_click = Some((Instant::now(), pos));
    } else {
        one.draft.last_transition_click = None;
    }
}

fn advance_from(one: &mut Waiting, from_key: bool, pointer_control: Option<&str>, now: Instant) {
    let count = one.questions.len();
    let at = one.draft.at;
    record_transition_click(one, from_key, pointer_control);
    one.draft.notice = None;

    if one.draft.editing.is_some() {
        let missed = (0..count).find(|&i| !one.is_answered(i));
        one.draft.editing = None;
        match missed {
            Some(i) => {
                one.draft.at = i;
                one.draft.notice = Some(format!(
                    "Please answer \"{}\" first.",
                    one.questions[i].name
                ));
                one.draft.enter_guard_until = from_key.then(|| now + ENTER_GUARD);
            }
            None => {
                one.draft.at = count;
                one.draft.enter_guard_until = Some(now + ENTER_GUARD);
            }
        }
        return;
    }

    if at + 1 < count {
        one.draft.at = at + 1;
        one.draft.enter_guard_until = from_key.then(|| now + ENTER_GUARD);
        return;
    }

    let missed = (0..count).find(|&i| !one.is_answered(i));
    match missed {
        Some(i) => {
            one.draft.at = i;
            one.draft.notice = Some(format!(
                "Please answer \"{}\" first.",
                one.questions[i].name
            ));
            one.draft.enter_guard_until = from_key.then(|| now + ENTER_GUARD);
        }
        None => {
            one.draft.at = count;
            one.draft.enter_guard_until = Some(now + ENTER_GUARD);
        }
    }
}

pub(crate) struct ActTarget<'a> {
    pub id: SessionId,
    pub token: &'a str,
    pub generation: Option<u64>,
}

/// Does what the panel of the question `token` says. A question that is gone,
/// that has just come to the front, or whose step no longer matches `step`
/// takes nothing. Returns `true` when the action applied (so callers only
/// move focus when something happened).
pub(crate) fn act(
    shared: Shared,
    sessions: &Rc<Sessions>,
    target: ActTarget<'_>,
    step: Option<StepContext>,
    pointer_control: Option<&str>,
    act: Act,
) -> bool {
    let ActTarget {
        id,
        token,
        generation,
    } = target;
    if matches!(act, Act::Noop) {
        return false;
    }
    let mut applied = false;
    let mut sent = None;
    let mut keep_focus_notice = false;
    let mut submitted_key = None;
    let mut next = None;
    let mut forwarded = false;
    let mut forward_timers = Vec::new();
    let origin_input_seq = shared.0.with(|h| {
        h.asks
            .of(id)
            .filter(|one| one.token == token)
            .and_then(|one| sessions.live(one.origin))
            .map_or(0, |live| live.transport().user_input_seq())
    });
    shared.1.update(|h| {
        let live_pair = h
            .asks
            .of(id)
            .filter(|one| one.token == token)
            .is_some_and(|one| session_is_live(h, one.origin) && session_is_live(h, one.answering));
        if !live_pair {
            return;
        }
        let now = (h.clock)();
        let console_dest = h.workspace_console_for_session(id).live();
        let Some(one) = (match generation {
            Some(g) => h.asks.shown_mut_gen(id, token, g, step),
            None => h.asks.shown_mut(id, token, step),
        }) else {
            return;
        };
        if one.pending_send.is_some() {
            return;
        }
        let count = one.questions.len();
        let at = one.draft.at;
        let stop_open = one.draft.confirming_stop;
        let ask_back_open = one.draft.ask_back_open;
        if stop_open
            && !matches!(
                act,
                Act::Fold(_)
                    | Act::CancelStopConfirm
                    | Act::ConfirmStop { .. }
                    | Act::StartStopConfirm
            )
        {
            return;
        }
        if ask_back_open
            && !matches!(
                act,
                Act::Fold(_)
                    | Act::CancelAskBack
                    | Act::AskBackText(_)
                    | Act::SendAskBack { .. }
                    | Act::StartStopConfirm
            )
        {
            return;
        }
        match act {
            Act::Noop => {}
            Act::FocusOption(option) => {
                let Some(question) = one.questions.get(at) else {
                    return;
                };
                if option < question.options.len() {
                    one.clear_pending_pointer();
                    one.draft.focus[at] = option;
                    one.draft.enter_guard_until = None;
                    applied = true;
                }
            }
            Act::Pick(option) => {
                let Some(question) = one.questions.get(at) else {
                    return;
                };
                if option >= question.options.len() {
                    return;
                }
                one.clear_pending_pointer();
                one.draft.focus[at] = option;
                one.draft.enter_guard_until = None;
                one.draft.notice = None;
                let picks = &mut one.draft.picks[at];
                if question.multiple {
                    if !picks.remove(&option) {
                        picks.insert(option);
                    }
                } else {
                    *picks = BTreeSet::from([option]);
                    one.draft.own[at].clear();
                }
                applied = true;
            }
            Act::ChooseAndGo { option, from_key } => {
                if from_key && one.enter_guarded(now) {
                    return;
                }
                let Some(question) = one.questions.get(at) else {
                    return;
                };
                if option >= question.options.len() {
                    return;
                }
                one.draft.focus[at] = option;
                one.draft.picks[at] = BTreeSet::from([option]);
                one.draft.own[at].clear();
                one.draft.notice = None;
                if count == 1 {
                    record_transition_click(one, from_key, pointer_control);
                    // Keep explicit final confirmation on a single-question call
                    // even after a pointer click (focus moves to Answer).
                    one.draft.enter_guard_until = Some(now + ENTER_GUARD);
                } else {
                    advance_from(one, from_key, pointer_control, now);
                }
                applied = true;
            }
            Act::AddAndGo { option } => {
                if one.enter_guarded(now) {
                    return;
                }
                let Some(question) = one.questions.get(at) else {
                    return;
                };
                if option >= question.options.len() {
                    return;
                }
                one.draft.focus[at] = option;
                one.draft.picks[at].insert(option);
                one.draft.notice = None;
                if count == 1 {
                    record_transition_click(one, true, None);
                    one.draft.enter_guard_until = Some(now + ENTER_GUARD);
                } else {
                    advance_from(one, true, None, now);
                }
                applied = true;
            }
            Act::Own(text) => {
                let Some(question) = one.questions.get(at) else {
                    return;
                };
                let text = super::blanks(&text);
                let shown = text.chars().filter(|c| !super::is_refused(*c));
                one.draft.own[at] = shown.take(super::OWN).collect();
                one.draft.notice = None;
                if !one.draft.own[at].trim().is_empty() {
                    // Deliberately typing an own answer clears any prior confirmation guard.
                    one.draft.enter_guard_until = None;
                    if !question.multiple {
                        one.draft.picks[at].clear();
                    }
                }
                applied = true;
            }
            Act::SubmitOwn => {
                if one.enter_guarded(now) {
                    return;
                }
                let Some(question) = one.questions.get(at) else {
                    return;
                };
                if !question.multiple {
                    if one.draft.own[at].trim().is_empty() {
                        return;
                    }
                    one.draft.picks[at].clear();
                    one.draft.notice = None;
                    if count == 1 {
                        if (0..count).all(|i| one.is_answered(i)) {
                            submitted_key = Some(RepeatKey::Enter);
                            sent = Some(finish(h, id));
                            mark(h, id);
                        }
                    } else {
                        advance_from(one, true, None, now);
                    }
                    applied = true;
                } else if count == 1 {
                    if (0..count).all(|i| one.is_answered(i)) {
                        submitted_key = Some(RepeatKey::Enter);
                        sent = Some(finish(h, id));
                        mark(h, id);
                        applied = true;
                    }
                } else if one.is_answered(at) {
                    advance_from(one, true, None, now);
                    applied = true;
                } else {
                    one.draft.notice =
                        Some("Choose at least one option or write your own answer.".to_owned());
                    applied = true;
                }
            }
            Act::Go {
                from_key,
                submit_key,
            } if at == count || count == 1 => {
                if from_key && one.enter_guarded(now) {
                    return;
                }
                if (0..count).all(|i| one.is_answered(i)) {
                    submitted_key = submit_key;
                    sent = Some(finish(h, id));
                    mark(h, id);
                    applied = true;
                } else if at == count {
                    if let Some(missed) = (0..count).find(|&i| !one.is_answered(i)) {
                        record_transition_click(one, from_key, pointer_control);
                        one.draft.at = missed;
                        one.draft.notice = Some(format!(
                            "Please answer \"{}\" first.",
                            one.questions[missed].name
                        ));
                        applied = true;
                    }
                }
            }
            Act::Go { from_key, .. } => {
                if from_key && one.enter_guarded(now) {
                    return;
                }
                if one.is_answered(at) {
                    advance_from(one, from_key, pointer_control, now);
                } else {
                    one.draft.notice =
                        Some("Choose at least one option or write your own answer.".to_owned());
                }
                applied = true;
            }
            Act::Back => {
                record_transition_click(one, pointer_control.is_none(), pointer_control);
                if let Some(backup) = one.draft.editing.take() {
                    one.draft.picks[backup.at] = backup.picks;
                    one.draft.own[backup.at] = backup.own;
                    one.draft.at = count;
                    one.draft.enter_guard_until = Some(now + ENTER_GUARD);
                } else {
                    one.draft.at = at.saturating_sub(1);
                    one.draft.enter_guard_until = None;
                }
                one.draft.notice = None;
                applied = true;
            }
            Act::Step { delta, from_option } => {
                if one.draft.editing.is_some() {
                    return;
                }
                if let Some(opt) = from_option {
                    if let Some(q) = one.questions.get(at) {
                        if opt < q.options.len() {
                            one.draft.focus[at] = opt;
                        }
                    }
                }
                if at < count {
                    let next_at =
                        (at as isize + delta).clamp(0, count.saturating_sub(1) as isize) as usize;
                    if next_at != at {
                        one.clear_pending_pointer();
                        one.draft.last_transition_click = None;
                        one.draft.at = next_at;
                        one.draft.notice = None;
                        one.draft.enter_guard_until = None;
                        applied = true;
                    }
                } else if at == count && delta < 0 {
                    one.clear_pending_pointer();
                    one.draft.last_transition_click = None;
                    one.draft.at = count.saturating_sub(1);
                    one.draft.notice = None;
                    one.draft.enter_guard_until = None;
                    applied = true;
                }
            }
            Act::At(to) => {
                if one.draft.editing.is_some() {
                    return;
                }
                record_transition_click(one, pointer_control.is_none(), pointer_control);
                if at == count {
                    begin_edit_from_review(one, to);
                } else {
                    one.draft.at = to.min(count - 1);
                    one.draft.notice = None;
                    one.draft.enter_guard_until = None;
                }
                applied = true;
            }
            Act::EditFromReview(to) => {
                record_transition_click(one, pointer_control.is_none(), pointer_control);
                begin_edit_from_review(one, to);
                applied = true;
            }
            Act::CancelEdit => {
                record_transition_click(one, pointer_control.is_none(), pointer_control);
                if let Some(backup) = one.draft.editing.take() {
                    one.draft.picks[backup.at] = backup.picks;
                    one.draft.own[backup.at] = backup.own;
                }
                one.draft.at = count;
                one.draft.notice = None;
                one.draft.enter_guard_until = Some(now + ENTER_GUARD);
                applied = true;
            }
            Act::Fold(folded) => {
                one.clear_pending_pointer();
                one.draft.folded = folded;
                applied = true;
            }
            Act::StartForwardConfirm => {
                if !one.is_forwarded() {
                    if let Some(dest) = console_dest {
                        if dest != id {
                            one.draft.confirming_forward = true;
                            one.draft.confirm_forward_seq =
                                one.draft.confirm_forward_seq.saturating_add(1);
                            one.draft.confirming_stop = false;
                            one.draft.confirm_stop_seq =
                                one.draft.confirm_stop_seq.saturating_add(1);
                            one.draft.stop_return_ask_back = false;
                            one.draft.ask_back_open = false;
                            one.draft.ask_back_seq = one.draft.ask_back_seq.saturating_add(1);
                            one.draft.notice = None;
                            applied = true;
                        }
                    } else {
                        one.draft.notice =
                            Some("This workspace has no live console tab.".to_owned());
                        applied = true;
                    }
                }
            }
            Act::CancelForwardConfirm => {
                one.draft.confirming_forward = false;
                one.draft.confirm_forward_seq = one.draft.confirm_forward_seq.saturating_add(1);
                applied = true;
            }
            Act::ForwardToConsole { seq, key } => {
                if !one.can_confirm_forward(seq) {
                    return;
                }
                let Some(dest) = console_dest else {
                    one.draft.confirming_forward = false;
                    one.draft.confirm_forward_seq = one.draft.confirm_forward_seq.saturating_add(1);
                    one.draft.notice = Some("This workspace has no live console tab.".to_owned());
                    applied = true;
                    return;
                };
                if dest == id {
                    one.draft.confirming_forward = false;
                    one.draft.confirm_forward_seq = one.draft.confirm_forward_seq.saturating_add(1);
                    applied = true;
                    return;
                }
                let src_front_before = h.asks.of(id).map(|w| w.token.clone());
                let dest_front_before = h.asks.of(dest).map(|w| w.token.clone());
                if let Some(pos) = h
                    .asks
                    .waiting
                    .iter()
                    .position(|w| w.answering == id && w.token == token)
                {
                    let mut moved = h.asks.waiting.remove(pos);
                    let origin = moved.origin;
                    moved.answering = dest;
                    moved.generation = moved.generation.saturating_add(1);
                    moved.draft.confirming_forward = false;
                    moved.draft.confirm_forward_seq =
                        moved.draft.confirm_forward_seq.saturating_add(1);
                    moved.draft.confirming_stop = false;
                    moved.draft.confirm_stop_seq = moved.draft.confirm_stop_seq.saturating_add(1);
                    moved.draft.stop_return_ask_back = false;
                    moved.draft.ask_back_seq = moved.draft.ask_back_seq.saturating_add(1);
                    moved.clear_pending_pointer();
                    moved.presses.borrow_mut().handles.clear();
                    moved.draft.last_transition_click = None;
                    moved.draft.enter_guard_until = None;
                    h.asks.returned.remove(&origin);
                    h.asks.waiting.push(moved);
                    let dest_front_after = h.asks.of(dest).map(|w| w.token.clone());
                    if dest_front_after.is_some() && dest_front_after != dest_front_before {
                        if let Some(line) = h.asks.freshen(dest) {
                            forward_timers.push((dest, line));
                        }
                    }
                    let src_front_after = h.asks.of(id).map(|w| w.token.clone());
                    if src_front_after.is_some() && src_front_after != src_front_before {
                        if let Some(line) = h.asks.freshen(id) {
                            forward_timers.push((id, line));
                        }
                    }
                    mark(h, id);
                    mark(h, dest);
                    forwarded = true;
                    submitted_key = key;
                    applied = true;
                }
            }
            Act::StartAskBack => {
                if at < count {
                    one.clear_pending_pointer();
                    one.draft.ask_back_open = true;
                    one.draft.ask_back_seq = one.draft.ask_back_seq.saturating_add(1);
                    one.draft.confirming_stop = false;
                    one.draft.confirm_stop_seq = one.draft.confirm_stop_seq.saturating_add(1);
                    one.draft.stop_return_ask_back = false;
                    one.draft.confirming_forward = false;
                    one.draft.confirm_forward_seq = one.draft.confirm_forward_seq.saturating_add(1);
                    one.draft.notice = None;
                    if one.draft.ask_back_text.len() < count {
                        one.draft.ask_back_text.resize(count, String::new());
                    }
                    applied = true;
                }
            }
            Act::CancelAskBack => {
                one.clear_pending_pointer();
                one.draft.ask_back_open = false;
                one.draft.ask_back_seq = one.draft.ask_back_seq.saturating_add(1);
                applied = true;
            }
            Act::AskBackText(text) => {
                if at < count {
                    if one.draft.ask_back_text.len() < count {
                        one.draft.ask_back_text.resize(count, String::new());
                    }
                    let cleaned = super::clean_user_text(&text);
                    if cleaned != one.draft.ask_back_text[at] && !cleaned.trim().is_empty() {
                        // Deliberately typing clears any prior Cmd+J Enter guard.
                        one.draft.enter_guard_until = None;
                    }
                    one.draft.ask_back_text[at] = cleaned;
                    applied = true;
                }
            }
            Act::SendAskBack { seq, key } => {
                if !one.can_send_ask_back(seq) {
                    return;
                }
                if key.is_some() && one.enter_guarded(now) {
                    return;
                }
                let at_pos = h
                    .asks
                    .waiting
                    .iter()
                    .position(|w| w.answering == id && w.token == token);
                if let Some(at_pos) = at_pos {
                    let one = &h.asks.waiting[at_pos];
                    let name = (one.questions.len() > 1).then_some(one.questions[at].name.as_str());
                    let msg = one.ask_back_text_at(at).trim();
                    let queued = one.send_result(super::asked_back(name, msg));
                    if queued {
                        let one = &mut h.asks.waiting[at_pos];
                        one.pending_send = Some(PendingSend {
                            outcome: Outcome::AskedBack,
                            origin_input_seq: 0,
                            key,
                        });
                        one.clear_pending_pointer();
                        applied = true;
                    } else {
                        let one = h.asks.waiting.remove(at_pos);
                        let origin = one.origin;
                        h.asks.keep(&one, false);
                        if h.asks.of(id).is_some() || origin != id {
                            h.asks.notice_locked.insert(id);
                        }
                        keep_focus_notice = true;
                        sent = Some(None);
                        mark(h, id);
                        if origin != id {
                            mark(h, origin);
                        }
                        applied = true;
                    }
                }
            }
            Act::StartStopConfirm => {
                one.clear_pending_pointer();
                if !one.draft.confirming_stop {
                    one.draft.stop_return_ask_back = one.draft.ask_back_open;
                    one.draft.confirming_stop = true;
                    one.draft.confirm_stop_seq = one.draft.confirm_stop_seq.saturating_add(1);
                    one.draft.ask_back_open = false;
                    one.draft.ask_back_seq = one.draft.ask_back_seq.saturating_add(1);
                    one.draft.confirming_forward = false;
                    one.draft.confirm_forward_seq = one.draft.confirm_forward_seq.saturating_add(1);
                }
                applied = true;
            }
            Act::CancelStopConfirm => {
                one.clear_pending_pointer();
                one.draft.confirming_stop = false;
                one.draft.confirm_stop_seq = one.draft.confirm_stop_seq.saturating_add(1);
                if std::mem::take(&mut one.draft.stop_return_ask_back) {
                    one.draft.ask_back_open = true;
                    one.draft.ask_back_seq = one.draft.ask_back_seq.saturating_add(1);
                }
                applied = true;
            }
            Act::ConfirmStop { seq, key } => {
                if !one.can_confirm_stop(seq) {
                    return;
                }
                let at_pos = h
                    .asks
                    .waiting
                    .iter()
                    .position(|w| w.answering == id && w.token == token);
                if let Some(at_pos) = at_pos {
                    let queued = h.asks.waiting[at_pos].send_result(super::stopped());
                    if queued {
                        let one = &mut h.asks.waiting[at_pos];
                        one.pending_send = Some(PendingSend {
                            outcome: Outcome::Stopped,
                            origin_input_seq,
                            key,
                        });
                        one.clear_pending_pointer();
                        applied = true;
                    } else {
                        let one = h.asks.waiting.remove(at_pos);
                        let origin = one.origin;
                        h.asks.keep(&one, false);
                        if h.asks.of(id).is_some() || origin != id {
                            h.asks.notice_locked.insert(id);
                        }
                        keep_focus_notice = true;
                        sent = Some(None);
                        mark(h, id);
                        if origin != id {
                            mark(h, origin);
                        }
                        applied = true;
                    }
                }
            }
        }
        if applied && !keep_focus_notice {
            h.asks.notice_locked.remove(&id);
        }
        if sent.is_some() {
            next = h.asks.freshen(id);
        }
    });
    if forwarded {
        for (tab, line) in forward_timers {
            sessions.after(tab, line, FRESH);
        }
        for woken in take_news(shared) {
            sessions.wake(woken);
        }
        if let Some(key) = submitted_key {
            sessions.focus_after_key(id, key);
        } else {
            sessions.focus(Some(id));
        }
        return applied;
    }
    let Some(answered) = sent else {
        if applied {
            for woken in take_news(shared) {
                sessions.wake(woken);
            }
        }
        return applied;
    };
    for id in take_news(shared) {
        sessions.wake(id);
    }
    if keep_focus_notice {
        sessions.focus_node("ask-notice");
    } else if let Some(key) = submitted_key {
        sessions.focus_after_key(id, key);
    } else {
        sessions.focus(Some(id));
    }
    if let Some(seq) = answered {
        sessions.after(id, seq, ANSWERED);
    }
    if let Some(line) = next {
        sessions.after(id, line, FRESH);
    }
    applied
}

/// Sends the answers of the shown question of `id`, and returns the number of
/// the line that says so.
fn finish(app: &mut Rusterm, id: SessionId) -> Option<u64> {
    let at = app
        .asks
        .waiting
        .iter()
        .position(|one| one.answering == id)?;
    let one = app.asks.waiting.remove(at);
    let origin = one.origin;
    let answers: Vec<_> = (0..one.questions.len())
        .map(|at| {
            let (chosen, own) = one.answer(at);
            json!({ "name": one.questions[at].name, "chosen": chosen, "own": own })
        })
        .collect();
    one.send(json!({ "result": "answered", "answers": answers }));
    let said: Vec<_> = (0..one.questions.len()).map(|at| one.said(at)).collect();
    app.asks.count += 1;
    let seq = app.asks.count;
    // A text of an answer has no line break, so this parts them.
    app.asks.outcome.remove(&id);
    app.asks.answered.insert(id, (seq, said.join("\n")));
    if origin != id {
        mark(app, origin);
    }
    Some(seq)
}

/// The time of the line "Answered: …", of an outcome note, or of a fresh
/// question, is over.
pub(crate) fn time_is_over(shared: Shared, (id, line): (SessionId, u64)) {
    let said = |h: &Rusterm| h.asks.answered.get(&id).is_some_and(|said| said.0 == line);
    let outcome = |h: &Rusterm| h.asks.outcome.get(&id).is_some_and(|out| out.0 == line);
    let fresh = |h: &Rusterm| h.asks.of(id).is_some_and(|one| one.fresh == Some(line));
    if shared.0.with(|h| said(h) || outcome(h) || fresh(h)) {
        shared.1.update(|h| {
            if said(h) {
                h.asks.answered.remove(&id);
            }
            if outcome(h) {
                h.asks.outcome.remove(&id);
            }
            if let Some(one) = h.asks.of_mut(id).filter(|one| one.fresh == Some(line)) {
                one.fresh = None;
            }
        });
    }
}

/// Whether the shown terminal has a question, and the node that ⌘J gives the
/// keyboard to.
pub(crate) fn first_node(app: &Rusterm) -> Option<String> {
    let session = app.current()?.current()?.live?;
    let one = app.asks.of(session)?;
    Some(if one.draft.folded {
        "ask-open".to_owned()
    } else if one.draft.confirming_stop {
        "ask-stop-keep".to_owned()
    } else if one.draft.ask_back_open {
        "ask-back-input".to_owned()
    } else if one.draft.at == one.questions.len() {
        "ask-send".to_owned()
    } else {
        let max_opt = one.questions[one.draft.at].options.len().saturating_sub(1);
        let opt = one
            .draft
            .focus
            .get(one.draft.at)
            .copied()
            .unwrap_or(0)
            .min(max_opt);
        format!("ask-option-{opt}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the panel of a question does comes late, after another question
    /// took its place (review of #474).
    #[test]
    fn only_the_question_that_is_shown_takes_what_its_panel_does() {
        let (reply, _answers) = std::sync::mpsc::sync_channel(1);
        let waiting = |token: &str| Waiting {
            token: token.to_owned(),
            generation: 1,
            fresh: None,
            origin: 7,
            answering: 7,
            questions: Vec::new().into(),
            draft: Draft::default(),
            since: Instant::now(),
            program: Program::Claude,
            pending_pointer: RefCell::new(None),
            presses: RefCell::new(StepPresses::default()),
            pending_send: None,
            reply: reply.clone(),
            request: Value::Null,
        };
        let mut asks = Asks {
            waiting: vec![waiting("a"), waiting("b")],
            ..Asks::default()
        };
        assert!(asks.shown_mut(7, "a", None).is_some());
        assert!(asks.shown_mut(7, "b", None).is_none());
        asks.waiting.remove(0);
        let line = asks.freshen(7);
        assert!(asks.shown_mut(7, "a", None).is_none(), "it is gone");
        assert!(asks.shown_mut(7, "b", None).is_none(), "it has just come");
        assert_eq!(asks.waiting[0].fresh, line);
        asks.waiting[0].fresh = None;
        assert!(asks.shown_mut(7, "b", None).is_some());
        // The one that is gone takes nothing, also when the other one is old.
        assert!(asks.shown_mut(7, "a", None).is_none());
    }

    #[test]
    fn stale_step_action_does_not_modify_current_question() {
        let (reply, _answers) = std::sync::mpsc::sync_channel(1);
        let mut asks = Asks {
            waiting: vec![Waiting {
                token: "a".to_owned(),
                generation: 1,
                fresh: None,
                origin: 7,
                answering: 7,
                questions: Vec::new().into(),
                draft: Draft {
                    at: 1,
                    ..Draft::default()
                },
                since: Instant::now(),
                program: Program::Claude,
                pending_pointer: RefCell::new(None),
                presses: RefCell::new(StepPresses::default()),
                pending_send: None,
                reply,
                request: Value::Null,
            }],
            ..Asks::default()
        };
        let q1 = StepContext {
            at: 0,
            editing: false,
        };
        let q2 = StepContext {
            at: 1,
            editing: false,
        };
        let q2_edit = StepContext {
            at: 1,
            editing: true,
        };
        assert!(asks.shown_mut(7, "a", Some(q1)).is_none());
        assert!(asks.shown_mut(7, "a", Some(q2)).is_some());
        assert!(asks.shown_mut(7, "a", Some(q2_edit)).is_none());
        assert!(asks.shown_mut(7, "old", Some(q2)).is_none());
    }

    fn make_waiting(token: &str, origin: SessionId, answering: SessionId) -> Waiting {
        let (reply, _rx) = std::sync::mpsc::sync_channel(1);
        Waiting {
            token: token.to_owned(),
            generation: 1,
            fresh: None,
            origin,
            answering,
            questions: vec![Question {
                name: "Q".to_owned(),
                text: "Pick?".to_owned(),
                multiple: false,
                options: vec![
                    super::super::Choice {
                        label: "A".to_owned(),
                        description: None,
                        recommended: false,
                    },
                    super::super::Choice {
                        label: "B".to_owned(),
                        description: None,
                        recommended: false,
                    },
                ],
            }]
            .into(),
            draft: Draft {
                at: 0,
                picks: vec![BTreeSet::from([1])],
                own: vec!["draft-note".to_owned()],
                focus: vec![1],
                ..Draft::default()
            },
            since: Instant::now(),
            program: Program::Agy,
            pending_pointer: RefCell::new(None),
            presses: RefCell::new(StepPresses::default()),
            pending_send: None,
            reply,
            request: Value::Null,
        }
    }

    #[test]
    fn centralized_console_queue_accepts_more_than_four_across_origins() {
        let mut asks = Asks::default();
        for n in 0..3 {
            asks.waiting.push(make_waiting(&format!("a-{n}"), 10, 1));
            asks.waiting.push(make_waiting(&format!("b-{n}"), 20, 1));
        }
        assert_eq!(asks.queue_len(1), 6);
        assert_eq!(asks.origin_count(10), 3);
        assert_eq!(asks.origin_count(20), 3);
        assert_eq!(asks.queue_position(1, "a-0"), Some((1, 6)));
        assert_eq!(asks.queue_position(1, "b-0"), Some((2, 6)));
        assert_eq!(asks.next_after(1).map(|w| w.origin), Some(20));
    }

    #[test]
    fn switch_and_unset_move_only_forwarded_requests_and_preserve_drafts() {
        let mut asks = Asks::default();
        // Console 1 has its own local question and two forwarded worker questions.
        asks.waiting.push(make_waiting("local-1", 1, 1));
        asks.waiting.push(make_waiting("fwd-a", 10, 1));
        asks.waiting.push(make_waiting("fwd-b", 20, 1));

        // Switching console from 1 -> 2 moves only fwd-a & fwd-b to 2, preserving drafts and generation bump.
        let moved = asks.move_forwarded(1, 2);
        assert_eq!(moved, vec![10, 20]);
        assert_eq!(asks.queue_len(1), 1);
        assert_eq!(asks.of(1).unwrap().token, "local-1");
        assert_eq!(asks.queue_len(2), 2);
        assert_eq!(asks.of(2).unwrap().token, "fwd-a");
        assert_eq!(asks.of(2).unwrap().draft.own[0], "draft-note");
        assert!(asks.of(2).unwrap().generation > 1);
        assert!(
            asks.shown_mut(2, "fwd-a", None).is_none(),
            "fresh guard armed"
        );

        // Unsetting console 2 returns fwd-a & fwd-b back to their respective origins.
        let returned = asks.return_forwarded(2, "Console unset");
        assert_eq!(returned, vec![10, 20]);
        assert_eq!(asks.queue_len(2), 0);
        assert_eq!(asks.of(10).unwrap().token, "fwd-a");
        assert_eq!(asks.of(10).unwrap().draft.own[0], "draft-note");
        assert_eq!(asks.of(20).unwrap().token, "fwd-b");
        assert_eq!(
            asks.returned.get(&10).map(String::as_str),
            Some("Console unset")
        );
        assert_eq!(
            asks.returned.get(&20).map(String::as_str),
            Some("Console unset")
        );
    }

    #[test]
    fn stale_generation_is_rejected_after_transfer() {
        let mut asks = Asks::default();
        asks.waiting.push(make_waiting("fwd-a", 10, 1));
        let old_gen = asks.of(1).unwrap().generation;
        asks.move_forwarded(1, 2);
        asks.waiting[0].fresh = None;
        assert!(asks.shown_mut_gen(2, "fwd-a", old_gen, None).is_none());
        let new_gen = asks.of(2).unwrap().generation;
        assert!(asks.shown_mut_gen(2, "fwd-a", new_gen, None).is_some());
    }

    fn live_tab(folder: &str, name: Option<&str>, id: SessionId) -> Session {
        let mut s = Session::new(folder, None, Program::Shell, crate::Status::Idle);
        s.session_name = name.map(str::to_owned);
        s.live = Some(id);
        s
    }

    #[test]
    fn auto_console_does_not_guess_from_folder_named_console() {
        let ws = crate::Workspace::new(
            "proj",
            vec![
                live_tab("/tmp/worker", Some("worker"), 1),
                live_tab("/tmp/console", None, 2),
            ],
        );
        let mut app = Rusterm::new(vec![ws]);
        assert_eq!(
            app.resolve_workspace_console(0, 0),
            crate::ConsoleResolution::None
        );

        app.profiles[0].workspaces[0].sessions[1].session_name = Some("console".to_owned());
        assert_eq!(
            app.resolve_workspace_console(0, 0),
            crate::ConsoleResolution::Live(2)
        );
    }

    #[test]
    fn explicit_to_rejects_ambiguous_name_even_when_console_designated() {
        let mut ws = crate::Workspace::new(
            "proj",
            vec![
                live_tab("/tmp/w", Some("worker"), 1),
                live_tab("/tmp/c1", Some("console"), 2),
                live_tab("/tmp/c2", Some("console"), 3),
            ],
        );
        let console_uuid = ws.sessions[1].tab_id.clone();
        ws.console_tab_id = Some(console_uuid.clone());
        let app = Rusterm::new(vec![ws]);

        let err = resolve_ask_target(&app, 0, 0, 1, Some("console")).unwrap_err();
        assert!(err.contains("ambiguous_target"), "{err}");
        assert_eq!(resolve_ask_target(&app, 0, 0, 1, Some("2")), Ok(2));
        assert_eq!(
            resolve_ask_target(&app, 0, 0, 1, Some(&console_uuid)),
            Ok(2)
        );
    }

    #[test]
    fn explicit_to_numeric_and_uuid_are_not_shadowed_by_console_name() {
        let other_uuid = crate::tab_id::new();
        let mut ws = crate::Workspace::new(
            "proj",
            vec![
                live_tab("/tmp/w", Some("worker"), 1),
                live_tab("/tmp/c", Some("999"), 2),
            ],
        );
        ws.console_tab_id = Some(ws.sessions[1].tab_id.clone());
        let mut app = Rusterm::new(vec![ws]);

        let err = resolve_ask_target(&app, 0, 0, 1, Some("999")).unwrap_err();
        assert!(!err.contains("ambiguous"), "{err}");

        app.profiles[0].workspaces[0].sessions[1].session_name = Some(other_uuid.clone());
        let err_uuid = resolve_ask_target(&app, 0, 0, 1, Some(&other_uuid)).unwrap_err();
        assert!(!err_uuid.contains("ambiguous"), "{err_uuid}");
    }

    #[test]
    fn switch_and_unset_freshen_source_when_front_changes() {
        let mut asks = Asks::default();
        // Old console 1 displays fwd-a with local-1 queued behind it.
        asks.waiting.push(make_waiting("fwd-a", 10, 1));
        asks.waiting.push(make_waiting("local-1", 1, 1));
        let (moved, timers) = asks.move_forwarded_timed(1, 2);
        assert_eq!(moved, vec![10]);
        assert!(
            asks.of(1).unwrap().fresh.is_some(),
            "old console newly exposed local front must be guarded by FRESH"
        );
        assert!(
            timers.iter().any(|(tab, _)| *tab == 1),
            "move_forwarded_timed must return a FRESH timer for old console 1: {timers:?}"
        );

        // Old console 2 displays fwd-b with local-2 queued behind it.
        asks.waiting.push(make_waiting("fwd-b", 20, 2));
        asks.waiting.push(make_waiting("local-2", 2, 2));
        let (returned, timers) = asks.return_forwarded_timed(2, "unset");
        assert!(returned.contains(&20));
        assert!(
            asks.of(2).unwrap().fresh.is_some(),
            "unset console newly exposed local front must be guarded by FRESH"
        );
        assert!(
            timers.iter().any(|(tab, _)| *tab == 2),
            "return_forwarded_timed must return a FRESH timer for old console 2: {timers:?}"
        );
    }

    #[test]
    fn stale_forward_confirm_after_esc_is_rejected() {
        let mut w = make_waiting("local-q", 10, 10);
        // Opening confirmation bumps confirm_forward_seq.
        w.draft.confirming_forward = true;
        w.draft.confirm_forward_seq = 1;
        assert!(w.can_confirm_forward(1));

        // Esc closes confirmation and bumps confirm_forward_seq.
        w.draft.confirming_forward = false;
        w.draft.confirm_forward_seq = 2;
        assert!(!w.can_confirm_forward(1));
        assert!(!w.can_confirm_forward(2));

        // Re-opening confirmation bumps seq again; stale seq 1 stays rejected.
        w.draft.confirming_forward = true;
        w.draft.confirm_forward_seq = 3;
        assert!(!w.can_confirm_forward(1));
        assert!(w.can_confirm_forward(3));
    }

    #[test]
    fn origin_reporting_waiting_is_not_double_counted_while_forwarded() {
        let mut console = live_tab("/tmp/c", Some("console"), 1);
        let mut worker = live_tab("/tmp/w", Some("worker"), 2);
        worker.status = crate::Status::Waiting;
        console.status = crate::Status::Idle;
        let ws = crate::Workspace::new("proj", vec![console, worker]);
        let mut app = Rusterm::new(vec![ws]);
        app.asks.waiting.push(make_waiting("fwd-1", 2, 1));
        mark(&mut app, 2);
        mark(&mut app, 1);

        assert_eq!(app.workspaces[0].count(crate::Status::Waiting), 1);
        assert_eq!(
            app.workspaces[0].sessions[1].shown_status(),
            crate::Status::Running
        );
        assert_eq!(
            app.workspaces[0].sessions[0].shown_status(),
            crate::Status::Waiting
        );
        // Select worker first, then Cmd+J must move to console (not stay on worker).
        app.workspaces[0].selected = 1;
        app.select_next_waiting();
        assert_eq!(app.workspaces[0].selected, 0);
    }

    #[test]
    fn explicit_to_rejects_collision_with_not_started_same_name_tab_while_id_and_auto_work() {
        let console = live_tab("/tmp/c", Some("console"), 2);
        let console_uuid = console.tab_id.clone();
        let mut not_started = Session::new("/tmp/c2", None, Program::Shell, crate::Status::Idle);
        not_started.session_name = Some("console".to_owned());
        not_started.live = None;
        not_started.exit = None;
        let ws = crate::Workspace::new(
            "proj",
            vec![live_tab("/tmp/w", Some("worker"), 1), console, not_started],
        );
        let app = Rusterm::new(vec![ws]);

        // Auto-default counts only unique live console.
        assert_eq!(
            app.resolve_workspace_console(0, 0),
            crate::ConsoleResolution::Live(2)
        );
        assert_eq!(resolve_ask_target(&app, 0, 0, 1, None), Ok(2));

        // Explicit --to "console" collides with not_started same-name tab -> ambiguous_target.
        let err = resolve_ask_target(&app, 0, 0, 1, Some("console")).unwrap_err();
        assert!(err.contains("ambiguous_target"), "{err}");

        // Exact numeric ID and UUID still work unambiguously.
        assert_eq!(resolve_ask_target(&app, 0, 0, 1, Some("2")), Ok(2));
        assert_eq!(
            resolve_ask_target(&app, 0, 0, 1, Some(&console_uuid)),
            Ok(2)
        );
    }

    #[test]
    fn handle_dead_session_clears_own_transient_state_and_daemon_panels_while_preserving_other_origins(
    ) {
        let ws = crate::Workspace::new(
            "proj",
            vec![
                live_tab("/tmp/c", Some("console"), 1),
                live_tab("/tmp/a", Some("worker-a"), 2),
                live_tab("/tmp/b", Some("worker-b"), 3),
            ],
        );
        let mut app = Rusterm::new(vec![ws]);
        app.asks
            .notices
            .insert(1, vec!["console stale notice".to_owned()]);
        app.asks.went_back.insert(1);
        app.asks
            .notice_origin
            .insert(1, NoticeOrigin::Forwarded(Some(2)));
        app.asks.notice_locked.insert(1);
        app.asks
            .returned
            .insert(1, "console stale return".to_owned());
        app.asks.answered.insert(1, (1, "old answer".to_owned()));
        app.asks.waiting.push(make_waiting("fwd-a", 2, 1));
        app.asks
            .notices
            .insert(3, vec!["worker-b notice".to_owned()]);
        app.asks.notice_locked.insert(3);

        let _ = handle_dead_session(
            &mut app,
            1,
            "The workspace console closed. Your draft was returned.",
        );

        assert!(!app.asks.notices.contains_key(&1));
        assert!(!app.asks.went_back.contains(&1));
        assert!(!app.asks.notice_origin.contains_key(&1));
        assert!(!app.asks.notice_locked.contains(&1));
        assert!(!app.asks.returned.contains_key(&1));
        assert!(!app.asks.answered.contains_key(&1));
        assert!(!app.asks.panels().contains(&1));

        assert!(app.asks.of(2).is_some());
        assert!(app.asks.returned.contains_key(&2));
        assert!(app.asks.panels().contains(&2));
        assert!(app.asks.notices.contains_key(&3));
        assert!(app.asks.notice_locked.contains(&3));
        assert!(app.asks.panels().contains(&3));

        // A dead tab present only in transient notice maps (no waiting questions)
        // must still be reported by `orphans`.
        let ws2 = crate::Workspace::new("proj", vec![live_tab("/tmp/a", Some("worker-a"), 2)]);
        let mut notice_only = Rusterm::new(vec![ws2]);
        notice_only
            .asks
            .notices
            .insert(99, vec!["dead notice".to_owned()]);
        notice_only.asks.notice_locked.insert(99);
        assert!(
            orphans(&notice_only).contains(&99),
            "orphans must include dead tabs with transient notices: {:?}",
            orphans(&notice_only)
        );
    }

    fn make_waiting_rx(
        token: &str,
        origin: SessionId,
        answering: SessionId,
    ) -> (Waiting, std::sync::mpsc::Receiver<ControlResponse>) {
        let (reply, rx) = std::sync::mpsc::sync_channel(2);
        let w = Waiting {
            token: token.to_owned(),
            generation: 1,
            fresh: None,
            origin,
            answering,
            questions: vec![Question {
                name: "Q".to_owned(),
                text: "Pick?".to_owned(),
                multiple: false,
                options: vec![
                    super::super::Choice {
                        label: "A".to_owned(),
                        description: None,
                        recommended: false,
                    },
                    super::super::Choice {
                        label: "B".to_owned(),
                        description: None,
                        recommended: false,
                    },
                ],
            }]
            .into(),
            draft: Draft {
                at: 0,
                picks: vec![BTreeSet::from([0])],
                own: vec!["draft-note".to_owned()],
                focus: vec![0],
                ..Draft::default()
            },
            since: Instant::now(),
            program: Program::Agy,
            pending_pointer: RefCell::new(None),
            presses: RefCell::new(StepPresses::default()),
            pending_send: None,
            reply,
            request: Value::Null,
        };
        (w, rx)
    }

    fn open_ask_harness(
        rusterm: Rusterm,
    ) -> (weave_desktop::testing::Harness, Shared, Rc<Sessions>) {
        use std::sync::Arc;
        use surface_platform::Clipboard;
        use weave_desktop::WeaveApp;
        use weave_reactive::signal;
        type KeptState = Rc<RefCell<Option<(Shared, Rc<Sessions>)>>>;
        let kept: KeptState = Rc::default();
        let out = Rc::clone(&kept);
        let mut harness = weave_desktop::testing::Harness::open(1200., 800., move |wake| {
            WeaveApp::new(
                move || wake.wake(),
                move |cx| {
                    let (woken, _) = cx.channel();
                    let (answered, _) = cx.channel();
                    let (telemetry_tx, _) = cx.channel();
                    let (sys_tx, _) = cx.channel();
                    let sessions = Rc::new(Sessions::new(
                        || Err("no shell".to_owned()),
                        Clipboard::memory(),
                        woken,
                        answered,
                        telemetry_tx,
                        sys_tx,
                        Arc::new(|_, _| {}),
                    ));
                    let state = signal(rusterm);
                    *out.borrow_mut() = Some((state, Rc::clone(&sessions)));
                    crate::view_of(cx, state, Some(sessions), None)
                },
            )
        });
        harness.draw();
        let (state, sessions) = kept.borrow_mut().take().expect("harness state");
        (harness, state, sessions)
    }

    #[test]
    fn stale_confirm_and_submit_fail_when_origin_or_answering_is_invalid_before_orphan_cleanup() {
        // Case 1: Group close before orphan cleanup blocks stale submit.
        {
            let mut ws0 = crate::Workspace::new(
                "proj",
                vec![
                    live_tab("/tmp/c", Some("console"), 1),
                    live_tab("/tmp/w", Some("worker"), 2),
                ],
            );
            ws0.console_tab_id = Some(ws0.sessions[0].tab_id.clone());
            let ws1 = crate::Workspace::new("other", vec![live_tab("/tmp/o", Some("other"), 3)]);
            let mut app = Rusterm::new(vec![ws0, ws1]);
            let (w, rx) = make_waiting_rx("q-group-submit", 2, 1);
            app.asks.waiting.push(w);
            let (_harness, state, sessions) = open_ask_harness(app);

            state.1.update(|h| {
                h.close_workspace(0);
            });
            assert!(
                !act(
                    state,
                    &sessions,
                    ActTarget {
                        id: 1,
                        token: "q-group-submit",
                        generation: Some(1),
                    },
                    None,
                    None,
                    Act::Go {
                        from_key: false,
                        submit_key: None,
                    },
                ),
                "stale Go after group close must fail"
            );
            assert!(
                !act(
                    state,
                    &sessions,
                    ActTarget {
                        id: 1,
                        token: "q-group-submit",
                        generation: Some(1),
                    },
                    None,
                    None,
                    Act::SubmitOwn,
                ),
                "stale SubmitOwn after group close must fail"
            );
            assert!(rx.try_recv().is_err(), "no answer may be sent");
            state.0.with(|h| {
                assert!(h.asks.answered.is_empty());
                assert_eq!(h.asks.waiting.len(), 1);
            });
        }

        // Case 2: Group close before orphan cleanup blocks stale forward confirm.
        {
            let mut ws0 = crate::Workspace::new(
                "proj",
                vec![
                    live_tab("/tmp/c", Some("console"), 1),
                    live_tab("/tmp/w", Some("worker"), 2),
                ],
            );
            ws0.console_tab_id = Some(ws0.sessions[0].tab_id.clone());
            let ws1 = crate::Workspace::new("other", vec![live_tab("/tmp/o", Some("other"), 3)]);
            let mut app = Rusterm::new(vec![ws0, ws1]);
            let (mut w, _rx) = make_waiting_rx("q-group-fwd", 2, 2);
            w.draft.confirming_forward = true;
            w.draft.confirm_forward_seq = 1;
            app.asks.waiting.push(w);
            let (_harness, state, sessions) = open_ask_harness(app);

            state.1.update(|h| {
                h.close_workspace(0);
            });
            assert!(
                !act(
                    state,
                    &sessions,
                    ActTarget {
                        id: 2,
                        token: "q-group-fwd",
                        generation: Some(1),
                    },
                    None,
                    None,
                    Act::ForwardToConsole { seq: 1, key: None },
                ),
                "stale ForwardToConsole after group close must fail"
            );
            state.0.with(|h| {
                let q = h.asks.of(2).expect("still waiting before cleanup");
                assert_eq!(q.answering, 2);
                assert!(q.draft.confirming_forward);
                assert!(q.draft.notice.is_none());
            });
        }

        // Case 3: Origin process exit before orphan cleanup blocks stale submit
        // on live console and stale forward confirm on exited worker.
        {
            let mut ws0 = crate::Workspace::new(
                "proj",
                vec![
                    live_tab("/tmp/c", Some("console"), 1),
                    live_tab("/tmp/w", Some("worker"), 2),
                ],
            );
            ws0.console_tab_id = Some(ws0.sessions[0].tab_id.clone());
            ws0.sessions[1].exit = Some(crate::terminal::ExitStatus::Code(0));
            let mut app = Rusterm::new(vec![ws0]);
            let (w, rx) = make_waiting_rx("q-origin-exit", 2, 1);
            app.asks.waiting.push(w);
            let (_harness, state, sessions) = open_ask_harness(app);

            assert!(!act(
                state,
                &sessions,
                ActTarget {
                    id: 1,
                    token: "q-origin-exit",
                    generation: Some(1),
                },
                None,
                None,
                Act::Go {
                    from_key: false,
                    submit_key: None,
                },
            ));
            assert!(!act(
                state,
                &sessions,
                ActTarget {
                    id: 1,
                    token: "q-origin-exit",
                    generation: Some(1),
                },
                None,
                None,
                Act::SubmitOwn,
            ));
            assert!(rx.try_recv().is_err());
            state.1.update(|h| {
                let _ = handle_dead_session(h, 2, "closed");
            });
            let resp = rx.try_recv().expect("tab_closed after cleanup");
            assert_eq!(
                resp.result.as_ref().expect("ok"),
                &super::super::not_answered("tab_closed")
            );
        }
        {
            let mut ws0 = crate::Workspace::new(
                "proj",
                vec![
                    live_tab("/tmp/c", Some("console"), 1),
                    live_tab("/tmp/w", Some("worker"), 2),
                ],
            );
            ws0.console_tab_id = Some(ws0.sessions[0].tab_id.clone());
            ws0.sessions[1].exit = Some(crate::terminal::ExitStatus::Code(0));
            let mut app = Rusterm::new(vec![ws0]);
            let (mut w, _rx) = make_waiting_rx("q-origin-exit-fwd", 2, 2);
            w.draft.confirming_forward = true;
            w.draft.confirm_forward_seq = 1;
            app.asks.waiting.push(w);
            let (_harness, state, sessions) = open_ask_harness(app);

            assert!(!act(
                state,
                &sessions,
                ActTarget {
                    id: 2,
                    token: "q-origin-exit-fwd",
                    generation: Some(1),
                },
                None,
                None,
                Act::ForwardToConsole { seq: 1, key: None },
            ));
            state.0.with(|h| {
                assert!(h.asks.of(1).is_none(), "must not forward exited origin");
                assert_eq!(h.asks.of(2).expect("still on origin").answering, 2);
            });
        }

        // Case 4: Answering console process exit before orphan cleanup blocks stale submit.
        {
            let mut ws0 = crate::Workspace::new(
                "proj",
                vec![
                    live_tab("/tmp/c", Some("console"), 1),
                    live_tab("/tmp/w", Some("worker"), 2),
                ],
            );
            ws0.console_tab_id = Some(ws0.sessions[0].tab_id.clone());
            ws0.sessions[0].exit = Some(crate::terminal::ExitStatus::Code(0));
            let mut app = Rusterm::new(vec![ws0]);
            let (w, rx) = make_waiting_rx("q-console-exit", 2, 1);
            app.asks.waiting.push(w);
            let (_harness, state, sessions) = open_ask_harness(app);

            assert!(!act(
                state,
                &sessions,
                ActTarget {
                    id: 1,
                    token: "q-console-exit",
                    generation: Some(1),
                },
                None,
                None,
                Act::Go {
                    from_key: false,
                    submit_key: None,
                },
            ));
            assert!(!act(
                state,
                &sessions,
                ActTarget {
                    id: 1,
                    token: "q-console-exit",
                    generation: Some(1),
                },
                None,
                None,
                Act::SubmitOwn,
            ));
            assert!(rx.try_recv().is_err());
            state.1.update(|h| {
                let _ = handle_dead_session(h, 1, "returned");
            });
            assert!(rx.try_recv().is_err(), "question must return, not close");
            state.0.with(|h| {
                let returned = h.asks.of(2).expect("returned to live worker");
                assert_eq!(returned.answering, 2);
                assert_eq!(returned.draft.own[0], "draft-note");
            });
        }
    }

    #[test]
    fn origin_independent_permission_or_auth_wait_stays_waiting_while_plain_wait_dedupes() {
        let console = live_tab("/tmp/c", Some("console"), 1);
        let mut worker_perm = live_tab("/tmp/p", Some("worker-perm"), 2);
        worker_perm.status = crate::Status::Waiting;
        worker_perm.block_kind = Some(crate::terminal::BlockKind::Permission);
        let mut worker_auth = live_tab("/tmp/a", Some("worker-auth"), 3);
        worker_auth.status = crate::Status::Waiting;
        worker_auth.block_kind = Some(crate::terminal::BlockKind::Auth);
        let mut worker_q = live_tab("/tmp/q", Some("worker-q"), 4);
        worker_q.status = crate::Status::Waiting;
        worker_q.block_kind = Some(crate::terminal::BlockKind::Question);
        let mut worker_plain = live_tab("/tmp/n", Some("worker-plain"), 5);
        worker_plain.status = crate::Status::Waiting;
        worker_plain.block_kind = None;
        let ws = crate::Workspace::new(
            "proj",
            vec![console, worker_perm, worker_auth, worker_q, worker_plain],
        );
        let mut app = Rusterm::new(vec![ws]);
        for origin in [2, 3, 4, 5] {
            app.asks
                .waiting
                .push(make_waiting(&format!("fwd-{origin}"), origin, 1));
        }
        for id in [1, 2, 3, 4, 5] {
            mark(&mut app, id);
        }

        assert_eq!(
            app.workspaces[0].sessions[0].shown_status(),
            crate::Status::Waiting
        );
        assert_eq!(
            app.workspaces[0].sessions[1].shown_status(),
            crate::Status::Waiting
        );
        assert_eq!(
            app.workspaces[0].sessions[2].shown_status(),
            crate::Status::Waiting
        );
        assert_eq!(
            app.workspaces[0].sessions[3].shown_status(),
            crate::Status::Running
        );
        assert_eq!(
            app.workspaces[0].sessions[4].shown_status(),
            crate::Status::Running
        );
        assert_eq!(app.workspaces[0].count(crate::Status::Waiting), 3);
        assert_eq!(
            crate::view::state_of(&app.workspaces[0].sessions[1], None).2,
            "Waiting for permission"
        );
        assert_eq!(
            crate::view::state_of(&app.workspaces[0].sessions[2], None).2,
            "Waiting for sign-in"
        );
        assert_eq!(
            crate::view::state_of(&app.workspaces[0].sessions[4], None).2,
            "Waiting in console"
        );

        app.workspaces[0].selected = 4;
        app.select_next_waiting();
        assert_eq!(app.workspaces[0].selected, 0);
        app.select_next_waiting();
        assert_eq!(app.workspaces[0].selected, 1);
        app.select_next_waiting();
        assert_eq!(app.workspaces[0].selected, 2);
        app.select_next_waiting();
        assert_eq!(app.workspaces[0].selected, 0);
    }

    #[test]
    fn returned_question_fresh_timer_blocks_until_matching_time_is_over_then_answers_once() {
        assert_eq!(FRESH, Duration::from_millis(500));

        let ws = crate::Workspace::new(
            "proj",
            vec![
                live_tab("/tmp/c", Some("console"), 1),
                live_tab("/tmp/w", Some("worker"), 2),
            ],
        );
        let mut app = Rusterm::new(vec![ws]);
        let (w, rx) = make_waiting_rx("q-ret-timer", 2, 1);
        app.asks.waiting.push(w);
        let (_harness, state, sessions) = open_ask_harness(app);

        let mut timers = Vec::new();
        state.1.update(|h| {
            let closed = h.close_session(0).expect("remove synthetic console tab");
            assert_eq!(closed.live, Some(1));
            assert!(
                !session_is_live(h, 1),
                "synthetic console must no longer be live"
            );
            assert!(session_is_live(h, 2), "synthetic worker must remain live");
            timers = handle_dead_session(
                h,
                1,
                "The workspace console closed. Your draft was returned.",
            );
        });
        let line = timers
            .iter()
            .find_map(|&(tab, line)| (tab == 2).then_some(line))
            .expect("handle_dead_session must schedule FRESH timer for origin 2");
        let new_gen = state.0.with(|h| {
            assert!(
                !h.asks.panels().contains(&1),
                "closed console must be cleared"
            );
            let returned = h.asks.of(2).expect("returned to origin 2");
            assert_eq!(returned.answering, 2);
            assert_eq!(returned.fresh, Some(line));
            assert_eq!(returned.draft.own[0], "draft-note");
            returned.generation
        });

        let target = ActTarget {
            id: 2,
            token: "q-ret-timer",
            generation: Some(new_gen),
        };
        let submit = || Act::Go {
            from_key: false,
            submit_key: None,
        };

        // 1. Before timer fires: cannot answer, nothing sent.
        assert!(
            !act(
                state,
                &sessions,
                ActTarget { ..target },
                None,
                None,
                submit()
            ),
            "returned question must stay blocked while FRESH timer is active"
        );
        assert!(
            rx.try_recv().is_err(),
            "no answer may be sent while guarded"
        );

        // 2. Wrong timer line or wrong session ID must not clear the guard.
        time_is_over(state, (2, line.wrapping_add(1)));
        time_is_over(state, (1, line));
        state.0.with(|h| {
            assert_eq!(h.asks.of(2).expect("still waiting").fresh, Some(line));
        });
        assert!(
            !act(
                state,
                &sessions,
                ActTarget { ..target },
                None,
                None,
                submit()
            ),
            "mismatched timer must not unlock returned question"
        );
        assert!(rx.try_recv().is_err());

        // 3. Matching timer unlocks and answers exact once.
        time_is_over(state, (2, line));
        state.0.with(|h| {
            assert!(h.asks.of(2).expect("still waiting").fresh.is_none());
        });
        assert!(
            act(
                state,
                &sessions,
                ActTarget { ..target },
                None,
                None,
                submit()
            ),
            "matching time_is_over must unlock returned question"
        );
        let resp = rx.try_recv().expect("single answered reply");
        assert_eq!(
            resp.result.as_ref().expect("ok"),
            &json!({
                "result": "answered",
                "answers": [{ "name": "Q", "chosen": ["A"], "own": "draft-note" }]
            })
        );
        assert!(
            !act(state, &sessions, target, None, None, submit()),
            "second submit must be rejected"
        );
        assert!(
            rx.try_recv().is_err(),
            "caller must receive reply only once"
        );
    }

    fn open_panel_harness(
        rusterm: Rusterm,
        shown_tab: SessionId,
    ) -> (weave_desktop::testing::Harness, Shared, Rc<Sessions>) {
        use std::sync::Arc;
        use surface::{Length, Node, Role, Style};
        use surface_app::View;
        use surface_platform::Clipboard;
        use weave_desktop::WeaveApp;
        use weave_reactive::signal;
        type KeptState = Rc<RefCell<Option<(Shared, Rc<Sessions>)>>>;
        let kept: KeptState = Rc::default();
        let out = Rc::clone(&kept);
        let mut harness = weave_desktop::testing::Harness::open(1200., 800., move |wake| {
            WeaveApp::new(
                move || wake.wake(),
                move |cx| {
                    let (woken, _) = cx.channel();
                    let (answered, _) = cx.channel();
                    let (telemetry_tx, _) = cx.channel();
                    let (sys_tx, _) = cx.channel();
                    let sessions = Rc::new(Sessions::new(
                        || Err("no shell".to_owned()),
                        Clipboard::memory(),
                        woken,
                        answered,
                        telemetry_tx,
                        sys_tx,
                        Arc::new(|_, _| {}),
                    ));
                    let state = signal(rusterm);
                    let ui = Some(Rc::clone(&sessions));
                    *out.borrow_mut() = Some((state, sessions));
                    move || {
                        let children = state.0.with(|app| {
                            app.profiles
                                .iter()
                                .flat_map(|p| &p.workspaces)
                                .flat_map(|w| &w.sessions)
                                .find(|s| s.live == Some(shown_tab))
                                .and_then(|session| {
                                    crate::ask::panel::view(app, session, state, &ui)
                                })
                                .unwrap_or_default()
                        });
                        View::new(
                            Node::new(Role::Group, "ask-panel-test-root").styled(
                                Style::column()
                                    .width(Length::Px(1200.))
                                    .height(Length::Px(800.)),
                            ),
                        )
                        .children(children)
                    }
                },
            )
        });
        harness.draw();
        let (state, sessions) = kept.borrow_mut().take().expect("harness state");
        (harness, state, sessions)
    }

    #[test]
    fn returned_question_ui_blocks_dom_activate_until_matching_time_is_over_then_answers_once() {
        assert_eq!(FRESH, Duration::from_millis(500));

        let mut ws = crate::Workspace::new(
            "proj",
            vec![
                live_tab("/tmp/c", Some("console"), 1),
                live_tab("/tmp/w", Some("worker"), 2),
            ],
        );
        ws.selected = 1;
        let mut app = Rusterm::new(vec![ws]);
        let (w, rx) = make_waiting_rx("q-ret-ui", 2, 1);
        app.asks.waiting.push(w);
        let (mut harness, state, _sessions) = open_panel_harness(app, 2);
        assert!(
            harness.runtime().dom().by_id("ask-forwarded").is_some(),
            "forwarded strip must be rendered initially"
        );
        assert!(
            harness.runtime().dom().by_id("ask-returned").is_none(),
            "return banner must not be rendered before console closes"
        );

        let mut timers = Vec::new();
        state.1.update(|h| {
            let closed = h.close_session(0).expect("remove synthetic console tab");
            assert_eq!(closed.live, Some(1));
            assert!(
                !session_is_live(h, 1),
                "synthetic console must no longer be live"
            );
            assert!(session_is_live(h, 2), "synthetic worker must remain live");
            timers = handle_dead_session(
                h,
                1,
                "The workspace console closed. Your draft was returned.",
            );
        });
        let line = timers
            .iter()
            .find_map(|&(tab, line)| (tab == 2).then_some(line))
            .expect("handle_dead_session must schedule FRESH timer for origin 2");
        state.0.with(|h| {
            assert!(
                !h.asks.panels().contains(&1),
                "closed console must be cleared"
            );
            assert!(
                h.asks.returned.contains_key(&2),
                "return notice must be recorded for origin 2"
            );
            let returned = h.asks.of(2).expect("returned to origin 2");
            assert_eq!(returned.answering, 2);
            assert_eq!(returned.fresh, Some(line));
            assert_eq!(returned.draft.picks[0], BTreeSet::from([0]));
            assert_eq!(returned.draft.own[0], "draft-note");
        });

        harness
            .runtime_mut()
            .wake()
            .expect("rebuild after state change");
        harness.draw();
        assert!(
            harness.runtime().dom().by_id("ask-forwarded").is_none(),
            "forwarded strip must be cleared after question returns"
        );
        assert!(
            harness.runtime().dom().by_id("ask-returned").is_some(),
            "return banner must be rendered (nodes: {})",
            harness.runtime().snapshot().dom.nodes.len()
        );
        assert!(
            harness.runtime().dom().by_id("ask-panel").is_some(),
            "returned panel must be rendered"
        );
        assert!(
            harness.runtime().dom().by_id("ask-option-1").is_some(),
            "ask-option-1 node must exist while FRESH guard is active"
        );
        assert!(
            harness.runtime().dom().by_id("ask-own").is_some(),
            "ask-own node must exist while FRESH guard is active"
        );
        assert!(
            harness.runtime().dom().by_id("ask-send").is_some(),
            "ask-send node must exist while FRESH guard is active"
        );

        // 1. Before timer fires: DOM activate on ask-send is rejected and sends no reply.
        assert!(
            harness.runtime_mut().activate("ask-send").is_err(),
            "DOM activate on ask-send must be rejected while FRESH timer is active"
        );
        assert!(rx.try_recv().is_err(), "no reply may be sent while guarded");

        // 2. Wrong timer line or wrong session ID does not unlock the DOM panel.
        time_is_over(state, (2, line.wrapping_add(1)));
        time_is_over(state, (1, line));
        harness
            .runtime_mut()
            .wake()
            .expect("rebuild after state change");
        harness.draw();
        assert!(
            harness.runtime().dom().by_id("ask-send").is_some(),
            "ask-send node must remain present after mismatched timers"
        );
        assert!(
            harness.runtime_mut().activate("ask-send").is_err(),
            "mismatched time_is_over must not unlock DOM activate on ask-send"
        );
        assert!(rx.try_recv().is_err(), "no reply after mismatched timers");

        // 3. Matching timer unlocks the DOM panel: option is selectable, send replies once.
        time_is_over(state, (2, line));
        harness
            .runtime_mut()
            .wake()
            .expect("rebuild after state change");
        harness.draw();
        assert!(
            harness.runtime_mut().activate("ask-option-1").is_ok(),
            "ask-option-1 must become selectable after matching time_is_over"
        );
        harness
            .runtime_mut()
            .wake()
            .expect("rebuild after state change");
        harness.draw();
        assert!(
            harness.runtime_mut().activate("ask-send").is_ok(),
            "ask-send must become activatable after matching time_is_over"
        );
        harness
            .runtime_mut()
            .wake()
            .expect("rebuild after state change");
        harness.draw();
        let resp = rx.try_recv().expect("single answered reply");
        assert_eq!(
            resp.result.as_ref().expect("ok"),
            &json!({
                "result": "answered",
                "answers": [{ "name": "Q", "chosen": ["B"], "own": null }]
            })
        );
        assert!(
            rx.try_recv().is_err(),
            "caller must receive reply only once"
        );
    }

    fn open_active_panel_harness(
        rusterm: Rusterm,
    ) -> (weave_desktop::testing::Harness, Shared, Rc<Sessions>) {
        use std::sync::Arc;
        use surface::{Length, Node, Role, Style};
        use surface_app::View;
        use surface_platform::Clipboard;
        use weave_desktop::WeaveApp;
        use weave_reactive::signal;
        type KeptState = Rc<RefCell<Option<(Shared, Rc<Sessions>)>>>;
        let kept: KeptState = Rc::default();
        let out = Rc::clone(&kept);
        let mut harness = weave_desktop::testing::Harness::open(1200., 800., move |wake| {
            WeaveApp::new(
                move || wake.wake(),
                move |cx| {
                    let (woken, _) = cx.channel();
                    let (answered, _) = cx.channel();
                    let (telemetry_tx, _) = cx.channel();
                    let (sys_tx, _) = cx.channel();
                    let sessions = Rc::new(Sessions::new(
                        || Err("no shell".to_owned()),
                        Clipboard::memory(),
                        woken,
                        answered,
                        telemetry_tx,
                        sys_tx,
                        Arc::new(|_, _| {}),
                    ));
                    let state = signal(rusterm);
                    let ui = Some(Rc::clone(&sessions));
                    let attach_sessions = Rc::clone(&sessions);
                    cx.attach_queue(move |queue| {
                        attach_sessions.attach(queue);
                    });
                    *out.borrow_mut() = Some((state, sessions));
                    move || {
                        let children = state.0.with(|app| {
                            app.current()
                                .and_then(|ws| ws.current())
                                .and_then(|session| {
                                    crate::ask::panel::view(app, session, state, &ui)
                                })
                                .unwrap_or_default()
                        });
                        View::new(
                            Node::new(Role::Group, "ask-panel-test-root").styled(
                                Style::column()
                                    .width(Length::Px(1200.))
                                    .height(Length::Px(800.)),
                            ),
                        )
                        .children(children)
                    }
                },
            )
        });
        harness.draw();
        let (state, sessions) = kept.borrow_mut().take().expect("harness state");
        (harness, state, sessions)
    }

    #[test]
    fn go_to_console_enter_guard_respects_per_window_clock_for_locked_and_unlocked() {
        use std::cell::Cell;
        use surface_app::{Key, KeyPress, Modifiers};

        assert_eq!(ENTER_GUARD, Duration::from_millis(220));

        for locked in [false, true] {
            let console = live_tab("/tmp/c", Some("console"), 1);
            let console_tab_id = console.tab_id.clone();
            let mut ws =
                crate::Workspace::new("proj", vec![console, live_tab("/tmp/w", Some("worker"), 2)]);
            ws.console_tab_id = Some(console_tab_id);
            ws.selected = 1; // start on worker origin tab

            let mut app = Rusterm::new(vec![ws]);
            // Use a clock shifted 60s into the past so any remaining `Instant::now()`
            // call in `arm_enter_guard` or guard expiry checks deterministically fails.
            let t0 = Instant::now() - Duration::from_secs(60);
            let now = Rc::new(Cell::new(t0));
            let read_now = Rc::clone(&now);
            app.clock = Rc::new(move || read_now.get());

            let (mut w, rx) = make_waiting_rx(
                if locked {
                    "q-go-locked"
                } else {
                    "q-go-unlocked"
                },
                2,
                1,
            );
            w.draft.picks[0].clear();
            w.draft.own[0].clear();
            app.asks.waiting.push(w);
            if locked {
                app.asks
                    .notices
                    .insert(1, vec!["Earlier cancelled question".to_owned()]);
                app.asks.notice_locked.insert(1);
            }

            let (mut harness, state, _sessions) = open_active_panel_harness(app);
            assert!(
                harness.runtime().dom().by_id("ask-go-console").is_some(),
                "locked={locked}: ask-go-console must render on origin tab"
            );

            // Navigate via `ask-go-console` at `t0`.
            harness
                .runtime_mut()
                .activate("ask-go-console")
                .expect("activate ask-go-console");
            harness.runtime_mut().wake().expect("wake after go");
            harness.draw();

            state.0.with(|h| {
                assert_eq!(
                    h.workspaces[0].selected, 0,
                    "locked={locked}: must switch to console tab"
                );
                assert!(
                    !h.asks.notice_locked.contains(&1),
                    "locked={locked}: notice_locked must be cleared"
                );
                let until = h
                    .asks
                    .of(1)
                    .expect("waiting on console")
                    .draft
                    .enter_guard_until;
                assert_eq!(
                    until,
                    Some(t0 + ENTER_GUARD),
                    "locked={locked}: arm_enter_guard must use per-window app.clock"
                );
            });
            assert_eq!(
                harness.runtime().focused(),
                Some("ask-option-0"),
                "locked={locked}: focus must land on ask-option-0"
            );

            // At t0 (+0 ms): Enter and Space must both be blocked.
            for key in [Key::Enter, Key::Space] {
                harness
                    .runtime_mut()
                    .key(&KeyPress::new(key.clone(), Modifiers::default()))
                    .expect("key at t0");
                harness.runtime_mut().wake().expect("wake at t0");
                harness.draw();
                assert_eq!(
                    harness.runtime().focused(),
                    Some("ask-option-0"),
                    "locked={locked}: {key:?} at +0ms must be blocked"
                );
                assert!(rx.try_recv().is_err(), "locked={locked}: no reply at +0ms");
            }

            // At t0 + 219 ms: Enter and Space must STILL be blocked.
            now.set(t0 + Duration::from_millis(219));
            for key in [Key::Enter, Key::Space] {
                harness
                    .runtime_mut()
                    .key(&KeyPress::new(key.clone(), Modifiers::default()))
                    .expect("key at 219ms");
                harness.runtime_mut().wake().expect("wake at 219ms");
                harness.draw();
                assert_eq!(
                    harness.runtime().focused(),
                    Some("ask-option-0"),
                    "locked={locked}: {key:?} at +219ms must stay blocked"
                );
                assert!(
                    rx.try_recv().is_err(),
                    "locked={locked}: no reply at +219ms"
                );
            }

            // At t0 + 220 ms: Enter picks option 0, focuses ask-send, and arms
            // the second 220 ms confirmation guard (`ChooseAndGo` single-question).
            now.set(t0 + Duration::from_millis(220));
            harness
                .runtime_mut()
                .key(&KeyPress::new(Key::Enter, Modifiers::default()))
                .expect("enter pick at 220ms");
            harness.runtime_mut().wake().expect("wake pick");
            harness.draw();
            assert_eq!(
                harness.runtime().focused(),
                Some("ask-send"),
                "locked={locked}: Enter at +220ms must pick option and focus ask-send"
            );
            state.0.with(|h| {
                let until = h
                    .asks
                    .of(1)
                    .expect("waiting on console after pick")
                    .draft
                    .enter_guard_until;
                assert_eq!(
                    until,
                    Some(t0 + ENTER_GUARD + ENTER_GUARD),
                    "locked={locked}: ChooseAndGo must arm second 220ms guard using app.clock"
                );
            });

            // Second confirmation guard: blocked at t0 + 220 ms and t0 + 439 ms.
            for key in [Key::Enter, Key::Space] {
                harness
                    .runtime_mut()
                    .key(&KeyPress::new(key.clone(), Modifiers::default()))
                    .expect("send key at 220ms");
                harness.runtime_mut().wake().expect("wake send at 220ms");
                harness.draw();
                assert_eq!(
                    harness.runtime().focused(),
                    Some("ask-send"),
                    "locked={locked}: {key:?} on ask-send at +220ms must be blocked"
                );
                assert!(
                    rx.try_recv().is_err(),
                    "locked={locked}: no reply on ask-send at +220ms"
                );
            }
            now.set(t0 + Duration::from_millis(439));
            for key in [Key::Enter, Key::Space] {
                harness
                    .runtime_mut()
                    .key(&KeyPress::new(key.clone(), Modifiers::default()))
                    .expect("send key at 439ms");
                harness.runtime_mut().wake().expect("wake send at 439ms");
                harness.draw();
                assert_eq!(
                    harness.runtime().focused(),
                    Some("ask-send"),
                    "locked={locked}: {key:?} on ask-send at +439ms must stay blocked"
                );
                assert!(
                    rx.try_recv().is_err(),
                    "locked={locked}: no reply on ask-send at +439ms"
                );
            }

            // At t0 + 440 ms: Enter submits exact-once.
            now.set(t0 + Duration::from_millis(440));
            harness
                .runtime_mut()
                .key(&KeyPress::new(Key::Enter, Modifiers::default()))
                .expect("enter send at 440ms");
            harness.runtime_mut().wake().expect("wake send at 440ms");
            harness.draw();
            let resp = rx.try_recv().expect("single answered reply at +440ms");
            assert_eq!(
                resp.result.as_ref().expect("ok"),
                &json!({
                    "result": "answered",
                    "answers": [{ "name": "Q", "chosen": ["A"], "own": null }]
                })
            );
            assert!(
                rx.try_recv().is_err(),
                "locked={locked}: reply must be sent exactly once"
            );
        }
    }

    #[test]
    fn ask_back_text_cleaned_capped_and_kept_apart_across_transfers() {
        let mut ws = crate::Workspace::new(
            "proj",
            vec![
                live_tab("/tmp/c", Some("console"), 1),
                live_tab("/tmp/w", Some("worker"), 2),
            ],
        );
        ws.selected = 1;
        let mut app = Rusterm::new(vec![ws]);
        let (mut w, rx) = make_waiting_rx("q-ab", 2, 1);
        w.draft.ask_back_text = vec!["initial".to_owned()];
        app.asks.waiting.push(w);
        let (_harness, state, sessions) = open_ask_harness(app);

        // Open ask-first, write 2001 chars + control chars + line breaks.
        assert!(act(
            state,
            &sessions,
            ActTarget {
                id: 1,
                token: "q-ab",
                generation: Some(1),
            },
            Some(StepContext {
                at: 0,
                editing: false
            }),
            None,
            Act::StartAskBack,
        ));
        let messy = format!("line1\nline2\u{0007}{}", "a".repeat(2005));
        assert!(act(
            state,
            &sessions,
            ActTarget {
                id: 1,
                token: "q-ab",
                generation: Some(1),
            },
            Some(StepContext {
                at: 0,
                editing: false
            }),
            None,
            Act::AskBackText(messy),
        ));
        let cleaned = state.0.with(|h| {
            let q = h.asks.of(1).unwrap();
            assert_eq!(q.draft.own[0], "draft-note");
            assert_eq!(q.draft.picks[0], BTreeSet::from([0]));
            q.ask_back_text_at(0).to_owned()
        });
        assert_eq!(cleaned.chars().count(), super::super::OWN);
        assert!(cleaned.starts_with("line1 line2aaa"));
        assert!(!cleaned.contains('\u{0007}'));

        // Transfer back to origin keeps ask_back_text, own, and picks apart.
        state.1.update(|h| {
            let _ = h.asks.return_forwarded_timed(1, "unset");
            h.asks.of_mut(2).unwrap().fresh = None;
        });
        let (new_gen, seq) = state.0.with(|h| {
            let q = h.asks.of(2).unwrap();
            assert_eq!(q.ask_back_text_at(0), cleaned);
            assert_eq!(q.draft.own[0], "draft-note");
            assert_eq!(q.draft.picks[0], BTreeSet::from([0]));
            (q.generation, q.draft.ask_back_seq)
        });
        // Send exact asked_back (no "name" field for 1 question).
        assert!(act(
            state,
            &sessions,
            ActTarget {
                id: 2,
                token: "q-ab",
                generation: Some(new_gen),
            },
            Some(StepContext {
                at: 0,
                editing: false
            }),
            None,
            Act::SendAskBack { seq, key: None },
        ));
        let resp = rx.try_recv().expect("asked_back reply");
        assert_eq!(
            resp.result.as_ref().unwrap(),
            &json!({
                "result": "asked_back",
                "message": cleaned,
                "next": super::super::ASKED_BACK_NEXT,
            })
        );
        // Outcome appears only after `ask.sent` confirms socket write succeeded.
        state.0.with(|h| {
            assert!(h.asks.outcome.is_empty());
        });
        sent(state, &sessions, &json!({ TOKEN: "q-ab", "written": true }));
        state.0.with(|h| {
            assert!(h.asks.answered.is_empty());
            assert_eq!(
                h.asks.outcome.get(&2).map(|o| o.1),
                Some(Outcome::AskedBack)
            );
        });
    }

    #[test]
    fn send_result_closed_channel_shows_left_notice_and_does_not_mark_stopped() {
        // Case 1: asked_back with dropped receiver.
        {
            let ws = crate::Workspace::new("proj", vec![live_tab("/tmp/w", Some("worker"), 2)]);
            let mut app = Rusterm::new(vec![ws]);
            let (mut w, rx) = make_waiting_rx("q-drop-ab", 2, 2);
            w.draft.ask_back_open = true;
            w.draft.ask_back_seq = 1;
            w.draft.ask_back_text = vec!["why?".to_owned()];
            app.asks.waiting.push(w);
            drop(rx);
            let (_harness, state, sessions) = open_ask_harness(app);

            assert!(act(
                state,
                &sessions,
                ActTarget {
                    id: 2,
                    token: "q-drop-ab",
                    generation: Some(1),
                },
                Some(StepContext {
                    at: 0,
                    editing: false
                }),
                None,
                Act::SendAskBack { seq: 1, key: None },
            ));
            state.0.with(|h| {
                assert!(h.asks.notices.contains_key(&2));
                assert!(h.asks.outcome.is_empty());
                assert!(h.asks.answered.is_empty());
            });
        }
        // Case 2: stopped with dropped receiver does NOT mark stopped or show outcome.
        {
            let ws = crate::Workspace::new("proj", vec![live_tab("/tmp/w", Some("worker"), 2)]);
            let mut app = Rusterm::new(vec![ws]);
            let (mut w, rx) = make_waiting_rx("q-drop-stop", 2, 2);
            w.draft.confirming_stop = true;
            w.draft.confirm_stop_seq = 1;
            app.asks.waiting.push(w);
            drop(rx);
            let (_harness, state, sessions) = open_ask_harness(app);

            assert!(act(
                state,
                &sessions,
                ActTarget {
                    id: 2,
                    token: "q-drop-stop",
                    generation: Some(1),
                },
                None,
                None,
                Act::ConfirmStop { seq: 1, key: None },
            ));
            state.0.with(|h| {
                assert!(h.asks.notices.contains_key(&2));
                assert!(h.asks.outcome.is_empty());
                assert!(!h.asks.is_stopped(2));
            });
        }
    }

    #[test]
    fn stopped_origin_stays_in_live_panels_until_next_input_or_message() {
        let ws = crate::Workspace::new(
            "proj",
            vec![
                live_tab("/tmp/c", Some("console"), 1),
                live_tab("/tmp/w", Some("worker"), 2),
            ],
        );
        let mut app = Rusterm::new(vec![ws]);
        let (mut w, rx) = make_waiting_rx("q-stop-fwd", 2, 1);
        w.draft.confirming_stop = true;
        w.draft.confirm_stop_seq = 1;
        app.asks.waiting.push(w);
        let (_harness, state, sessions) = open_ask_harness(app);

        assert!(act(
            state,
            &sessions,
            ActTarget {
                id: 1,
                token: "q-stop-fwd",
                generation: Some(1),
            },
            None,
            None,
            Act::ConfirmStop { seq: 1, key: None },
        ));
        let resp = rx.try_recv().expect("stopped reply");
        assert_eq!(resp.result.as_ref().unwrap(), &super::super::stopped());
        // Not recorded in `asks.stopped` until `ask.sent` confirms socket write.
        state.0.with(|h| {
            assert!(!h.asks.is_stopped(2));
            assert!(h.asks.outcome.is_empty());
            assert!(
                live_panels(h).contains(&2),
                "still in panels while pending send"
            );
        });
        sent(
            state,
            &sessions,
            &json!({ TOKEN: "q-stop-fwd", "written": true }),
        );
        state.0.with(|h| {
            assert!(h.asks.is_stopped(2));
            assert!(!h.asks.is_stopped(1), "only origin worker is stopped");
            assert!(live_panels(h).contains(&2));
            assert!(!live_panels(h).contains(&1));
            assert!(!h.workspaces[0].sessions[1].asking);
        });
        // Same input_seq does not clear; advancing input_seq clears it.
        state.1.update(|h| {
            assert!(!check_stopped_input(h, 2, 0));
            assert!(h.asks.is_stopped(2));
            assert!(check_stopped_input(h, 2, 1));
            assert!(!h.asks.is_stopped(2));
            assert!(!live_panels(h).contains(&2));
        });
        // Re-stop and clear via message delivery (`clear_stopped`).
        state.1.update(|h| {
            h.asks.stopped.insert(2, 5);
            assert!(live_panels(h).contains(&2));
            assert!(clear_stopped(h, 2));
            assert!(!h.asks.is_stopped(2));
        });
    }

    #[test]
    fn send_ask_back_and_stop_wait_for_socket_write_before_showing_outcome_or_stopping() {
        // Case 1: asked_back does not show outcome until socket write event arrives.
        let ws = crate::Workspace::new("proj", vec![live_tab("/tmp/w", Some("worker"), 2)]);
        let mut app = Rusterm::new(vec![ws]);
        let (mut w, rx) = make_waiting_rx("q-pending-ab", 2, 2);
        w.draft.ask_back_open = true;
        w.draft.ask_back_seq = 1;
        w.draft.ask_back_text = vec!["why?".to_owned()];
        app.asks.waiting.push(w);
        let (_harness, state, sessions) = open_ask_harness(app);

        assert!(act(
            state,
            &sessions,
            ActTarget {
                id: 2,
                token: "q-pending-ab",
                generation: Some(1),
            },
            Some(StepContext {
                at: 0,
                editing: false
            }),
            None,
            Act::SendAskBack { seq: 1, key: None },
        ));
        assert!(rx.try_recv().is_ok(), "queued into channel for writer");
        state.0.with(|h| {
            assert!(
                h.asks.outcome.is_empty(),
                "must not show asked_back outcome before socket write completes"
            );
            assert!(
                h.asks.of(2).is_some(),
                "must remain pending until socket write event arrives"
            );
        });
        // Second click/send while write is pending does nothing.
        assert!(!act(
            state,
            &sessions,
            ActTarget {
                id: 2,
                token: "q-pending-ab",
                generation: Some(1),
            },
            Some(StepContext {
                at: 0,
                editing: false
            }),
            None,
            Act::SendAskBack { seq: 1, key: None },
        ));
        assert!(rx.try_recv().is_err(), "no second send while pending");

        // Write failure shows notice and no outcome.
        sent(
            state,
            &sessions,
            &json!({ TOKEN: "q-pending-ab", "written": false }),
        );
        state.0.with(|h| {
            assert!(h.asks.notices.contains_key(&2));
            assert!(h.asks.outcome.is_empty());
            assert!(h.asks.of(2).is_none());
        });

        // Case 2: stopped write failure shows notice and never marks `asks.stopped`.
        let ws2 = crate::Workspace::new("proj", vec![live_tab("/tmp/w", Some("worker"), 2)]);
        let mut app2 = Rusterm::new(vec![ws2]);
        let (mut w2, rx2) = make_waiting_rx("q-pending-stop", 2, 2);
        w2.draft.confirming_stop = true;
        w2.draft.confirm_stop_seq = 1;
        app2.asks.waiting.push(w2);
        let (_harness2, state2, sessions2) = open_ask_harness(app2);

        assert!(act(
            state2,
            &sessions2,
            ActTarget {
                id: 2,
                token: "q-pending-stop",
                generation: Some(1),
            },
            None,
            None,
            Act::ConfirmStop { seq: 1, key: None },
        ));
        assert!(rx2.try_recv().is_ok());
        state2.0.with(|h| {
            assert!(!h.asks.is_stopped(2));
            assert!(h.asks.outcome.is_empty());
        });
        sent(
            state2,
            &sessions2,
            &json!({ TOKEN: "q-pending-stop", "written": false }),
        );
        state2.0.with(|h| {
            assert!(h.asks.notices.contains_key(&2));
            assert!(h.asks.outcome.is_empty());
            assert!(!h.asks.is_stopped(2));
        });

        // Case 3: caller disconnect (`left`) while pending send beats `sent`.
        let ws3 = crate::Workspace::new("proj", vec![live_tab("/tmp/w", Some("worker"), 2)]);
        let mut app3 = Rusterm::new(vec![ws3]);
        let (mut w3, _rx3) = make_waiting_rx("q-left-race", 2, 2);
        w3.draft.confirming_stop = true;
        w3.draft.confirm_stop_seq = 1;
        app3.asks.waiting.push(w3);
        let (_harness3, state3, sessions3) = open_ask_harness(app3);
        assert!(act(
            state3,
            &sessions3,
            ActTarget {
                id: 2,
                token: "q-left-race",
                generation: Some(1),
            },
            None,
            None,
            Act::ConfirmStop { seq: 1, key: None },
        ));
        left(
            state3,
            &sessions3,
            &json!({ TOKEN: "q-left-race", "back": false }),
        );
        sent(
            state3,
            &sessions3,
            &json!({ TOKEN: "q-left-race", "written": true }),
        );
        state3.0.with(|h| {
            assert!(h.asks.notices.contains_key(&2));
            assert!(h.asks.outcome.is_empty());
            assert!(!h.asks.is_stopped(2));
        });
    }

    #[test]
    fn sent_for_question_moved_behind_another_does_not_clear_lock_freshen_or_move_focus() {
        // Case 1: written=true for a non-front pending_send question on console 1
        // must remove only that question, preserve notice_locked and front question
        // freshness on console 1, record stopped on origin 2, and put outcome on origin 2.
        let ws = crate::Workspace::new(
            "proj",
            vec![
                live_tab("/tmp/c", Some("console"), 1),
                live_tab("/tmp/w", Some("worker"), 2),
            ],
        );
        let mut app = Rusterm::new(vec![ws]);
        let (front, _rx_front) = make_waiting_rx("q-front", 1, 1);
        let (mut behind, _rx_behind) = make_waiting_rx("q-behind", 2, 1);
        behind.pending_send = Some(PendingSend {
            outcome: Outcome::Stopped,
            origin_input_seq: 7,
            key: Some(RepeatKey::Enter),
        });
        app.asks.waiting.push(front);
        app.asks.waiting.push(behind);
        app.asks
            .notices
            .insert(1, vec!["Earlier cancelled question".to_owned()]);
        app.asks.notice_locked.insert(1);
        let (mut harness, state, sessions) = open_active_panel_harness(app);
        assert!(
            harness.runtime().dom().by_id("ask-notice").is_some(),
            "locked notice must be rendered"
        );
        harness.runtime_mut().queue().focus("ask-notice");
        harness.runtime_mut().flush().expect("flush focus");
        harness.draw();
        assert_eq!(
            harness.runtime().focused(),
            Some("ask-notice"),
            "precondition: focus starts on locked ask-notice"
        );

        sent(
            state,
            &sessions,
            &json!({ TOKEN: "q-behind", "written": true }),
        );
        harness.runtime_mut().flush().expect("flush after sent");
        harness.draw();

        state.0.with(|h| {
            assert_eq!(h.asks.of(1).map(|w| w.token.as_str()), Some("q-front"));
            assert!(
                h.asks.of(1).unwrap().fresh.is_none(),
                "front question must not be freshened by non-front sent"
            );
            assert!(
                h.asks.notice_locked.contains(&1),
                "notice_locked on console 1 must stay set"
            );
            assert!(
                h.asks.waiting.iter().all(|w| w.token != "q-behind"),
                "behind question must be removed"
            );
            assert!(
                h.asks.is_stopped(2),
                "stopped suppression must still be recorded on origin 2"
            );
            assert!(
                !h.asks.outcome.contains_key(&1),
                "console 1 must not show outcome over unrelated front question"
            );
            assert_eq!(
                h.asks.outcome.get(&2).map(|o| o.1),
                Some(Outcome::Stopped),
                "origin 2 receives the stopped note"
            );
        });
        assert_eq!(
            harness.runtime().focused(),
            Some("ask-notice"),
            "focus must stay on locked ask-notice"
        );

        // Case 2: written=false for a non-front question puts notice on origin 2
        // without locking or freshening console 1's front question.
        let ws2 = crate::Workspace::new(
            "proj",
            vec![
                live_tab("/tmp/c", Some("console"), 1),
                live_tab("/tmp/w", Some("worker"), 2),
            ],
        );
        let mut app2 = Rusterm::new(vec![ws2]);
        let (front2, _rx_f2) = make_waiting_rx("q-front2", 1, 1);
        let (mut behind2, _rx_b2) = make_waiting_rx("q-behind2", 2, 1);
        behind2.pending_send = Some(PendingSend {
            outcome: Outcome::AskedBack,
            origin_input_seq: 0,
            key: Some(RepeatKey::Enter),
        });
        app2.asks.waiting.push(front2);
        app2.asks.waiting.push(behind2);
        let (mut harness2, state2, sessions2) = open_active_panel_harness(app2);
        harness2.runtime_mut().queue().focus("ask-option-0");
        harness2.runtime_mut().flush().expect("flush focus");
        harness2.draw();
        assert_eq!(harness2.runtime().focused(), Some("ask-option-0"));
        sent(
            state2,
            &sessions2,
            &json!({ TOKEN: "q-behind2", "written": false }),
        );
        harness2.runtime_mut().flush().expect("flush after sent");
        harness2.draw();
        state2.0.with(|h| {
            assert_eq!(h.asks.of(1).map(|w| w.token.as_str()), Some("q-front2"));
            assert!(h.asks.of(1).unwrap().fresh.is_none());
            assert!(!h.asks.notice_locked.contains(&1));
            assert!(!h.asks.notices.contains_key(&1));
            assert!(h.asks.notices.contains_key(&2));
            assert!(h.asks.waiting.iter().all(|w| w.token != "q-behind2"));
        });
        assert_eq!(
            harness2.runtime().focused(),
            Some("ask-option-0"),
            "focus must stay on front question option after written=false"
        );
    }
}
