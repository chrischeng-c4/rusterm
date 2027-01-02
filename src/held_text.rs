//! Texts for a tab whose Claude is not ready yet (#217). They are held here,
//! and never typed into the shell. The rules are in docs/restart-window.md,
//! "Resume a tab when it is first shown".

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use crate::caller::Outcome;
use crate::deliver::{self, For, Message, Watched, Why};
use crate::live::SessionId;
use crate::names::CLI;
use crate::sessions::{Sessions, Tab};
use crate::start_on_show::{text_wait, Told};
use crate::transport::SessionTransport;
use crate::{control, delivery, keep_message, settle_message, MsgRecord};
use crate::{Program, Rusterm, Session};

/// For each tab. Each of them can take some seconds.
const MOST: usize = 50;
const TOO_MANY: &str = "50 texts wait for this tab already; look at it first";
const NOT_RESUMED: &str = "its conversation was not resumed";
const REFUSED: &str = "its conversation was not resumed, and the notice in the tab says why; \
    look at it first";
/// Another tab got the conversation, so there is no notice.
pub(crate) const TAKEN: &str =
    "its conversation was not resumed, because another tab has it; look at it first";
/// An earlier window left the shell. There is no notice for it.
pub(crate) const NO_PROMPT: &str = "its conversation was not resumed, because its shell shows no \
    empty prompt; run claude --resume in the tab and wait until it is ready";
const NOT_SHOWN_DROPPED: &str =
    "an earlier held text was not confirmed in the input box, so this was not typed";
const CLOSED: &str = "the tab was closed";

fn not_reported(program: Option<Program>) -> &'static str {
    match program {
        Some(Program::Agy) => "agy has not reported in this tab; look at it first",
        Some(Program::Codex) => "codex has not reported in this tab; look at it first",
        _ => "Claude has not reported in this tab; look at it first",
    }
}

fn ended(program: Option<Program>) -> &'static str {
    match program {
        Some(Program::Agy) => "agy has ended",
        Some(Program::Codex) => "codex has ended",
        _ => "Claude has ended",
    }
}

fn not_running_or_unconfirmed(program: Program) -> &'static str {
    match program {
        Program::Agy => "agy has ended or could not be confirmed in front, or the tab was closed",
        Program::Codex => {
            "codex has ended or could not be confirmed in front, or the tab was closed"
        }
        Program::Claude | Program::Shell => "the program has ended, or the tab was closed",
    }
}

fn does_not_report(program: Option<Program>) -> &'static str {
    match program {
        Some(Program::Agy) => "agy does not report",
        Some(Program::Codex) => "codex does not report",
        _ => "Claude does not report",
    }
}

fn not_ready_in_time(program: Option<Program>) -> &'static str {
    match program {
        Some(Program::Agy) => "agy was not ready in time",
        Some(Program::Codex) => "codex was not ready in time",
        _ => "Claude was not ready in time",
    }
}

fn pinned_target(tab: &Session) -> Option<Program> {
    if tab.waiting_agy().is_some() && tab.has_claude_conversation() {
        return None;
    }
    expected_program(tab)
}

fn changed_program(expected: Program) -> &'static str {
    match expected {
        Program::Agy => "the program changed from agy to another agent",
        Program::Codex => "the program changed from codex to another agent",
        Program::Claude => "the program changed from Claude to another agent",
        Program::Shell => "the program changed",
    }
}

/// The reporting agent that this tab expects to run, if any.
fn expected_program(tab: &Session) -> Option<Program> {
    if tab.runs_agy() || (tab.waiting_agy().is_some() && !tab.has_claude_conversation()) {
        Some(Program::Agy)
    } else if tab.program == Program::Claude || tab.has_claude_conversation() {
        Some(Program::Claude)
    } else if tab.program == Program::Codex {
        Some(Program::Codex)
    } else {
        None
    }
}

/// The reporting agent that has started in this tab and may receive held texts.
fn ready_program(tab: &Session) -> Option<Program> {
    if tab.program == Program::Claude {
        Some(Program::Claude)
    } else if tab.runs_agy() {
        Some(Program::Agy)
    } else {
        None
    }
}

/// Whether `live` has a current report for `program`. For non-Claude agents,
/// a report from an earlier job does not match the foreground job.
fn reports_current_agent(live: &crate::live::Live, program: Program) -> bool {
    let Some(status) = live.status() else {
        return false;
    };
    if status.app.is_none() {
        return false;
    }
    if program == Program::Claude {
        return true;
    }
    if let Some(of) = status.job {
        let front = deliver::agent::front_job(live.transport().pid());
        if front.is_some_and(|front| front != of) {
            return false;
        }
    }
    Program::from_app(status.app.as_deref()) == program
}

/// Whether a new agent is confirmed in `live` by its live foreground process
/// and job report (or Claude's session file), rather than an old report or
/// cached conversation lock left behind by an earlier one.
fn has_fresh_agent(tab: &Session, live: &crate::live::Live, old_job: Option<u32>) -> bool {
    if live.claude_session().is_some() {
        return true;
    }
    let Some(program) = ready_program(tab).filter(|&p| p != Program::Claude) else {
        return false;
    };
    let Some(status) = live.status() else {
        return false;
    };
    if Program::from_app(status.app.as_deref()) != program {
        return false;
    }
    let pid = live.transport().pid();
    let front_kind = deliver::agent::front(deliver::agent::AGENTS, pid);
    match front_kind {
        deliver::agent::Front::Shell | deliver::agent::Front::Unknown => return false,
        deliver::agent::Front::Agent(other) if other != program => return false,
        deliver::agent::Front::Agent(_) | deliver::agent::Front::Other => {}
    }
    let front = deliver::agent::front_job(pid);
    status.job.is_some_and(|job| {
        job != 0 && old_job.is_some_and(|old| job != old) && front.is_none_or(|f| f == job)
    })
}

/// The tabs whose Claude was asked for and has not reported, by tab id. A tab
/// stays until its last text is typed too, so that texts keep their order.
pub(crate) type Awaited = HashMap<String, Awaits>;

pub(crate) struct Awaits {
    until: Instant,
    texts: Vec<Held>,
    /// The window looks again when the time is over.
    timed: bool,
    /// Claude has reported.
    ready: bool,
    /// The user pressed "Resume": the line is on its way, or typed.
    pressed: bool,
    /// The line of that press is typed.
    typed: bool,
    /// The tab had a report when it was pressed: an earlier agent left it.
    old_report: bool,
    /// The job that sent that earlier report, when `rustermd` gave one.
    old_job: Option<u32>,
    /// A thread types the text that was the first one.
    typing: Option<History>,
    /// The shell that it types into, and how it hears that the tab was closed.
    into: Option<(SessionId, control::Call)>,
    /// Keys typed by the user before Claude was asked for.
    user_keys_before: u64,
    /// The agent this wait was pinned to, so failure reasons still name it
    /// after `tab.other_agent` has been cleared.
    target: Option<Program>,
    /// The text before, which knows whether Claude worked already when it was
    /// typed. `None` before the first text.
    before: Option<control::Call>,
}

/// Why the last resume in a tab came to nothing, by tab id. Texts for the tab
/// are refused until it is used as a plain shell, or a Claude runs in it.
pub(crate) type Refusals = HashMap<String, Refusal>;

pub(crate) struct Refusal {
    /// Another shell has nothing to do with it.
    live: SessionId,
    why: &'static str,
    /// Keys typed by the user when the resume was asked for.
    user_keys_before: u64,
    /// As [`Awaits::old_report`].
    old_report: bool,
    /// As [`Awaits::old_job`].
    old_job: Option<u32>,
}

/// What is to be done with a text for a tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextFor {
    /// It is typed now.
    Goes,
    Waits,
    /// Claude Code was asked for and is not there, so a shell would get it.
    Refused(&'static str),
}

impl Awaits {
    fn new() -> Self {
        Self {
            until: Instant::now() + text_wait(),
            texts: Vec::new(),
            timed: false,
            ready: false,
            pressed: false,
            typed: false,
            old_report: false,
            old_job: None,
            typing: None,
            into: None,
            user_keys_before: 0,
            target: None,
            before: None,
        }
    }

    /// No text waits, and none is being typed.
    pub(crate) fn is_idle(&self) -> bool {
        self.typing.is_none() && self.texts.is_empty()
    }

    fn waits(&self) -> bool {
        !self.is_idle() || Instant::now() < self.until
    }
}

pub(crate) struct Held {
    pub(crate) text: String,
    pub(crate) enter: bool,
    pub(crate) paste: bool,
    /// The agent that this text was accepted for, pinned at hold time.
    /// `None` only when a tab held both a Claude and an `agy` conversation and
    /// had not yet decided which one to resume.
    pub(crate) target: Option<Program>,
    pub(crate) history: History,
}

/// Where the sender finds what became of a text: the answer came before that.
pub(crate) enum History {
    Has(u64),
    /// Only a text that was not sent is put there.
    IfItFails(Box<MsgRecord>),
}

enum Now {
    Waits,
    Ready,
    WillNotCome(&'static str),
    AgentEnded(Option<Program>),
    AgentDoesNotReport(Option<Program>),
    /// The same, and its shell runs on. So later texts are refused too.
    NotResumed(&'static str),
    /// The time is over. It can still come.
    Late,
}

impl Rusterm {
    /// The conversation of the tab is to be resumed in it.
    pub(crate) fn await_claude(&mut self, tab_id: &str) {
        self.refusals.remove(tab_id);
        let target = self
            .place_of(tab_id)
            .map(|place| self.tab_at(place))
            .and_then(pinned_target);
        let awaits = self.awaits(tab_id);
        if target.is_some() {
            awaits.target = target;
        }
    }

    fn awaits(&mut self, tab_id: &str) -> &mut Awaits {
        let awaits = self.awaited.entry(tab_id.to_owned());
        let awaits = awaits.or_insert_with(Awaits::new);
        // One of an earlier start.
        if !awaits.waits() {
            *awaits = Awaits::new();
        }
        awaits
    }

    /// "Resume" was pressed for the tab.
    pub(crate) fn await_pressed(&mut self, tab_id: &str, sessions: &Sessions) {
        self.refusals.remove(tab_id);
        let tab = self.place_of(tab_id).map(|place| self.tab_at(place));
        let old_report = tab.is_some_and(|tab| tab.reported);
        let live = tab.and_then(|tab| sessions.live(tab.live?));
        let old_job = live
            .as_ref()
            .and_then(|live| live.status())
            .and_then(|s| s.job);
        let user_keys_before = live.map_or(0, |live| live.transport().user_keys());
        let target = tab.and_then(pinned_target);
        let awaits = self.awaited.entry(tab_id.to_owned());
        let awaits = awaits.or_insert_with(Awaits::new);
        if awaits.is_idle() {
            *awaits = Awaits::new();
        }
        awaits.pressed = true;
        awaits.typed = false;
        awaits.old_report = old_report;
        awaits.old_job = old_job;
        awaits.user_keys_before = user_keys_before;
        if target.is_some() {
            awaits.target = target;
        }
    }

    /// The resume in this shell came to nothing, and no notice says so.
    /// `user_keys_before`: keys typed by the user when it was asked for.
    pub(crate) fn refuse_texts(
        &mut self,
        tab_id: &str,
        live: SessionId,
        why: &'static str,
        user_keys_before: u64,
    ) {
        let refusal = Refusal {
            live,
            why,
            user_keys_before,
            old_report: false,
            old_job: None,
        };
        self.refusals.insert(tab_id.to_owned(), refusal);
    }

    fn refusal(&self, tab_id: &str, live: Option<SessionId>) -> Option<&Refusal> {
        let refusal = self.refusals.get(tab_id);
        refusal.filter(|refusal| Some(refusal.live) == live)
    }

    /// The line of the press is typed.
    pub(crate) fn press_typed(&mut self, tab_id: &str) {
        if let Some(awaits) = self.awaited.get_mut(tab_id) {
            awaits.typed = true;
        }
    }

    #[cfg(test)]
    pub(crate) fn awaits_typed(&self, tab_id: &str) -> Option<bool> {
        self.awaited.get(tab_id).map(|awaits| awaits.typed)
    }

    /// The press has typed nothing.
    pub(crate) fn press_failed(&mut self, tab_id: &str) {
        if let Some(awaits) = self.awaited.get_mut(tab_id) {
            awaits.pressed = false;
        }
    }

    /// What is to be done with a text for the tab. It is never typed into a
    /// shell in which Claude Code was to run and has not reported.
    pub(crate) fn text_for(&self, tab_id: &str, sessions: &Sessions) -> TextFor {
        let awaits = self.awaited.get(tab_id);
        if self.text_must_wait(tab_id) {
            return match awaits {
                Some(awaits) if awaits.texts.len() >= MOST => TextFor::Refused(TOO_MANY),
                _ => TextFor::Waits,
            };
        }
        let Some(tab) = self.place_of(tab_id).map(|place| self.tab_at(place)) else {
            return TextFor::Goes;
        };
        let Some(live) = tab.live.and_then(|id| sessions.live(id)) else {
            return TextFor::Goes;
        };
        // One that reports nothing is seen by its session file.
        if live.exit().is_some() || live.claude_session().is_some() {
            return TextFor::Goes;
        }
        // The notice of a conversation that the tab gave up changes nothing here.
        let notice = self.notice(tab_id).filter(|notice| !notice.left);
        let user_keys = live.transport().user_keys();
        // Once the user has dismissed the notice or typed something, it is a
        // plain shell. A report of an earlier Claude does not make it one.
        if let Some(refusal) = self.refusal(tab_id, tab.live) {
            let used = user_keys > refusal.user_keys_before || notice.is_some_and(|n| n.dismissed);
            let fresh = match refusal.old_report {
                true => has_fresh_agent(tab, &live, refusal.old_job),
                false => live.reports(),
            };
            return match notice {
                _ if used || fresh => TextFor::Goes,
                Some(_) => TextFor::Refused(REFUSED),
                None => TextFor::Refused(refusal.why),
            };
        }
        let typed = live.transport().user_input_seq();
        if let Some(awaits) = awaits {
            let fresh = match awaits.old_report {
                true => has_fresh_agent(tab, &live, awaits.old_job),
                false => live.reports(),
            };
            return match fresh {
                true => TextFor::Goes,
                false => TextFor::Refused(not_reported(expected_program(tab).or(awaits.target))),
            };
        }
        let asked = tab.resume_pending && tab.claude_session_id.is_some();
        match notice {
            None if asked && !live.reports() => {
                TextFor::Refused(not_reported(expected_program(tab)))
            }
            // An earlier window has made the tab. When the user typed is not
            // known.
            Some(notice) if !notice.dismissed && (typed == 0 || (asked && !live.reports())) => {
                TextFor::Refused(REFUSED)
            }
            _ => TextFor::Goes,
        }
    }

    /// Whether a text for the tab must wait: its terminal is a shell, or there
    /// is none, but Claude Code is to come.
    pub(crate) fn text_must_wait(&self, tab_id: &str) -> bool {
        self.awaited
            .get(tab_id)
            .is_some_and(|awaits| awaits.waits())
            || self.reopens_a_conversation(tab_id)
            || self
                .place_of(tab_id)
                .is_some_and(|place| self.tab_at(place).not_started())
    }

    /// Takes a text for the tab, and starts the tab if nobody has.
    pub(crate) fn hold_text(&mut self, tab_id: &str, mut held: Held, sessions: &Sessions) {
        if held.target.is_none() {
            held.target = self
                .place_of(tab_id)
                .map(|place| self.tab_at(place))
                .or_else(|| {
                    self.reopening
                        .iter()
                        .find(|back| back.session.tab_id == tab_id)
                        .map(|back| &back.session)
                })
                .and_then(pinned_target);
        }
        let target = held.target;
        self.start_tab(tab_id, None, sessions);
        let tx = self.starts.tx.clone();
        // They are there already, unless the tab was closed right now.
        let awaits = self.awaits(tab_id);
        if awaits.target.is_none() {
            awaits.target = target;
        }
        awaits.texts.push(held);
        if awaits.timed {
            return;
        }
        let Some(tx) = tx else {
            return;
        };
        let left = awaits.until.saturating_duration_since(Instant::now());
        let timer = std::thread::Builder::new().name("held-text-time".into());
        let started = timer.spawn(move || {
            std::thread::sleep(left);
            tx.send(Told::TextsAreLate);
        });
        match started {
            Ok(_) => awaits.timed = true,
            Err(error) => eprintln!("{CLI}: a held text has no time limit: {error}"),
        }
    }

    fn look_for_claude(&self, tab_id: &str, awaits: &Awaits, sessions: &Sessions) -> Now {
        let Some(place) = self.place_of(tab_id) else {
            // It is not in a workspace until its new shell is there.
            return match self.reopens_a_conversation(tab_id) {
                true if Instant::now() < awaits.until => Now::Waits,
                true => Now::Late,
                false => Now::WillNotCome(CLOSED),
            };
        };
        let tab = self.tab_at(place);
        let live = tab.live.and_then(|id| sessions.live(id));
        let shell_ended =
            tab.exit.is_some() || live.as_ref().is_some_and(|live| live.exit().is_some());
        if shell_ended {
            return Now::WillNotCome("its shell has ended");
        }
        let expected = expected_program(tab).or(awaits.target);
        let ready = ready_program(tab);
        let reports = live
            .as_ref()
            .zip(ready)
            .is_some_and(|(live, program)| reports_current_agent(live, program));
        // A report says nothing until the press is answered. An earlier one
        // stays after it, so then the new agent must be confirmed by its
        // session file, conversation lock, or a different foreground job report.
        let unanswered = awaits.pressed && !awaits.typed;
        let fresh = live
            .as_ref()
            .is_some_and(|live| has_fresh_agent(tab, live, awaits.old_job));
        let not_yet = unanswered || (awaits.old_report && !fresh);
        if !not_yet && tab.reported && ready.is_some() && reports {
            return Now::Ready;
        }
        if awaits.ready {
            return Now::AgentEnded(expected);
        }
        if tab.starting.is_none() && !awaits.pressed {
            let failed = |id| matches!(sessions.tab(id), Some(Tab::Failed(_)) | None);
            if tab.live.is_none_or(failed) {
                return Now::WillNotCome("its shell did not start");
            }
            if let Some(refusal) = self.refusal(tab_id, tab.live) {
                return Now::NotResumed(refusal.why);
            }
            let noticed = self.notice(tab_id).is_some_and(|notice| !notice.left);
            if !tab.has_conversation() || noticed {
                return Now::NotResumed(NOT_RESUMED);
            }
        }
        if Instant::now() >= awaits.until {
            // One that reports nothing is seen by its session file or lock.
            let runs_unreported = live.as_ref().is_some_and(|live| {
                live.claude_session().is_some()
                    || (tab.runs_agy()
                        && matches!(live.agy_look(), crate::agy_scan::Look::Conversation(_)))
            });
            if runs_unreported && awaits.texts.is_empty() {
                return Now::AgentDoesNotReport(expected);
            }
            return Now::Late;
        }
        Now::Waits
    }

    /// The text that is on its way into a shell which is not that of the tab
    /// any more. A closed one runs on for as long as it can be undone.
    fn is_lost(&self, tab_id: &str, awaits: &Awaits) -> bool {
        let live = self.place_of(tab_id).and_then(|at| self.tab_at(at).live);
        let into = awaits.into.as_ref().filter(|_| awaits.typing.is_some());
        into.is_some_and(|(into, call)| !call.is_gone() && live != Some(*into))
    }

    /// Whether [`Self::move_texts`] has something to do.
    pub(crate) fn texts_are_due(&self, sessions: &Sessions) -> bool {
        self.awaited.iter().any(|(tab, awaits)| {
            self.is_lost(tab, awaits)
                || awaits.typing.is_none()
                    && match self.look_for_claude(tab, awaits, sessions) {
                        Now::Waits => false,
                        Now::Late => !awaits.texts.is_empty(),
                        Now::Ready
                        | Now::WillNotCome(_)
                        | Now::AgentEnded(_)
                        | Now::AgentDoesNotReport(_)
                        | Now::NotResumed(_) => true,
                    }
        })
    }

    /// Types the next text of each tab whose Claude is ready, and drops the
    /// texts for a Claude that will not come.
    pub(crate) fn move_texts(&mut self, sessions: &Sessions) {
        for (tab, awaits) in &self.awaited {
            if let Some((_, call)) = awaits.into.as_ref().filter(|_| self.is_lost(tab, awaits)) {
                call.gone.store(true, Ordering::SeqCst);
            }
        }
        let idle = self.awaited.iter().filter(|(_, a)| a.typing.is_none());
        let looks: Vec<_> = idle
            .map(|(tab, a)| (tab.clone(), self.look_for_claude(tab, a, sessions)))
            .collect();
        for (tab_id, now) in looks {
            match now {
                Now::Waits => {}
                Now::WillNotCome(_)
                | Now::AgentEnded(_)
                | Now::AgentDoesNotReport(_)
                | Now::NotResumed(_) => {
                    let refusal_why = match now {
                        Now::AgentEnded(p) => ended(p),
                        Now::AgentDoesNotReport(p) => does_not_report(p),
                        Now::WillNotCome(w) | Now::NotResumed(w) => w,
                        Now::Waits | Now::Ready | Now::Late => unreachable!(),
                    };
                    let dropped = self.awaited.remove(&tab_id);
                    let place = self.place_of(&tab_id);
                    let live = place.and_then(|place| self.tab_at(place).live);
                    let shell_alive = place.is_some_and(|place| {
                        let tab = self.tab_at(place);
                        tab.exit.is_none()
                            && live.is_some_and(|id| {
                                sessions.live(id).is_some_and(|l| l.exit().is_none())
                            })
                    });
                    if let (Some(awaits), Some(live)) = (&dropped, live.filter(|_| shell_alive)) {
                        let live_ref = sessions.live(live);
                        let stale_report =
                            awaits.old_report || live_ref.as_ref().is_some_and(|l| l.reports());
                        let stale_job = awaits
                            .old_job
                            .or_else(|| live_ref.and_then(|l| l.status()).and_then(|s| s.job));
                        let refusal = Refusal {
                            live,
                            why: refusal_why,
                            user_keys_before: awaits.user_keys_before,
                            old_report: stale_report,
                            old_job: stale_job,
                        };
                        self.refusals.entry(tab_id.clone()).or_insert(refusal);
                    }
                    for held in dropped.into_iter().flat_map(|awaits| awaits.texts) {
                        let text_why = match now {
                            Now::AgentEnded(p) => ended(held.target.or(p)),
                            Now::AgentDoesNotReport(p) => does_not_report(held.target.or(p)),
                            _ => refusal_why,
                        };
                        self.text_is_done(&tab_id, held.history, Some(text_why), false);
                    }
                }
                // The entry stays, so that later texts are refused.
                Now::Late => {
                    let awaits = self.awaited.get_mut(&tab_id);
                    let target = awaits.as_ref().and_then(|a| a.target);
                    let program = self
                        .place_of(&tab_id)
                        .and_then(|place| expected_program(self.tab_at(place)))
                        .or(target);
                    let awaits = self.awaited.get_mut(&tab_id);
                    for held in awaits
                        .map(|a| std::mem::take(&mut a.texts))
                        .into_iter()
                        .flatten()
                    {
                        self.text_is_done(
                            &tab_id,
                            held.history,
                            Some(not_ready_in_time(held.target.or(program))),
                            false,
                        );
                    }
                }
                Now::Ready => self.type_next(&tab_id, sessions),
            }
        }
    }

    fn type_next(&mut self, tab_id: &str, sessions: &Sessions) {
        let place = self.place_of(tab_id);
        let tab = place.map(|place| self.tab_at(place));
        let into = tab.and_then(|tab| tab.live);
        let program = tab.and_then(ready_program);
        let expected = tab.and_then(expected_program);
        let live = into.and_then(|id| Some((id, sessions.live(id)?)));
        let tx = self.starts.tx.clone();
        let Some(awaits) = self.awaited.get_mut(tab_id) else {
            return;
        };
        awaits.ready = true;
        let (false, Some((into, live)), Some(tx)) = (awaits.texts.is_empty(), live, tx) else {
            self.awaited.remove(tab_id);
            return;
        };
        let held = awaits.texts.remove(0);
        let Some(program) = program else {
            let why = ended(held.target.or(expected).or(awaits.target));
            self.text_is_done(tab_id, held.history, Some(why), false);
            return;
        };
        if let Some(target) = held.target.filter(|&target| target != program) {
            // Keep `typing` empty so any later text is still checked against
            // its own pinned target.
            self.text_is_done(tab_id, held.history, Some(changed_program(target)), false);
            return;
        }
        let until = awaits.until;
        let whom_program = held.target.unwrap_or(program);
        let whom = match held.enter && !held.text.is_empty() {
            true => deliver::recipient_for(deliver::TabContext {
                at_shell: false,
                reported_agent: None,
                has_claude_session: false,
                recorded_agent: Some(whom_program),
            }),
            false => match whom_program {
                Program::Claude => For::ClaudeKeys { enter: held.enter },
                program => For::AgentKeys {
                    program,
                    enter: held.enter,
                },
            },
        };
        let message = Message {
            text: held.text,
            paste: held.paste,
            call: control::Call::default(),
            came: Instant::now(),
            whom,
            met: deliver::Met::default(),
            guard: deliver::TurnGuard::default(),
        };
        awaits.into = Some((into, message.call.clone()));
        let before = awaits.before.replace(message.call.clone());
        let to = Arc::clone(live.transport());
        let tab = tab_id.to_owned();
        let typist = std::thread::Builder::new().name("held-text".into());
        let typed = typist.spawn(move || {
            let answer = type_after(&*to, &message, before.as_ref(), until);
            let stop_rest = message.whom.agent().is_some()
                && matches!(
                    answer,
                    deliver::Answer::Not {
                        why: Why::NotShown,
                        ..
                    }
                );
            let answer = match answer {
                deliver::Answer::Not { why: Why::Gone, .. } => {
                    Err((CLOSED.to_owned(), Outcome::NotDone))
                }
                deliver::Answer::Not {
                    why: Why::Ended, ..
                } => match message.whom.agent() {
                    Some(program) => Err((
                        not_running_or_unconfirmed(program).to_owned(),
                        Outcome::NotDone,
                    )),
                    None => Ok(Some(answer)),
                },
                answer => Ok(Some(answer)),
            };
            tx.send(Told::TextIsDone {
                tab_id: tab,
                answer: delivery(answer),
                stop_rest,
            });
        });
        match typed {
            Ok(_) => awaits.typing = Some(held.history),
            Err(error) => {
                let why = format!("cannot start a thread: {error}");
                self.text_is_done(tab_id, held.history, Some(&why), false);
            }
        }
    }

    /// The thread that typed a text has ended.
    pub(crate) fn heard_of_text(
        &mut self,
        tab_id: &str,
        answer: &serde_json::Value,
        stop_rest: bool,
    ) {
        let typing = self.awaited.get_mut(tab_id).and_then(|a| a.typing.take());
        if let Some(history) = typing {
            let sent = answer["status"] == "delivered";
            let why = answer["reason"].as_str().unwrap_or("no reason is known");
            let outcome_unknown = !sent
                && answer.get("outcome").and_then(serde_json::Value::as_str) == Some("unknown");
            self.text_is_done(tab_id, history, (!sent).then_some(why), outcome_unknown);
        }
        if stop_rest {
            let rest = self
                .awaited
                .get_mut(tab_id)
                .map(|a| std::mem::take(&mut a.texts))
                .unwrap_or_default();
            for held in rest {
                self.text_is_done(tab_id, held.history, Some(NOT_SHOWN_DROPPED), false);
            }
        }
    }

    /// For the log at the end of the window: a line for each text that goes
    /// with it. It takes them, so that each is said once.
    pub(crate) fn lost_texts(&mut self) -> Vec<String> {
        let line =
            |tab: &str, what| format!("a text for the tab {tab} {what} sent: the window has ended");
        let mut lines = Vec::new();
        for (tab, awaits) in &mut self.awaited {
            lines.extend(awaits.typing.take().map(|_| line(tab, "may not have been")));
            lines.extend(awaits.texts.drain(..).map(|_| line(tab, "was not")));
        }
        lines
    }

    /// Writes [`Self::lost_texts`] to the log. Every way a window ends comes
    /// here.
    pub(crate) fn log_lost_texts(&mut self) {
        for line in self.lost_texts() {
            eprintln!("{CLI}: {line}");
        }
    }

    /// `why` it was not sent. The log does not get the text.
    fn text_is_done(
        &self,
        tab_id: &str,
        history: History,
        why: Option<&str>,
        outcome_unknown: bool,
    ) {
        if let Some(why) = why {
            eprintln!("{CLI}: a text for the tab {tab_id} was not sent: {why}");
        }
        let place = self.place_of(tab_id);
        let number = place.and_then(|place| self.tab_at(place).live);
        match (history, why) {
            (History::Has(id), why) => settle_message(id, number, why, outcome_unknown),
            (History::IfItFails(record), Some(why)) => {
                keep_message(MsgRecord {
                    to_session_id: number.or(record.to_session_id),
                    status: "failed".to_owned(),
                    reason: Some(why.to_owned()),
                    outcome_unknown,
                    ..*record
                });
            }
            (History::IfItFails(_), None) => {}
        }
    }
}

/// Types a text when Claude has outlived the one `before`. What can pass by
/// itself is tried again until the time is over.
fn type_after(
    to: &dyn SessionTransport,
    message: &Message,
    before: Option<&control::Call>,
    until: Instant,
) -> deliver::Answer {
    let call = &message.call;
    if let Some(before) = before {
        let mut tab = Watched { to, call };
        if let Err(why) = deliver::outlived(&mut tab, message.whom, deliver::worked(before), until)
        {
            return deliver::Answer::Not {
                stage: deliver::Stage::Untouched,
                why: if call.is_gone() { Why::Gone } else { why },
                stashed: false,
            };
        }
    }
    deliver::deliver_until(to, message, until)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::resume_guard::tests::{open, rusterm, tab, Home};
    use crate::{Shared, Status};
    use std::time::Duration;
    use weave_desktop::testing::Harness;

    /// A text that is being typed into the first tab, and two that wait. The
    /// one that is typed keeps the window from moving the others meanwhile.
    pub(crate) fn hold_three(shown: &mut Rusterm) {
        let id = shown.workspaces[0].sessions[0].tab_id.clone();
        shown.await_claude(&id);
        let awaits = shown.awaited.get_mut(&id).unwrap();
        awaits.typing = Some(History::Has(1));
        awaits.texts.extend([2, 3].map(held));
    }

    fn held(number: u64) -> Held {
        Held {
            text: "secret".into(),
            enter: true,
            paste: false,
            target: None,
            history: History::Has(number),
        }
    }

    /// A tab whose shell is at its prompt, with the report that an earlier
    /// Claude left there.
    fn after_an_earlier_claude(name: &str) -> (Harness, Shared, std::rc::Rc<Sessions>, String) {
        let bin = std::env::temp_dir().join(format!("rusterm-old-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&bin).unwrap();
        let script = "stty raw -echo\n\
             printf '\\033]7501;state=done:app=claude-code\\033\\\\'\n\
             printf '\\033]133;A\\007$ \\033]133;B\\007'\n\
             exec cat > /dev/null\n";
        std::fs::write(bin.join("prompt.sh"), script).unwrap();
        let (mut window, state, sessions) = open(rusterm(vec![tab(None, None)]), Some(bin.clone()));
        let id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        state.1.update(|h| h.start_tab(&id, None, &sessions));
        let until = Instant::now() + Duration::from_secs(60);
        while !state.0.with(|h| h.workspaces[0].sessions[0].reported) {
            let live = state.0.with(|h| h.workspaces[0].sessions[0].live);
            let seen = live.and_then(|id| sessions.live(id));
            assert!(
                Instant::now() < until,
                "no report: {live:?} {:?}",
                seen.map(|l| (l.program_status(), l.exit()))
            );
            if let Some(live) = state.0.with(|h| h.workspaces[0].sessions[0].live) {
                crate::apply_claude(state, &sessions, live);
            }
            window.draw();
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&bin);
        let (id, program, status) = state.0.with(|h| {
            let tab = &h.workspaces[0].sessions[0];
            (tab.tab_id.clone(), tab.program, tab.status)
        });
        assert_eq!((program, status), (Program::Claude, Status::Done));
        (window, state, sessions, id)
    }

    #[test]
    fn a_pressed_tab_is_not_ready_by_the_report_of_an_earlier_claude() {
        let (_window, state, sessions, id) = after_an_earlier_claude("pressed");
        state.1.update(|h| {
            h.await_pressed(&id, &sessions);
            h.move_texts(&sessions);
        });
        assert_eq!(state.0.with(|h| h.text_for(&id, &sessions)), TextFor::Waits);
        assert!(!state.0.with(|h| h.texts_are_due(&sessions)));
    }

    #[test]
    fn a_typed_line_is_not_answered_by_the_report_of_an_earlier_claude() {
        let (_window, state, sessions, id) = after_an_earlier_claude("typed");
        state.1.update(|h| {
            h.await_pressed(&id, &sessions);
            h.press_typed(&id);
            h.move_texts(&sessions);
        });
        assert_eq!(state.0.with(|h| h.text_for(&id, &sessions)), TextFor::Waits);
    }

    #[test]
    fn a_refused_press_types_nothing_that_waited() {
        let (_window, state, sessions, id) = after_an_earlier_claude("refused");
        // Only a text that was not sent gets into the history.
        let waited = Held {
            history: History::IfItFails(Box::new(MsgRecord {
                profile_id: String::new(),
                id: 0,
                from_session_id: None,
                from_tab_id: None,
                from_label: String::new(),
                tab_id: id.clone(),
                to_session_id: None,
                to_name: None,
                workspace: String::new(),
                message: id.clone(),
                status: String::new(),
                reason: None,
                outcome_unknown: false,
                sent_at_ms: 0,
            })),
            ..held(0)
        };
        state.1.update(|h| {
            h.await_pressed(&id, &sessions);
            h.awaited.get_mut(&id).unwrap().texts.push(waited);
        });
        state.1.update(|h| {
            h.press_failed(&id);
            h.move_texts(&sessions);
        });
        assert!(state.0.with(|h| !h.awaited.contains_key(&id)));
        let hub = crate::msg_hub().lock().unwrap();
        let why = hub.history.iter().find(|record| record.message == id);
        let why = why.and_then(|record| record.reason.as_deref());
        assert_eq!(why, Some("its conversation was not resumed"));
    }

    fn live_of(state: Shared, sessions: &Sessions) -> std::rc::Rc<crate::live::Live> {
        let live = state.0.with(|h| h.workspaces[0].sessions[0].live);
        sessions.live(live.unwrap()).unwrap()
    }

    fn claude_runs(live: &crate::live::Live, runs: bool) {
        let info = || crate::claude_session::ClaudeSessionInfo {
            id: "other".into(),
            name: None,
            resumed: None,
            derived: false,
            auto: false,
            inner: false,
        };
        *live.claude_slot().lock().unwrap() = runs.then(info);
    }

    /// The report stays after its Claude, and says nothing (#258).
    #[test]
    fn an_old_report_does_not_end_the_refusal_of_the_notice() {
        let home = Home::new();
        home.held("x");
        let (_window, state, sessions, id) = after_an_earlier_claude("notice");
        let live = live_of(state, &sessions);
        // So was that Claude started. It is older than the press.
        live.transport().write_user(b"claude\r").unwrap();
        state.1.update(|h| {
            h.resume_listed(&id, "x", &sessions);
            h.move_texts(&sessions);
        });
        let text_for = || state.0.with(|h| h.text_for(&id, &sessions));
        assert!(live.reports());
        assert!(state.0.with(|h| h.notice(&id).is_some()));
        assert_eq!(text_for(), TextFor::Refused(REFUSED));
        let dismiss = |is: bool| {
            state
                .1
                .update(|h| h.notices.get_mut(&id).unwrap().dismissed = is);
        };
        dismiss(true);
        assert_eq!(text_for(), TextFor::Goes);
        dismiss(false);
        assert_eq!(text_for(), TextFor::Refused(REFUSED));
        live.transport().write_user(b"l").unwrap();
        assert_eq!(text_for(), TextFor::Goes);
    }

    #[test]
    fn an_old_report_lets_no_text_into_the_shell_after_the_time() {
        crate::start_on_show::set_text_wait(Duration::from_millis(300));
        let _home = Home::new();
        let (_window, state, sessions, id) = after_an_earlier_claude("late");
        state.1.update(|h| {
            h.await_pressed(&id, &sessions);
            h.press_typed(&id);
        });
        std::thread::sleep(Duration::from_millis(400));
        state.1.update(|h| h.move_texts(&sessions));
        let text_for = || state.0.with(|h| h.text_for(&id, &sessions));
        assert_eq!(text_for(), TextFor::Refused(not_reported(None)));
        claude_runs(&live_of(state, &sessions), true);
        assert_eq!(text_for(), TextFor::Goes);
    }

    /// The tab has no id then (#258). Its notice only names the other tab
    /// (#291), and changes nothing here.
    #[test]
    fn a_tab_whose_conversation_another_tab_took_refuses_texts_until_it_is_used() {
        let home = Home::new();
        home.said("x");
        let bin = home.root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("prompt.sh"), "exec cat > /dev/null\n").unwrap();
        for end in ["claude", "keys", "exit"] {
            let tabs = vec![tab(Some("x"), None), tab(Some("x"), None)];
            let (_window, state, sessions) = open(rusterm(tabs), Some(bin.clone()));
            let id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
            state.1.update(|h| {
                h.start_tab(&id, None, &sessions);
                let pending = std::mem::take(&mut h.pending_resume);
                assert_eq!(pending.len(), 1);
                h.resume_confirmed(crate::resume_once::look(pending), &sessions);
                // One that comes just now does not make it forget the reason.
                h.hold_text(&id, held(1), &sessions);
                h.move_texts(&sessions);
            });
            state.0.with(|h| {
                assert!(!h.workspaces[0].sessions[0].has_conversation());
                assert!(h.notice(&id).is_some_and(|notice| notice.left));
            });
            let text_for = || state.0.with(|h| h.text_for(&id, &sessions));
            let refused = || match text_for() {
                TextFor::Refused(why) => why.contains("another tab has it"),
                _ => false,
            };
            assert!(refused(), "{:?}", text_for());
            assert!(!state.0.with(|h| h.texts_are_due(&sessions)));
            let live = live_of(state, &sessions);
            match end {
                "claude" => claude_runs(&live, true),
                "keys" => live.transport().write_user(b"l").unwrap(),
                _ => {
                    let shell = live.transport().pid().unwrap();
                    // SAFETY: a plain call. The shell is ours and not waited for.
                    unsafe { libc::kill(shell as libc::pid_t, libc::SIGKILL) };
                    let until = Instant::now() + Duration::from_secs(20);
                    while live.exit().is_none() {
                        assert!(Instant::now() < until, "it runs on");
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
            assert_eq!(text_for(), TextFor::Goes, "{end}");
        }
    }

    /// The notice of a conversation that the tab gave up is not about the one
    /// that it waits for (#291).
    #[test]
    fn a_text_waits_on_in_a_tab_that_gave_up_another_conversation() {
        let home = Home::new();
        let bin = home.root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("prompt.sh"), "exec cat > /dev/null\n").unwrap();
        let (_window, state, sessions) = open(rusterm(vec![tab(None, None)]), Some(bin));
        let id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        state.1.update(|h| {
            h.start_tab(&id, None, &sessions);
            let tab = &mut h.workspaces[0].sessions[0];
            tab.starting = None;
            tab.waiting_claude_session_id = Some("w".to_owned());
            let binding = h.profile.binding();
            h.note_left(&id, "x", &binding);
            h.await_claude(&id);
            h.awaited.get_mut(&id).unwrap().texts.push(held(1));
        });
        assert!(state.0.with(|h| h.notice(&id).is_some()));
        assert!(!state.0.with(|h| h.texts_are_due(&sessions)));
    }

    #[test]
    fn the_time_limit_ends_a_press_that_is_never_answered() {
        crate::start_on_show::set_text_wait(Duration::from_millis(300));
        let (_window, state, sessions, id) = after_an_earlier_claude("never");
        state.1.update(|h| {
            h.await_pressed(&id, &sessions);
            h.awaited.get_mut(&id).unwrap().texts.push(held(1));
        });
        std::thread::sleep(Duration::from_millis(400));
        state.1.update(|h| h.move_texts(&sessions));
        state.0.with(|h| {
            let awaits = h.awaited.get(&id).expect("taken for ready");
            assert!(awaits.texts.is_empty() && awaits.typing.is_none());
            assert!(!h.text_must_wait(&id));
        });
    }

    #[test]
    fn a_window_that_ends_says_which_texts_were_lost_and_not_what_they_said() {
        let mut shown = rusterm(vec![tab(Some("x"), None)]);
        let id = shown.workspaces[0].sessions[0].tab_id.clone();
        assert_eq!(shown.lost_texts(), [""; 0]);
        shown.await_claude(&id);
        assert_eq!(shown.lost_texts(), [""; 0]);
        let awaits = shown.awaited.get_mut(&id).unwrap();
        awaits.typing = Some(History::Has(1));
        awaits.texts.extend([2, 3].map(|number| Held {
            text: "secret".into(),
            enter: true,
            paste: false,
            target: None,
            history: History::Has(number),
        }));
        let waited = format!("a text for the tab {id} was not sent: the window has ended");
        let typed = format!("a text for the tab {id} may not have been sent: the window has ended");
        assert_eq!(shown.lost_texts(), [typed, waited.clone(), waited]);
    }

    const AGY_ID: &str = "11111111-2222-3333-4444-555555555555";
    const AGY_ID_ORDER: &str = "22222222-2222-3333-4444-555555555555";
    const AGY_ID_KEYS: &str = "33333333-2222-3333-4444-555555555555";
    const AGY_ID_OLD: &str = "44444444-2222-3333-4444-555555555555";
    const AGY_ID_TIMEOUT: &str = "55555555-2222-3333-4444-555555555555";

    fn agy_tab(id: &str) -> crate::Session {
        let mut session = tab(None, None);
        session.other_agent = Some(crate::other_agent::AgentSession::agy(id));
        session
    }

    fn seed_agy_conversation(home: &Home, id: &str) {
        let dir = home.root.join(".gemini/antigravity-cli/conversations");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.db"));
        std::fs::write(&path, "made up").unwrap();
    }

    /// A stand-in `agy` 1.6.5 that emits OSC 7501 `app=antigravity`, draws the
    /// measured input box, handles bracketed paste and Enter, and records each
    /// submitted message to `log`.
    fn write_fake_agy(bin: &std::path::Path, log: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        let script = format!(
            r#"#!/usr/bin/perl
use strict;
use warnings;
$| = 1;
my $log = '{log}';
my $bar = "\x{{2500}}" x 80;
sub draw {{
    my ($text) = @_;
    binmode(STDOUT, ':utf8');
    print "\x1b[2J\x1b[H\x1b[?2004h";
    if ($text eq '') {{
        print "$bar\r\n> \r\n$bar\r\n? for shortcuts\x1b[2;3H";
    }} else {{
        my @lines = split(/\n/, $text, -1);
        print "$bar\r\n";
        for my $i (0 .. $#lines) {{
            my $prefix = $i == 0 ? '> ' : '  ';
            print "$prefix$lines[$i]\r\n";
        }}
        print "$bar\r\n";
        my $row = 2 + $#lines;
        my $col = 3 + length($lines[-1]);
        print "\x1b[$row;${{col}}H";
    }}
}}
system('stty raw -echo 2>/dev/null');
print "\x1b]7501;app=antigravity:state=idle\x07";
draw('');
my $buf = '';
my $box = '';
while (1) {{
    my $chunk = '';
    my $n = sysread(STDIN, $chunk, 4096);
    last if !$n;
    $buf .= $chunk;
    while (length($buf)) {{
        if ($buf =~ s/^\x1b\[200~(.*?)\x1b\[201~//s) {{
            my $pasted = $1;
            $pasted =~ s/\r\n/\n/g;
            $pasted =~ s/\r/\n/g;
            $box .= $pasted;
            draw($box);
        }} elsif ($buf =~ /^\x1b\[200~/) {{
            last;
        }} elsif ($buf =~ s/^\r//) {{
            if (length($box)) {{
                open(my $fh, '>>', $log) or die $!;
                print $fh "$box\n---END---\n";
                close($fh);
                $box = '';
                print "\x1b]7501;app=antigravity:state=working\x07";
                draw('');
                print "\x1b]7501;app=antigravity:state=idle\x07";
            }}
        }} elsif ($buf =~ s/^\x03//) {{
            exit 0;
        }} elsif ($buf =~ s/^\x7f//) {{
            chop($box);
            draw($box);
        }} elsif ($buf =~ s/^(.)//s) {{
            $box .= $1;
            draw($box);
        }}
    }}
}}
"#,
            log = log.display()
        );
        let path = bin.join("agy");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn open_with_starts(
        shown: Rusterm,
        bin: std::path::PathBuf,
    ) -> (Harness, Shared, std::rc::Rc<Sessions>) {
        crate::resume_guard::tests::open_with(shown, Some(bin), |cx, state| {
            let (tx, rx) = cx.channel();
            cx.receive(rx, move |told| {
                if let Told::TextIsDone {
                    tab_id,
                    answer,
                    stop_rest,
                } = told
                {
                    state
                        .1
                        .update(|h| h.heard_of_text(&tab_id, &answer, stop_rest));
                }
            });
            state.1.update(|h| h.starts.tx = Some(tx));
        })
    }

    fn record_msg(id: u64, tab_id: &str, text: &str) -> u64 {
        let _ = id;
        // Stay above the small literal ids used by sibling unit tests in this
        // process (for example `held(1)`).
        let mut hub = crate::msg_hub().lock().unwrap();
        hub.next_id = hub.next_id.max(1000) + 1;
        let assigned = hub.next_id;
        hub.history.push_back(MsgRecord {
            profile_id: String::new(),
            id: assigned,
            from_session_id: None,
            from_tab_id: None,
            from_label: "tester".into(),
            tab_id: tab_id.to_owned(),
            to_session_id: None,
            to_name: None,
            workspace: "home".into(),
            message: text.to_owned(),
            status: "starting".into(),
            reason: None,
            outcome_unknown: false,
            sent_at_ms: 0,
        });
        assigned
    }

    fn history_of(id: u64) -> (String, Option<String>) {
        let hub = crate::msg_hub().lock().unwrap();
        let rec = hub.history.iter().find(|r| r.id == id).expect("history");
        (rec.status.clone(), rec.reason.clone())
    }

    fn pump_until(
        window: &mut Harness,
        state: Shared,
        sessions: &std::rc::Rc<Sessions>,
        limit: Duration,
        mut done: impl FnMut() -> bool,
    ) -> bool {
        let until = Instant::now() + limit;
        while Instant::now() < until {
            let pending = state.0.with(|h| !h.pending_resume.is_empty());
            if pending {
                let pending = {
                    let mut out = Vec::new();
                    state.1.update(|h| {
                        out = std::mem::take(&mut h.pending_resume);
                    });
                    out
                };
                let found = crate::resume_once::look(pending);
                state.1.update(|h| h.resume_confirmed(found, sessions));
            }
            if let Some(live) = state.0.with(|h| h.workspaces[0].sessions[0].live) {
                sessions.sync_claude(live);
                crate::apply_claude(state, sessions, live);
            }
            state.1.update(|h| h.settle_starts(sessions));
            if state.0.with(|h| h.texts_are_due(sessions)) {
                state.1.update(|h| h.move_texts(sessions));
            }
            window.take_wake(Duration::from_millis(20));
            window.draw();
            if done() {
                return true;
            }
        }
        false
    }

    #[test]
    fn a_held_message_for_an_agy_tab_is_delivered_after_agy_reports() {
        let home = Home::new();
        seed_agy_conversation(&home, AGY_ID);
        let bin = home.root.join("bin");
        let log = home.root.join("agy-got.log");
        std::fs::create_dir_all(&bin).unwrap();
        write_fake_agy(&bin, &log);
        let (mut window, state, sessions) = open_with_starts(rusterm(vec![agy_tab(AGY_ID)]), bin);
        let tab_id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        let msg_id = record_msg(0, &tab_id, "hello agy");
        state.1.update(|h| {
            h.hold_text(
                &tab_id,
                Held {
                    text: "hello agy".into(),
                    enter: true,
                    paste: false,
                    target: None,
                    history: History::Has(msg_id),
                },
                &sessions,
            );
        });
        let settled = pump_until(
            &mut window,
            state,
            &sessions,
            Duration::from_secs(20),
            || history_of(msg_id).0 != "starting",
        );
        let diag = state.0.with(|h| {
            let tab = &h.workspaces[0].sessions[0];
            let live = tab.live.and_then(|id| sessions.live(id));
            let screen = live.as_ref().map(|l| l.transport().tail_lines(20));
            let status = live.as_ref().and_then(|l| l.status());
            format!(
                "program={:?} reported={} runs_agy={} waiting_agy={:?} notice={:?} \
                 pending={} awaits={} due={} status={:?} screen={:?}",
                tab.program,
                tab.reported,
                tab.runs_agy(),
                tab.waiting_agy(),
                h.notice(&tab_id).map(|n| &n.state),
                h.pending_resume.len(),
                h.awaited.contains_key(&tab_id),
                h.texts_are_due(&sessions),
                status,
                screen,
            )
        });
        assert!(
            settled,
            "message stayed in starting: {:?}; {diag}",
            history_of(msg_id)
        );
        assert_eq!(history_of(msg_id), ("delivered".into(), None));
        let got = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(got, "hello agy\n---END---\n");
    }

    #[test]
    fn two_held_messages_for_an_agy_tab_keep_their_order() {
        let home = Home::new();
        seed_agy_conversation(&home, AGY_ID_ORDER);
        let bin = home.root.join("bin");
        let log = home.root.join("agy-order.log");
        std::fs::create_dir_all(&bin).unwrap();
        write_fake_agy(&bin, &log);
        let (mut window, state, sessions) =
            open_with_starts(rusterm(vec![agy_tab(AGY_ID_ORDER)]), bin);
        let tab_id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        let first = record_msg(0, &tab_id, "first");
        let second = record_msg(0, &tab_id, "second");
        state.1.update(|h| {
            for (msg_id, text) in [(first, "first"), (second, "second")] {
                h.hold_text(
                    &tab_id,
                    Held {
                        text: text.into(),
                        enter: true,
                        paste: false,
                        target: None,
                        history: History::Has(msg_id),
                    },
                    &sessions,
                );
            }
        });
        let settled = pump_until(
            &mut window,
            state,
            &sessions,
            Duration::from_secs(25),
            || history_of(first).0 != "starting" && history_of(second).0 != "starting",
        );
        assert!(
            settled,
            "first={:?} second={:?}",
            history_of(first),
            history_of(second)
        );
        assert_eq!(history_of(first), ("delivered".into(), None));
        assert_eq!(history_of(second), ("delivered".into(), None));
        let got = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(got, "first\n---END---\nsecond\n---END---\n");
    }

    #[test]
    fn held_keys_without_enter_for_an_agy_tab_are_delivered() {
        let home = Home::new();
        seed_agy_conversation(&home, AGY_ID_KEYS);
        let bin = home.root.join("bin");
        let log = home.root.join("agy-keys.log");
        std::fs::create_dir_all(&bin).unwrap();
        write_fake_agy(&bin, &log);
        let (mut window, state, sessions) =
            open_with_starts(rusterm(vec![agy_tab(AGY_ID_KEYS)]), bin);
        let tab_id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        let msg_id = record_msg(0, &tab_id, "draft");
        state.1.update(|h| {
            h.hold_text(
                &tab_id,
                Held {
                    text: "draft".into(),
                    enter: false,
                    paste: false,
                    target: None,
                    history: History::Has(msg_id),
                },
                &sessions,
            );
        });
        let settled = pump_until(
            &mut window,
            state,
            &sessions,
            Duration::from_secs(20),
            || history_of(msg_id).0 != "starting",
        );
        assert!(settled, "keys stayed in starting");
        assert_eq!(history_of(msg_id), ("delivered".into(), None));
        // `agent::keys` returns as soon as the bytes are written to the PTY
        // master, before the fake `agy` process echoes and redraws them onto
        // the terminal screen. Wait for the exact draft line, then send a
        // harmless trailing key and wait for it to appear so we know `fake_agy`
        // has processed everything before it (including any accidental Enter)
        // before asserting that nothing was submitted.
        let has_line = |expected: &str| {
            state.0.with(|h| {
                let live = h.workspaces[0].sessions[0].live.unwrap();
                sessions
                    .live(live)
                    .unwrap()
                    .transport()
                    .tail_lines(20)
                    .iter()
                    .any(|line| line.trim_end() == expected)
            })
        };
        let drawn = pump_until(
            &mut window,
            state,
            &sessions,
            Duration::from_secs(5),
            || has_line("> draft"),
        );
        let screen = state.0.with(|h| {
            let live = h.workspaces[0].sessions[0].live.unwrap();
            sessions.live(live).unwrap().transport().tail_lines(20)
        });
        assert!(drawn, "draft is not in the input box: {screen:?}");
        live_of(state, &sessions)
            .transport()
            .write_user(b"!")
            .unwrap();
        let flushed = pump_until(
            &mut window,
            state,
            &sessions,
            Duration::from_secs(5),
            || has_line("> draft!"),
        );
        let screen_after = state.0.with(|h| {
            let live = h.workspaces[0].sessions[0].live.unwrap();
            sessions.live(live).unwrap().transport().tail_lines(20)
        });
        assert!(
            flushed,
            "trailing marker did not appear after draft: {screen_after:?}"
        );
        // No Enter was pressed, so nothing was submitted.
        assert!(!log.exists());
    }

    /// An old `antigravity` `done` report left in the shell must not make the
    /// tab ready, must deliver 0 bytes to the shell, and once the new `agy`
    /// starts with its conversation lock, must deliver the message exactly once.
    #[test]
    fn an_old_agy_report_does_not_make_a_pressed_tab_ready_or_block_the_new_one() {
        let home = Home::new();
        let bin = home.root.join("bin");
        let agy_log = home.root.join("old-new-agy.log");
        std::fs::create_dir_all(&bin).unwrap();
        write_fake_agy(&bin, &agy_log);
        // No `prompt.sh`, so `/bin/sh` runs interactively with real job
        // control: `old_report` exits leaving a stale report, and `agy` later
        // runs in its own foreground job (`pgid != 0`).
        let old_report = bin.join("old_report");
        std::fs::write(
            &old_report,
            "#!/bin/sh\nprintf '\\033]7501;state=done:app=antigravity\\007'\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&old_report, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (mut window, state, sessions) =
            open_with_starts(rusterm(vec![agy_tab(AGY_ID_OLD)]), bin);
        let id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        state.1.update(|h| {
            h.start_tab(&id, None, &sessions);
            h.pending_resume.clear();
            let tab = &mut h.workspaces[0].sessions[0];
            tab.starting = None;
            tab.typed_agy();
        });
        let live = live_of(state, &sessions);
        live.transport().write_user(b"old_report\r").unwrap();
        let until = Instant::now() + Duration::from_secs(30);
        while !state.0.with(|h| h.workspaces[0].sessions[0].reported) {
            assert!(Instant::now() < until, "no old report");
            if let Some(live) = state.0.with(|h| h.workspaces[0].sessions[0].live) {
                crate::apply_claude(state, &sessions, live);
            }
            window.draw();
            std::thread::sleep(Duration::from_millis(20));
        }
        let msg_id = record_msg(0, &id, "after old report");
        state.1.update(|h| {
            h.await_pressed(&id, &sessions);
            h.awaited.get_mut(&id).unwrap().texts.push(Held {
                text: "after old report".into(),
                enter: true,
                paste: false,
                target: Some(Program::Agy),
                history: History::Has(msg_id),
            });
            h.press_typed(&id);
            h.move_texts(&sessions);
        });
        assert_eq!(state.0.with(|h| h.text_for(&id, &sessions)), TextFor::Waits);
        assert!(!state.0.with(|h| h.texts_are_due(&sessions)));
        let before_screen = live.transport().tail_lines(20).join("\n");
        assert!(
            !before_screen.contains("after old report"),
            "shell got held text: {before_screen:?}"
        );

        // Now start the new fake agy in its own foreground job and wait until
        // it emits its own idle report before marking its lock observed.
        live.transport().write_user(b"agy\r").unwrap();
        let wait_new = Instant::now() + Duration::from_secs(10);
        while !live
            .transport()
            .program_status()
            .1
            .is_some_and(|s| s.state == crate::terminal::State::Idle)
        {
            assert!(Instant::now() < wait_new, "new agy never reported idle");
            std::thread::sleep(Duration::from_millis(20));
        }
        live.agy_slot().lock().unwrap().look =
            crate::agy_scan::Look::Conversation(AGY_ID_OLD.to_owned());
        state.1.update(|h| {
            let tab = &mut h.workspaces[0].sessions[0];
            tab.typed_agy();
        });
        let settled = pump_until(
            &mut window,
            state,
            &sessions,
            Duration::from_secs(15),
            || history_of(msg_id).0 != "starting",
        );
        let diag = state.0.with(|h| {
            let tab = &h.workspaces[0].sessions[0];
            let live = tab.live.and_then(|id| sessions.live(id));
            let screen = live.as_ref().map(|l| l.transport().tail_lines(20));
            let status = live.as_ref().and_then(|l| l.status());
            let prompt = live.as_ref().map(|l| l.transport().prompt());
            let agy = std::fs::read_to_string(&agy_log).unwrap_or_default();
            format!(
                "program={:?} reported={} awaits={} due={} status={status:?} prompt={prompt:?} \
                 agy={agy:?} screen={screen:?}",
                tab.program,
                tab.reported,
                h.awaited.contains_key(&id),
                h.texts_are_due(&sessions),
            )
        });
        assert!(
            settled,
            "message stayed in starting: {:?}; {diag}",
            history_of(msg_id)
        );
        assert_eq!(history_of(msg_id), ("delivered".into(), None));
        assert_eq!(
            std::fs::read_to_string(&agy_log).unwrap_or_default(),
            "after old report\n---END---\n"
        );
    }

    #[test]
    fn a_timeout_for_an_agy_tab_names_agy() {
        crate::start_on_show::set_text_wait(Duration::from_millis(300));
        let home = Home::new();
        let bin = home.root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("prompt.sh"), "exec cat > /dev/null\n").unwrap();
        let (_window, state, sessions) = open(rusterm(vec![agy_tab(AGY_ID_TIMEOUT)]), Some(bin));
        let id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        let msg_id = record_msg(0, &id, "never");
        state.1.update(|h| {
            h.start_tab(&id, None, &sessions);
            h.awaited.get_mut(&id).unwrap().texts.push(Held {
                text: "never".into(),
                enter: true,
                paste: false,
                target: None,
                history: History::Has(msg_id),
            });
        });
        std::thread::sleep(Duration::from_millis(400));
        state.1.update(|h| h.move_texts(&sessions));
        let (status, reason) = history_of(msg_id);
        assert_eq!(status, "failed");
        assert_eq!(reason.as_deref(), Some("agy was not ready in time"));
        assert_eq!(
            state.0.with(|h| h.text_for(&id, &sessions)),
            TextFor::Refused("agy has not reported in this tab; look at it first")
        );
    }

    /// Item 1: when Rusterm itself types a resume line (bumping `user_input_seq`)
    /// and the agent is missing, message B must still be refused and never reach
    /// the shell unless the user actually typed something or a new agent reports.
    fn missing_agent_resume_keeps_refusal(kind: Program) {
        let home = Home::new();
        let bin = home.root.join("bin");
        let shell_log = home.root.join("shell-got.log");
        std::fs::create_dir_all(&bin).unwrap();
        let script = format!(
            "stty raw -echo\n\
             printf '\\033]133;A\\007$ \\033]133;B\\007\\033[?2004h'\n\
             exec cat >> '{}'\n",
            shell_log.display()
        );
        std::fs::write(bin.join("prompt.sh"), script).unwrap();
        let initial = match kind {
            Program::Agy => agy_tab("66666666-2222-3333-4444-555555555555"),
            _ => tab(Some("missing-claude"), None),
        };
        let (_window, state, sessions) = open(rusterm(vec![initial]), Some(bin));
        let id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        state.1.update(|h| {
            h.start_tab(&id, None, &sessions);
            h.await_pressed(&id, &sessions);
        });
        let live = live_of(state, &sessions);
        let until = Instant::now() + Duration::from_secs(10);
        while live.transport().prompt() != crate::terminal::Prompt::Ready {
            assert!(Instant::now() < until, "no ready prompt");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Simulate Rusterm itself typing the resume command (which increments
        // `user_input_seq` from 0 to 1) for a program that does not exist.
        let line = match kind {
            Program::Agy => "agy --no-server --conversation 66666666-2222-3333-4444-555555555555\r",
            _ => "claude --resume missing-claude\r",
        };
        let (tx, rx) = std::sync::mpsc::channel();
        live.type_untouched(
            line.into(),
            0,
            Box::new(move |ok| {
                let _ = tx.send(ok);
            }),
        );
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        let wait_log = Instant::now() + Duration::from_secs(5);
        let mut before = String::new();
        while Instant::now() < wait_log {
            before = std::fs::read_to_string(&shell_log).unwrap_or_default();
            if before.contains(line.trim_end()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(before.contains(line.trim_end()), "{before:?}");
        state.1.update(|h| {
            h.workspaces[0].sessions[0].starting = None;
            h.press_typed(&id);
            h.press_failed(&id);
            if kind == Program::Agy {
                h.workspaces[0].sessions[0].other_agent = None;
            } else {
                h.workspaces[0].sessions[0].claude_session_id = None;
                h.workspaces[0].sessions[0].waiting_claude_session_id = None;
            }
            // Message A fails because the conversation was not resumed.
            h.awaited.get_mut(&id).unwrap().texts.push(held(1010));
            h.move_texts(&sessions);
        });
        // Without touching the keyboard, message B must still be refused so the
        // shell receives 0 additional bytes.
        let fate = state.0.with(|h| h.text_for(&id, &sessions));
        assert!(
            matches!(fate, TextFor::Refused(_)),
            "{kind:?}: expected Refused, got {fate:?}"
        );
        let after = std::fs::read_to_string(&shell_log).unwrap_or_default();
        assert_eq!(after, before, "{kind:?}: shell got unexpected bytes");
    }

    #[test]
    fn a_missing_agy_resume_line_does_not_unlock_refusal_for_shell() {
        missing_agent_resume_keeps_refusal(Program::Agy);
    }

    #[test]
    fn a_missing_claude_resume_line_does_not_unlock_refusal_for_shell() {
        missing_agent_resume_keeps_refusal(Program::Claude);
    }

    /// Item 3: a message held for `agy` must fail if the tab switches to Claude
    /// while waiting, and never be delivered to the other agent.
    #[test]
    fn a_held_message_for_agy_fails_if_the_tab_switches_to_claude() {
        let home = Home::new();
        let bin = home.root.join("bin");
        let log = home.root.join("claude-got.log");
        std::fs::create_dir_all(&bin).unwrap();
        let script = format!(
            "stty raw -echo\n\
             printf '\\033]7501;state=idle:app=claude-code\\033\\\\'\n\
             printf '\\033[?2004h\\xe2\\x94\\x80\\xe2\\x94\\x80\\xe2\\x94\\x80\\r\\n\\xe2\\x9d\\xaf \\r\\n\\xe2\\x94\\x80\\xe2\\x94\\x80\\xe2\\x94\\x80\\x1b[2;3H'\n\
             exec cat >> '{}'\n",
            log.display()
        );
        std::fs::write(bin.join("prompt.sh"), script).unwrap();
        let (mut window, state, sessions) = open_with_starts(
            rusterm(vec![agy_tab("77777777-2222-3333-4444-555555555555")]),
            bin,
        );
        let tab_id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        let msg_id = record_msg(0, &tab_id, "for agy only");
        state.1.update(|h| {
            h.hold_text(
                &tab_id,
                Held {
                    text: "for agy only".into(),
                    enter: true,
                    paste: false,
                    target: None,
                    history: History::Has(msg_id),
                },
                &sessions,
            );
            // Drop the pending agy resume check so it does not create a notice
            // before the tab switches to Claude.
            h.pending_resume.clear();
            let tab = &mut h.workspaces[0].sessions[0];
            tab.other_agent = None;
            tab.program = Program::Claude;
            tab.claude_session_id = Some("switched-claude".into());
        });
        let settled = pump_until(
            &mut window,
            state,
            &sessions,
            Duration::from_secs(10),
            || history_of(msg_id).0 != "starting",
        );
        assert!(settled, "stayed in starting");
        let (status, reason) = history_of(msg_id);
        assert_eq!(status, "failed", "reason={reason:?}");
        assert!(
            reason.as_deref().is_some_and(|r| r.contains("changed")),
            "unexpected reason: {reason:?}"
        );
        let got = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            !got.contains("for agy only"),
            "Claude got agy message: {got:?}"
        );
    }

    /// Item 3 (reverse): a message held for Claude must fail if the tab switches
    /// to `agy` while waiting.
    #[test]
    fn a_held_message_for_claude_fails_if_the_tab_switches_to_agy() {
        let home = Home::new();
        let bin = home.root.join("bin");
        let log = home.root.join("agy-switched.log");
        std::fs::create_dir_all(&bin).unwrap();
        write_fake_agy(&bin, &log);
        std::fs::write(
            bin.join("prompt.sh"),
            format!("#!/bin/sh\nexec {}/agy\n", bin.display()),
        )
        .unwrap();
        let (mut window, state, sessions) =
            open_with_starts(rusterm(vec![tab(Some("claude-first"), None)]), bin);
        let tab_id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        let msg_id = record_msg(0, &tab_id, "for claude only");
        state.1.update(|h| {
            h.hold_text(
                &tab_id,
                Held {
                    text: "for claude only".into(),
                    enter: true,
                    paste: false,
                    target: None,
                    history: History::Has(msg_id),
                },
                &sessions,
            );
            // While waiting, the tab switches to agy.
            let tab = &mut h.workspaces[0].sessions[0];
            tab.claude_session_id = None;
            tab.other_agent = Some(crate::other_agent::AgentSession::agy(
                "88888888-2222-3333-4444-555555555555",
            ));
            tab.typed_agy();
        });
        let settled = pump_until(
            &mut window,
            state,
            &sessions,
            Duration::from_secs(10),
            || history_of(msg_id).0 != "starting",
        );
        assert!(settled, "stayed in starting");
        let (status, reason) = history_of(msg_id);
        assert_eq!(status, "failed", "reason={reason:?}");
        assert!(
            reason.as_deref().is_some_and(|r| r.contains("changed")),
            "unexpected reason: {reason:?}"
        );
        assert!(!log.exists(), "agy got Claude message");
    }

    /// Review-2 item 1: after `agy` reports `blocked/auth` (so `type_next` sets
    /// `awaits.ready = true`) and then exits back to the shell without anyone
    /// typing, `WillNotCome` must still leave a refusal so message B never goes
    /// into the shell.
    #[test]
    fn will_not_come_after_blocked_auth_leaves_refusal() {
        let home = Home::new();
        let bin = home.root.join("bin");
        let shell_log = home.root.join("auth-shell.log");
        std::fs::create_dir_all(&bin).unwrap();
        let script = format!(
            "stty raw -echo\n\
             printf '\\033]7501;state=blocked:kind=auth:app=antigravity\\033\\\\'\n\
             exec cat >> '{}'\n",
            shell_log.display()
        );
        std::fs::write(bin.join("prompt.sh"), script).unwrap();
        let (mut window, state, sessions) = open_with_starts(
            rusterm(vec![agy_tab("12121212-2222-3333-4444-555555555555")]),
            bin,
        );
        let id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        state.1.update(|h| {
            h.start_tab(&id, None, &sessions);
            h.pending_resume.clear();
            let tab = &mut h.workspaces[0].sessions[0];
            tab.starting = None;
            tab.typed_agy();
        });
        let until = Instant::now() + Duration::from_secs(10);
        while !state.0.with(|h| h.workspaces[0].sessions[0].reported) {
            if Instant::now() >= until {
                let live = live_of(state, &sessions);
                panic!(
                    "no auth report: cached={:?} transport={:?} screen={:?}",
                    live.status(),
                    live.transport().program_status(),
                    live.transport().tail_lines(10)
                );
            }
            if let Some(live) = state.0.with(|h| h.workspaces[0].sessions[0].live) {
                crate::apply_claude(state, &sessions, live);
            }
            window.draw();
            std::thread::sleep(Duration::from_millis(20));
        }
        // Mark `awaits.ready = true` (as after `type_next` ran on blocked/auth)
        // and simulate agy ending back to the plain shell.
        state.1.update(|h| {
            let awaits = h.awaited.get_mut(&id).unwrap();
            awaits.ready = true;
            let tab = &mut h.workspaces[0].sessions[0];
            tab.program = Program::Shell;
            tab.other_agent = None;
            h.move_texts(&sessions);
        });
        let fate = state.0.with(|h| h.text_for(&id, &sessions));
        assert!(
            matches!(fate, TextFor::Refused(_)),
            "expected Refused after WillNotCome, got {fate:?}"
        );
        assert_eq!(std::fs::read_to_string(&shell_log).unwrap_or_default(), "");
    }

    /// Review-2 item 6: drives the real `resume_confirmed` -> `agy_is_checked`
    /// -> `Found::AgySent { typed: true }` path (`resume_once.rs`). Because user
    /// keys are counted separately from `user_input_seq`, the typed resume line
    /// never unlocks the refusal.
    #[test]
    fn a_resume_once_agy_line_does_not_unlock_refusal_for_shell() {
        let agy_id = "34343434-2222-3333-4444-555555555555";
        let home = Home::new();
        seed_agy_conversation(&home, agy_id);
        let bin = home.root.join("bin");
        let shell_log = home.root.join("ro-shell.log");
        std::fs::create_dir_all(&bin).unwrap();
        let script = format!(
            "stty raw -echo\n\
             printf '\\033]133;A\\007$ \\033]133;B\\007\\033[?2004h'\n\
             exec cat >> '{}'\n",
            shell_log.display()
        );
        std::fs::write(bin.join("prompt.sh"), script).unwrap();
        let (_window, state, sessions) = open(rusterm(vec![agy_tab(agy_id)]), Some(bin));
        let id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        state.1.update(|h| {
            h.start_tab(&id, None, &sessions);
        });
        let live = live_of(state, &sessions);
        let until = Instant::now() + Duration::from_secs(10);
        while live.transport().prompt() != crate::terminal::Prompt::Ready {
            assert!(Instant::now() < until, "no ready prompt");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Run the real resume_once flow so `agy_is_checked` receives
        // `Found::AgySent { typed: true }`, which never increments `user_keys`.
        let mut pending = Vec::new();
        state
            .1
            .update(|h| pending = std::mem::take(&mut h.pending_resume));
        let found = crate::resume_once::look(pending);
        state.1.update(|h| h.resume_confirmed(found, &sessions));
        let expected_line = format!("agy --no-server --conversation {agy_id}");
        let wait_log = Instant::now() + Duration::from_secs(5);
        let mut before = String::new();
        while Instant::now() < wait_log {
            before = std::fs::read_to_string(&shell_log).unwrap_or_default();
            if before.contains(&expected_line) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(before.contains(&expected_line), "{before:?}");
        // Wait for the typed callback (`Found::AgySent { typed: true }`) to run.
        let wait_seq = Instant::now() + Duration::from_secs(5);
        while live.transport().user_input_seq() == 0 {
            assert!(
                Instant::now() < wait_seq,
                "user_input_seq never incremented"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        state.1.update(|h| {
            let tab = &mut h.workspaces[0].sessions[0];
            tab.starting = None;
            tab.other_agent = None;
            h.awaited.get_mut(&id).unwrap().texts.push(held(1020));
            h.move_texts(&sessions);
        });
        let fate = state.0.with(|h| h.text_for(&id, &sessions));
        assert!(
            matches!(fate, TextFor::Refused(_)),
            "expected Refused after resume_once typed agy line, got {fate:?}"
        );
        let after = std::fs::read_to_string(&shell_log).unwrap_or_default();
        assert_eq!(after, before, "shell got unexpected bytes after refusal");
    }

    /// Item 3: a cached `agy` conversation lock from an earlier run must not
    /// unlock a refusal when the shell is in front and only the old report
    /// stays on screen.
    #[test]
    fn a_stale_cached_agy_lock_does_not_unlock_refusal_after_old_report() {
        let home = Home::new();
        let bin = home.root.join("bin");
        let shell_log = home.root.join("stale-lock-shell.log");
        std::fs::create_dir_all(&bin).unwrap();
        let script = format!(
            "stty raw -echo\n\
             printf '\\033]7501;state=done:app=antigravity\\033\\\\'\n\
             exec cat >> '{}'\n",
            shell_log.display()
        );
        std::fs::write(bin.join("prompt.sh"), script).unwrap();
        let (mut window, state, sessions) = open_with_starts(
            rusterm(vec![agy_tab("56565656-2222-3333-4444-555555555555")]),
            bin,
        );
        let id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        state.1.update(|h| {
            h.start_tab(&id, None, &sessions);
            h.pending_resume.clear();
            let tab = &mut h.workspaces[0].sessions[0];
            tab.starting = None;
            tab.typed_agy();
        });
        let until = Instant::now() + Duration::from_secs(10);
        while !state.0.with(|h| h.workspaces[0].sessions[0].reported) {
            assert!(Instant::now() < until, "no stale report");
            if let Some(live) = state.0.with(|h| h.workspaces[0].sessions[0].live) {
                crate::apply_claude(state, &sessions, live);
            }
            window.draw();
            std::thread::sleep(Duration::from_millis(20));
        }
        let live = live_of(state, &sessions);
        // Simulate a stale cached conversation lock left over from before the
        // shell returned to the foreground.
        live.agy_slot().lock().unwrap().look =
            crate::agy_scan::Look::Conversation("56565656-2222-3333-4444-555555555555".to_owned());
        state.1.update(|h| {
            h.await_pressed(&id, &sessions);
            h.press_typed(&id);
            h.press_failed(&id);
            h.awaited.get_mut(&id).unwrap().texts.push(held(1030));
            h.move_texts(&sessions);
        });
        // While awaited, the stale cached lock must not mark the tab Ready or
        // start typing `held(1030)` into the shell.
        state.0.with(|h| {
            assert!(
                !h.texts_are_due(&sessions),
                "stale cached agy lock became due"
            );
            assert!(
                h.awaited.get(&id).unwrap().typing.is_none(),
                "stale cached agy lock started typing"
            );
            assert_eq!(h.text_for(&id, &sessions), TextFor::Waits);
        });
        // Once a refusal with `old_report = true` is active while `tab.program`
        // is still `Agy`, the stale cached lock must not lift the refusal.
        let old_job = live.status().and_then(|s| s.job);
        let live_id = live_of_id(state);
        state.1.update(|h| {
            h.awaited.remove(&id);
            h.refusals.insert(
                id.clone(),
                Refusal {
                    live: live_id,
                    why: NOT_RESUMED,
                    user_keys_before: 0,
                    old_report: true,
                    old_job,
                },
            );
        });
        let fate = state.0.with(|h| h.text_for(&id, &sessions));
        assert!(
            matches!(fate, TextFor::Refused(_)),
            "stale cached agy lock unlocked refusal: {fate:?}"
        );
        assert_eq!(std::fs::read_to_string(&shell_log).unwrap_or_default(), "");
    }

    fn live_of_id(state: Shared) -> SessionId {
        state.0.with(|h| h.workspaces[0].sessions[0].live.unwrap())
    }

    /// Item 4: even when Rusterm's own `type_untouched` runs before
    /// `move_texts` creates the refusal (without touching `press_typed`), the
    /// resume line must never count as user input or lift a refusal. A real
    /// user key still must.
    #[test]
    fn a_resume_line_typed_without_own_writes_does_not_lift_refusal() {
        let agy_id = "78787878-2222-3333-4444-555555555555";
        let home = Home::new();
        let bin = home.root.join("bin");
        let shell_log = home.root.join("no-own-writes-shell.log");
        std::fs::create_dir_all(&bin).unwrap();
        let script = format!(
            "stty raw -echo\n\
             printf '\\033]133;A\\007$ \\033]133;B\\007\\033[?2004h'\n\
             exec cat >> '{}'\n",
            shell_log.display()
        );
        std::fs::write(bin.join("prompt.sh"), script).unwrap();
        let (_window, state, sessions) = open(rusterm(vec![agy_tab(agy_id)]), Some(bin));
        let id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        state.1.update(|h| {
            h.start_tab(&id, None, &sessions);
            h.pending_resume.clear();
            h.await_pressed(&id, &sessions);
        });
        let live = live_of(state, &sessions);
        let until = Instant::now() + Duration::from_secs(10);
        while live.transport().prompt() != crate::terminal::Prompt::Ready {
            assert!(Instant::now() < until, "no ready prompt");
            std::thread::sleep(Duration::from_millis(20));
        }
        let line = format!("agy --no-server --conversation {agy_id}\r");
        let (tx, rx) = std::sync::mpsc::channel();
        live.type_untouched(
            line,
            0,
            Box::new(move |ok| {
                let _ = tx.send(ok);
            }),
        );
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        // Intentionally do NOT call `press_typed` before `move_texts` creates
        // the refusal.
        state.1.update(|h| {
            h.workspaces[0].sessions[0].starting = None;
            h.workspaces[0].sessions[0].other_agent = None;
            h.press_failed(&id);
            h.awaited.get_mut(&id).unwrap().texts.push(held(1040));
            h.move_texts(&sessions);
        });
        let fate = state.0.with(|h| h.text_for(&id, &sessions));
        assert!(
            matches!(fate, TextFor::Refused(_)),
            "resume line typed by Rusterm lifted refusal: {fate:?}"
        );
        // One real user keypress must still lift the refusal.
        live.transport().write_user(b"l").unwrap();
        assert_eq!(state.0.with(|h| h.text_for(&id, &sessions)), TextFor::Goes);
    }

    /// Finding 5: when `agy` has ended and `tab.other_agent` is cleared back to
    /// `Program::Shell`, the failure reason must still name `agy` (not Claude).
    #[test]
    fn after_agy_ends_failure_reason_names_agy_not_claude() {
        let agy_id = "90909090-2222-3333-4444-555555555555";
        let home = Home::new();
        let bin = home.root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("prompt.sh"), "exec cat > /dev/null\n").unwrap();
        let (_window, state, sessions) = open(rusterm(vec![agy_tab(agy_id)]), Some(bin));
        let id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        let msg_agy = record_msg(0, &id, "after agy ends");
        let msg_codex = record_msg(0, &id, "pinned to codex");
        state.1.update(|h| {
            h.hold_text(
                &id,
                Held {
                    text: "after agy ends".into(),
                    enter: true,
                    paste: false,
                    target: None,
                    history: History::Has(msg_agy),
                },
                &sessions,
            );
            h.hold_text(
                &id,
                Held {
                    text: "pinned to codex".into(),
                    enter: true,
                    paste: false,
                    target: Some(Program::Codex),
                    history: History::Has(msg_codex),
                },
                &sessions,
            );
            h.pending_resume.clear();
            let awaits = h.awaited.get_mut(&id).unwrap();
            awaits.ready = true;
            let tab = &mut h.workspaces[0].sessions[0];
            tab.starting = None;
            tab.program = Program::Shell;
            tab.other_agent = None;
            h.move_texts(&sessions);
        });
        assert_eq!(
            history_of(msg_agy),
            ("failed".into(), Some("agy has ended".into()))
        );
        assert_eq!(
            history_of(msg_codex),
            ("failed".into(), Some("codex has ended".into()))
        );
    }

    /// Finding 5 & 6: goes through `held_text::type_next()` (which builds
    /// `For::Agent(Program::Agy)`) and verifies `Why::Ended` during delivery
    /// names `agy` instead of generic "the program has ended".
    #[test]
    fn why_ended_during_agy_delivery_names_agy() {
        let agy_id = "91919191-2222-3333-4444-555555555555";
        let home = Home::new();
        let bin = home.root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // No `exec`, so `sh` (`Front::Shell`) stays in front while emitting a
        // stale `antigravity` idle report — `deliver_agent` returns `Why::Ended`.
        let script = "stty raw -echo\n\
             printf '\\033]7501;app=antigravity:state=idle\\007'\n\
             sleep 30\n";
        std::fs::write(bin.join("prompt.sh"), script).unwrap();
        let (mut window, state, sessions) = open_with_starts(rusterm(vec![agy_tab(agy_id)]), bin);
        let id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        let msg_id = record_msg(0, &id, "delivered into ended agy");
        state.1.update(|h| {
            h.hold_text(
                &id,
                Held {
                    text: "delivered into ended agy".into(),
                    enter: true,
                    paste: false,
                    target: None,
                    history: History::Has(msg_id),
                },
                &sessions,
            );
            h.pending_resume.clear();
            let tab = &mut h.workspaces[0].sessions[0];
            tab.starting = None;
            tab.typed_agy();
        });
        let settled = pump_until(
            &mut window,
            state,
            &sessions,
            Duration::from_secs(5),
            || history_of(msg_id).0 != "starting",
        );
        let diag = state.0.with(|h| {
            let tab = &h.workspaces[0].sessions[0];
            let live = tab.live.and_then(|id| sessions.live(id));
            let prompt = live.as_ref().map(|l| l.transport().prompt());
            let status = live.as_ref().and_then(|l| l.status());
            format!(
                "program={:?} reported={} runs_agy={} awaits={} typing={} prompt={prompt:?} status={status:?}",
                tab.program,
                tab.reported,
                tab.runs_agy(),
                h.awaited.contains_key(&id),
                h.awaited.get(&id).is_some_and(|a| a.typing.is_some()),
            )
        });
        assert!(
            settled,
            "stayed in starting: {:?}; {diag}",
            history_of(msg_id)
        );
        assert_eq!(
            history_of(msg_id),
            (
                "failed".into(),
                Some(
                    "agy has ended or could not be confirmed in front, or the tab was closed"
                        .into()
                )
            )
        );
    }

    /// Finding 6: a message held while a closed `agy` tab is being reopened
    /// stays held and is delivered once the reopened `agy` reports ready.
    #[test]
    fn a_held_message_during_agy_tab_reopen_is_delivered() {
        let agy_id = "92929292-2222-3333-4444-555555555555";
        let home = Home::new();
        seed_agy_conversation(&home, agy_id);
        let bin = home.root.join("bin");
        let log = home.root.join("agy-reopen.log");
        std::fs::create_dir_all(&bin).unwrap();
        write_fake_agy(&bin, &log);
        let (mut window, state, sessions) = open_with_starts(rusterm(vec![tab(None, None)]), bin);
        let closed_session = agy_tab(agy_id);
        let tab_id = closed_session.tab_id.clone();
        let msg_id = record_msg(0, &tab_id, "hello reopened agy");
        let closing = crate::Reopening {
            entry: crate::ClosedTab {
                workspace_name: "home".into(),
                workspace_folder: None,
                tab_index: 1,
                session: closed_session.clone(),
                closed_at: Instant::now(),
            },
            at: 0,
            workspace: 0,
            revived: false,
        };
        state.1.update(|h| {
            h.begin_reopening(&closing);
            assert!(h.reopens_a_conversation(&tab_id));
            h.hold_text(
                &tab_id,
                Held {
                    text: "hello reopened agy".into(),
                    enter: true,
                    paste: false,
                    target: None,
                    history: History::Has(msg_id),
                },
                &sessions,
            );
            assert!(h.text_must_wait(&tab_id));
            assert_eq!(
                h.awaited
                    .get(&tab_id)
                    .and_then(|a| a.texts.first())
                    .and_then(|t| t.target),
                Some(Program::Agy)
            );
            // Finish placing the reopened tab in the workspace and start it.
            h.workspaces[0].sessions.push(closed_session);
            h.end_reopening(&tab_id);
            h.start_tab(&tab_id, None, &sessions);
        });
        let settled = pump_until_tab(
            &mut window,
            state,
            &sessions,
            1,
            Duration::from_secs(20),
            || history_of(msg_id).0 != "starting",
        );
        assert!(settled, "reopened agy message stayed in starting");
        assert_eq!(history_of(msg_id), ("delivered".into(), None));
        assert_eq!(
            std::fs::read_to_string(&log).unwrap_or_default(),
            "hello reopened agy\n---END---\n"
        );
    }

    /// A stand-in `agy` that appends `?` when drawing a pasted message so
    /// `deliver_agent` gets `Why::NotShown`, presses no Enter, and leaves the
    /// unconfirmed draft in the box.
    fn write_mutating_fake_agy(bin: &std::path::Path, log: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        let script = format!(
            r#"#!/usr/bin/perl
use strict;
use warnings;
$| = 1;
my $log = '{log}';
my $bar = "\x{{2500}}" x 80;
sub draw {{
    my ($text) = @_;
    binmode(STDOUT, ':utf8');
    print "\x1b[2J\x1b[H\x1b[?2004h";
    if ($text eq '') {{
        print "$bar\r\n> \r\n$bar\r\n? for shortcuts\x1b[2;3H";
    }} else {{
        print "$bar\r\n> $text\r\n$bar\r\n";
        my $col = 3 + length($text);
        print "\x1b[2;${{col}}H";
    }}
}}
system('stty raw -echo 2>/dev/null');
print "\x1b]7501;app=antigravity:state=idle\x07";
draw('');
my $buf = '';
my $box = '';
while (1) {{
    my $chunk = '';
    my $n = sysread(STDIN, $chunk, 4096);
    last if !$n;
    $buf .= $chunk;
    while (length($buf)) {{
        if ($buf =~ s/^\x1b\[200~(.*?)\x1b\[201~//s) {{
            my $pasted = $1;
            $pasted =~ s/\r\n/\n/g;
            $pasted =~ s/\r/\n/g;
            $box .= $pasted . '?';
            draw($box);
        }} elsif ($buf =~ /^\x1b\[200~/) {{
            last;
        }} elsif ($buf =~ s/^\r//) {{
            if (length($box)) {{
                open(my $fh, '>>', $log) or die $!;
                print $fh "$box\n---END---\n";
                close($fh);
                $box = '';
                draw('');
            }}
        }} elsif ($buf =~ s/^(.)//s) {{
            $box .= $1;
            draw($box);
        }}
    }}
}}
"#,
            log = log.display()
        );
        let path = bin.join("agy");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    struct NotShownRun {
        first: (String, Option<String>),
        second: (String, Option<String>),
        submitted: bool,
        screen: String,
    }

    fn run_after_not_shown(agy_id: &str, second_text: &str, second_enter: bool) -> NotShownRun {
        let home = Home::new();
        seed_agy_conversation(&home, agy_id);
        let bin = home.root.join("bin");
        let log = home.root.join("not-shown.log");
        std::fs::create_dir_all(&bin).unwrap();
        write_mutating_fake_agy(&bin, &log);
        let (mut window, state, sessions) = open_with_starts(rusterm(vec![agy_tab(agy_id)]), bin);
        let tab_id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        let first = record_msg(0, &tab_id, "first");
        let second = record_msg(0, &tab_id, second_text);
        state.1.update(|h| {
            h.hold_text(
                &tab_id,
                Held {
                    text: "first".into(),
                    enter: true,
                    paste: false,
                    target: None,
                    history: History::Has(first),
                },
                &sessions,
            );
            h.hold_text(
                &tab_id,
                Held {
                    text: second_text.into(),
                    enter: second_enter,
                    paste: false,
                    target: None,
                    history: History::Has(second),
                },
                &sessions,
            );
        });
        let settled = pump_until(
            &mut window,
            state,
            &sessions,
            Duration::from_secs(20),
            || history_of(first).0 != "starting" && history_of(second).0 != "starting",
        );
        assert!(
            settled,
            "stayed in starting: first={:?} second={:?}",
            history_of(first),
            history_of(second)
        );
        let screen = state.0.with(|h| {
            let live = h.workspaces[0].sessions[0].live.unwrap();
            sessions
                .live(live)
                .unwrap()
                .transport()
                .tail_lines(20)
                .join("\n")
        });
        NotShownRun {
            first: history_of(first),
            second: history_of(second),
            submitted: log.exists(),
            screen,
        }
    }

    #[test]
    fn after_not_shown_held_enter_is_not_typed_and_draft_is_not_sent() {
        let run = run_after_not_shown("93939393-2222-3333-4444-555555555555", "", true);
        let (first, second, submitted) = (run.first, run.second, run.submitted);
        assert_eq!(first.0, "failed");
        assert!(
            first
                .1
                .as_deref()
                .is_some_and(|r| r.contains("does not hold exactly")),
            "unexpected first reason: {first:?}"
        );
        assert_eq!(
            second.0, "failed",
            "held Enter must not be delivered after NotShown"
        );
        assert!(!submitted, "held Enter submitted the unconfirmed draft");
    }

    #[test]
    fn after_not_shown_held_short_text_is_not_typed_into_draft() {
        let run = run_after_not_shown("94949494-2222-3333-4444-555555555555", "ok", false);
        let (first, second, submitted, screen) = (run.first, run.second, run.submitted, run.screen);
        assert_eq!(first.0, "failed");
        assert!(
            first
                .1
                .as_deref()
                .is_some_and(|r| r.contains("does not hold exactly")),
            "unexpected first reason: {first:?}"
        );
        assert_eq!(
            second.0, "failed",
            "held short text must not be delivered after NotShown"
        );
        assert!(!submitted, "draft should not have been submitted");
        assert!(
            !screen.contains("first?ok"),
            "held short text was typed behind unconfirmed draft: {screen:?}"
        );
    }

    /// Combines #549's `holds_cut` comparison with #535's `held_text` guard:
    /// a tall Chinese message shown with `↑ 10 more lines` and a single changed
    /// character fails `holds_cut` with `Why::NotShown`, reports that it can
    /// still be in the box, and drops the later held Enter so it is not sent.
    #[test]
    fn after_cut_box_not_shown_held_enter_is_not_typed() {
        use std::os::unix::fs::PermissionsExt;
        let home = Home::new();
        let agy_id = "95959595-2222-3333-4444-555555555555";
        seed_agy_conversation(&home, agy_id);
        let bin = home.root.join("bin");
        let log = home.root.join("cut-not-shown.log");
        std::fs::create_dir_all(&bin).unwrap();
        let script = format!(
            r#"#!/usr/bin/perl
use strict;
use warnings;
use utf8;
$| = 1;
my $log = '{log}';
my $bar = "\x{{2500}}" x 80;
sub draw_empty {{
    binmode(STDOUT, ':utf8');
    print "\x1b[2J\x1b[H\x1b[?2004h$bar\r\n> \r\n$bar\r\n? for shortcuts\x1b[2;3H";
}}
sub draw_cut {{
    binmode(STDOUT, ':utf8');
    print "\x1b[2J\x1b[H\x1b[?2004h$bar\r\n> \x{{2191}} 10 more lines\r\n  中段測試\r\n  尾段內容X\r\n$bar\r\n\x1b[4;11H";
}}
system('stty raw -echo 2>/dev/null');
print "\x1b]7501;app=antigravity:state=idle\x07";
draw_empty();
my $buf = '';
my $box = '';
while (1) {{
    my $chunk = '';
    my $n = sysread(STDIN, $chunk, 4096);
    last if !$n;
    $buf .= $chunk;
    while (length($buf)) {{
        if ($buf =~ s/^\x1b\[200~(.*?)\x1b\[201~//s) {{
            $box = $1;
            draw_cut();
        }} elsif ($buf =~ /^\x1b\[200~/) {{
            last;
        }} elsif ($buf =~ s/^\r//) {{
            if (length($box)) {{
                open(my $fh, '>>', $log) or die $!;
                print $fh "$box\n";
                close($fh);
                $box = '';
                draw_empty();
            }}
        }} else {{
            substr($buf, 0, 1, '');
        }}
    }}
}}
"#,
            log = log.display()
        );
        let path = bin.join("agy");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (mut window, state, sessions) = open_with_starts(rusterm(vec![agy_tab(agy_id)]), bin);
        let tab_id = state.0.with(|h| h.workspaces[0].sessions[0].tab_id.clone());
        let mut lines: Vec<String> = (1..=10).map(|n| format!("前段第 {n} 行")).collect();
        lines.push("中段測試".into());
        lines.push("尾段內容".into());
        let tall = lines.join("\n");
        let first = record_msg(0, &tab_id, &tall);
        let second = record_msg(0, &tab_id, "");
        state.1.update(|h| {
            h.hold_text(
                &tab_id,
                Held {
                    text: tall,
                    enter: true,
                    paste: false,
                    target: None,
                    history: History::Has(first),
                },
                &sessions,
            );
            h.hold_text(
                &tab_id,
                Held {
                    text: String::new(),
                    enter: true,
                    paste: false,
                    target: None,
                    history: History::Has(second),
                },
                &sessions,
            );
        });
        let settled = pump_until(
            &mut window,
            state,
            &sessions,
            Duration::from_secs(20),
            || history_of(first).0 != "starting" && history_of(second).0 != "starting",
        );
        assert!(
            settled,
            "stayed in starting: first={:?} second={:?}",
            history_of(first),
            history_of(second)
        );
        let (first_status, first_reason) = history_of(first);
        let (second_status, second_reason) = history_of(second);
        assert_eq!(first_status, "failed");
        assert!(
            first_reason
                .as_deref()
                .is_some_and(|r| r.contains("still be in the input box")),
            "expected NotShown reason to mention box, got: {first_reason:?}"
        );
        assert_eq!(second_status, "failed");
        assert_eq!(second_reason.as_deref(), Some(NOT_SHOWN_DROPPED));
        assert!(
            !log.exists(),
            "held Enter submitted the unconfirmed cut-box draft"
        );
    }

    #[test]
    fn heard_of_text_keeps_unknown_outcome_for_both_history_paths() {
        let _home = Home::new();
        let tab_id = "held-unknown-outcome-tab";
        let mut s = crate::resume_guard::tests::tab(None, None);
        s.tab_id = tab_id.to_owned();
        let mut rusterm = crate::resume_guard::tests::rusterm(vec![s]);

        // Path A: History::Has(id) with outcome: "unknown".
        let id_unknown = record_msg(0, tab_id, "maybe-arrived");
        rusterm.await_claude(tab_id);
        rusterm.awaited.get_mut(tab_id).unwrap().typing = Some(History::Has(id_unknown));
        let unknown_answer = serde_json::json!({
            "status": "failed",
            "reason": "connection broke mid-paste",
            "outcome": "unknown",
        });
        rusterm.heard_of_text(tab_id, &unknown_answer, false);
        {
            let hub = crate::msg_hub().lock().unwrap();
            let rec = hub
                .history
                .iter()
                .find(|r| r.id == id_unknown)
                .expect("record has");
            assert_eq!(rec.status, "failed");
            assert!(
                rec.outcome_unknown,
                "History::Has must preserve outcome: unknown"
            );
        }

        // Path B: History::IfItFails(record) with outcome: "unknown".
        let marker = "held-if-it-fails-unknown-marker";
        let rec = MsgRecord {
            profile_id: String::new(),
            id: 0,
            from_session_id: None,
            from_tab_id: None,
            from_label: "cli".into(),
            tab_id: tab_id.to_owned(),
            to_session_id: None,
            to_name: None,
            workspace: "home".into(),
            message: marker.to_owned(),
            status: String::new(),
            reason: None,
            outcome_unknown: false,
            sent_at_ms: 0,
        };
        rusterm.await_claude(tab_id);
        rusterm.awaited.get_mut(tab_id).unwrap().typing = Some(History::IfItFails(Box::new(rec)));
        rusterm.heard_of_text(tab_id, &unknown_answer, false);
        {
            let hub = crate::msg_hub().lock().unwrap();
            let rec = hub
                .history
                .iter()
                .find(|r| r.message == marker)
                .expect("record if_it_fails");
            assert_eq!(rec.status, "failed");
            assert!(
                rec.outcome_unknown,
                "History::IfItFails must preserve outcome: unknown"
            );
        }

        // Known failure (no outcome: "unknown") stays false.
        let id_known = record_msg(0, tab_id, "definitely-not-sent");
        rusterm.await_claude(tab_id);
        rusterm.awaited.get_mut(tab_id).unwrap().typing = Some(History::Has(id_known));
        rusterm.heard_of_text(
            tab_id,
            &serde_json::json!({ "status": "failed", "reason": "tab closed" }),
            false,
        );
        let hub = crate::msg_hub().lock().unwrap();
        let rec = hub
            .history
            .iter()
            .find(|r| r.id == id_known)
            .expect("record known");
        assert!(!rec.outcome_unknown);
    }

    fn pump_until_tab(
        window: &mut Harness,
        state: Shared,
        sessions: &std::rc::Rc<Sessions>,
        session_idx: usize,
        limit: Duration,
        mut done: impl FnMut() -> bool,
    ) -> bool {
        let until = Instant::now() + limit;
        while Instant::now() < until {
            let pending = state.0.with(|h| !h.pending_resume.is_empty());
            if pending {
                let mut out = Vec::new();
                state
                    .1
                    .update(|h| out = std::mem::take(&mut h.pending_resume));
                let found = crate::resume_once::look(out);
                state.1.update(|h| h.resume_confirmed(found, sessions));
            }
            if let Some(live) = state.0.with(|h| h.workspaces[0].sessions[session_idx].live) {
                sessions.sync_claude(live);
                crate::apply_claude(state, sessions, live);
            }
            state.1.update(|h| h.settle_starts(sessions));
            if state.0.with(|h| h.texts_are_due(sessions)) {
                state.1.update(|h| h.move_texts(sessions));
            }
            window.take_wake(Duration::from_millis(20));
            window.draw();
            if done() {
                return true;
            }
        }
        false
    }
}
