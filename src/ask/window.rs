//! The questions that the window has, and what the user does with them. A
//! question belongs to the terminal that asked (`session_id`). It lives only
//! here and only while its caller is connected.

use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::held::TOKEN;
use super::Question;
use crate::control::{ControlEnvelope, ControlResponse};
use crate::live::SessionId;
use crate::sessions::Sessions;
use crate::{Program, Rusterm, Session, Shared};

/// The most calls of one terminal that wait, and of the window.
const OF_A_TAB: usize = 4;
const OF_THE_WINDOW: usize = 64;
/// How long "Answered: …" is shown.
const ANSWERED: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(crate) struct Asks {
    /// In the order of arrival.
    waiting: Vec<Waiting>,
    /// What a tab says of a question whose caller left, with its text to copy.
    pub notices: HashMap<SessionId, String>,
    /// What a tab says of the answer that was just sent.
    pub answered: HashMap<SessionId, (u64, String)>,
    count: u64,
    /// The tabs whose question came or went since the window last looked.
    pub news: Vec<SessionId>,
}

pub(crate) struct Waiting {
    token: String,
    pub session: SessionId,
    pub questions: Rc<[Question]>,
    pub draft: Draft,
    pub since: Instant,
    pub program: Program,
    reply: SyncSender<ControlResponse>,
    request: Value,
}

/// What the user has chosen so far.
#[derive(Clone, Default)]
pub(crate) struct Draft {
    /// The question that is shown; the number of them for the list at the end.
    pub at: usize,
    pub picks: Vec<BTreeSet<usize>>,
    pub own: Vec<String>,
    pub folded: bool,
}

impl Waiting {
    /// Whether the question `at` has an answer.
    pub(crate) fn is_answered(&self, at: usize) -> bool {
        !self.draft.picks[at].is_empty() || !self.draft.own[at].trim().is_empty()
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
        // A caller that left does not listen.
        let _ = self
            .reply
            .try_send(ControlResponse::ok(self.request.clone(), result));
    }
}

impl Asks {
    /// The question that the terminal `session` shows now.
    pub(crate) fn of(&self, session: SessionId) -> Option<&Waiting> {
        self.waiting.iter().find(|one| one.session == session)
    }

    fn of_mut(&mut self, session: SessionId) -> Option<&mut Waiting> {
        self.waiting.iter_mut().find(|one| one.session == session)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }
}

/// The terminals whose question nobody can answer any more: they are closed, or
/// their program ended.
pub(crate) fn orphans(app: &Rusterm) -> Vec<SessionId> {
    let lives = |id: SessionId| {
        let tabs = app.profiles.iter().flat_map(|p| &p.workspaces);
        let mut tabs = tabs.flat_map(|w| &w.sessions);
        tabs.any(|tab| tab.live == Some(id) && tab.exit.is_none())
    };
    let mut gone: Vec<_> = app.asks.waiting.iter().map(|one| one.session).collect();
    gone.dedup();
    gone.retain(|&id| !lives(id));
    gone
}

pub(crate) fn close_orphans(shared: Shared, gone: Vec<SessionId>) {
    shared.1.update(|h| {
        for id in gone {
            h.asks.waiting.retain(|one| {
                let is_gone = one.session == id;
                if is_gone {
                    one.send(super::not_answered("tab_closed"));
                }
                !is_gone
            });
            mark(h, id);
        }
    });
}

/// Sets whether the tab of `id` waits for an answer here. The window has to
/// look at it again for what it shows.
fn mark(app: &mut Rusterm, id: SessionId) {
    let asks = app.asks.of(id).is_some();
    app.in_owner(id, |app| {
        if let Some(tab) = app.live_session(id) {
            tab.asking = asks;
        }
    });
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
pub(crate) fn take(shared: Shared, sessions: &Rc<Sessions>, envelope: ControlEnvelope) {
    let id = envelope.request.id.clone();
    let reply = envelope.reply.clone();
    // The server said that it is too late.
    if envelope.call.is_gone() {
        return;
    }
    match check(shared, sessions, &envelope.request.params) {
        Ok((token, session, program, questions)) => {
            let count = questions.len();
            // Room for this and for the answer.
            let waits = ControlResponse::ok(id.clone(), json!({ "state": "waiting" }));
            if reply.try_send(waits).is_err() {
                return;
            }
            shared.1.update(|h| {
                h.asks.notices.remove(&session);
                h.asks.answered.remove(&session);
                h.asks.waiting.push(Waiting {
                    token,
                    session,
                    questions: questions.into(),
                    draft: Draft {
                        picks: vec![BTreeSet::new(); count],
                        own: vec![String::new(); count],
                        ..Draft::default()
                    },
                    since: Instant::now(),
                    program,
                    reply,
                    request: id,
                });
                mark(h, session);
            });
        }
        Err(why) => {
            let _ = reply.try_send(ControlResponse::err(id, why));
        }
    }
}

type Checked = (String, SessionId, Program, Vec<Question>);

fn check(shared: Shared, sessions: &Rc<Sessions>, params: &Value) -> Result<Checked, String> {
    let token = params[TOKEN].as_str().ok_or("Invalid question")?.to_owned();
    let caller = &params["_caller"];
    let id = caller["session_id"]
        .as_u64()
        .ok_or("cannot tell which tab asks: unknown originating session")?;
    let program = shared.0.with(|h| {
        let profile = h.owner(id).ok_or("Unknown originating session")?;
        if caller["profile_id"] != h.profiles[profile].profile.id {
            return Err("Caller profile mismatch");
        }
        let tabs = h.profiles[profile].workspaces.iter();
        let tab: Option<&Session> = tabs
            .flat_map(|w| &w.sessions)
            .find(|tab| tab.live == Some(id) && tab.exit.is_none());
        match tab {
            Some(tab) if tab.tty_parent.is_none() => Ok(tab.program),
            _ => Err("Unknown originating session"),
        }
    })?;
    sessions.check_control_access(id)?;
    let questions = super::parse(&json!({ "questions": params["questions"] }))?;
    shared.0.with(|h| {
        let of_tab = h.asks.waiting.iter().filter(|one| one.session == id);
        if of_tab.count() >= OF_A_TAB {
            return Err(format!("{OF_A_TAB} questions of this tab wait already"));
        }
        if h.asks.waiting.len() >= OF_THE_WINDOW {
            return Err(format!(
                "{OF_THE_WINDOW} questions wait in the window already"
            ));
        }
        Ok(())
    })?;
    Ok((token, id, program, questions))
}

/// The caller of a question left.
pub(crate) fn left(shared: Shared, params: &Value) {
    let token = params[TOKEN].as_str().unwrap_or_default().to_owned();
    if !shared
        .0
        .with(|h| h.asks.waiting.iter().any(|one| one.token == token))
    {
        return;
    }
    shared.1.update(|h| {
        let Some(at) = h.asks.waiting.iter().position(|one| one.token == token) else {
            return;
        };
        let one = h.asks.waiting.remove(at);
        h.asks.notices.insert(one.session, one.copy());
        mark(h, one.session);
    });
}

/// What the user does with the question of a terminal.
#[derive(Clone)]
pub(crate) enum Act {
    Pick(usize),
    /// The text of the own answer field.
    Own(String),
    /// The button: on to the next question, or send.
    Go,
    Back,
    /// To the question with this number.
    At(usize),
    Fold(bool),
    Dismiss,
}

pub(crate) fn act(shared: Shared, sessions: &Rc<Sessions>, id: SessionId, act: Act) {
    let mut sent = None;
    shared.1.update(|h| {
        let Some(one) = h.asks.of_mut(id) else {
            return;
        };
        let count = one.questions.len();
        let at = one.draft.at;
        match act {
            Act::Pick(option) => {
                let Some(question) = one.questions.get(at) else {
                    return;
                };
                if option >= question.options.len() {
                    return;
                }
                let picks = &mut one.draft.picks[at];
                if question.multiple {
                    if !picks.remove(&option) {
                        picks.insert(option);
                    }
                } else {
                    *picks = BTreeSet::from([option]);
                    one.draft.own[at].clear();
                }
            }
            Act::Own(text) => {
                let Some(question) = one.questions.get(at) else {
                    return;
                };
                let text = super::blanks(&text);
                let shown = text.chars().filter(|c| !super::is_refused(*c));
                one.draft.own[at] = shown.take(super::OWN).collect();
                if !question.multiple && !one.draft.own[at].trim().is_empty() {
                    one.draft.picks[at].clear();
                }
            }
            Act::Go if at == count || count == 1 => {
                if (0..count).all(|at| one.is_answered(at)) {
                    sent = Some(finish(h, id));
                    mark(h, id);
                }
            }
            Act::Go => {
                if one.is_answered(at) {
                    // One after the other. The list comes when all have an
                    // answer.
                    let missed = (0..count).find(|&at| !one.is_answered(at));
                    one.draft.at = match at + 1 < count {
                        true => at + 1,
                        false => missed.unwrap_or(count),
                    };
                }
            }
            Act::Back => one.draft.at = at.saturating_sub(1),
            Act::At(to) => one.draft.at = to.min(count - 1),
            Act::Fold(folded) => one.draft.folded = folded,
            Act::Dismiss => {
                let at = h.asks.waiting.iter().position(|one| one.session == id);
                if let Some(at) = at {
                    let one = h.asks.waiting.remove(at);
                    one.send(super::not_answered("dismissed"));
                    sent = Some(None);
                    mark(h, id);
                }
            }
        }
    });
    let Some(answered) = sent else {
        return;
    };
    for id in take_news(shared) {
        sessions.wake(id);
    }
    sessions.focus(Some(id));
    if let Some(seq) = answered {
        sessions.forget_answer(id, seq, ANSWERED);
    }
}

/// Sends the answers of the shown question of `id`, and returns the number of
/// the line that says so.
fn finish(app: &mut Rusterm, id: SessionId) -> Option<u64> {
    let at = app.asks.waiting.iter().position(|one| one.session == id)?;
    let one = app.asks.waiting.remove(at);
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
    app.asks.answered.insert(id, (seq, said.join("; ")));
    Some(seq)
}

/// The time of the line "Answered: …" is over.
pub(crate) fn forget_answered(shared: Shared, (id, seq): (SessionId, u64)) {
    let is_it = |h: &Rusterm| h.asks.answered.get(&id).is_some_and(|said| said.0 == seq);
    if shared.0.with(is_it) {
        shared.1.update(|h| {
            h.asks.answered.remove(&id);
        });
    }
}

/// Whether the shown terminal has a question, and the node that ⌘J gives the
/// keyboard to.
pub(crate) fn first_node(app: &Rusterm) -> Option<&'static str> {
    let session = app.current()?.current()?.live?;
    let one = app.asks.of(session)?;
    Some(if one.draft.folded {
        "ask-open"
    } else if one.draft.at == one.questions.len() {
        "ask-send"
    } else {
        "ask-option-0"
    })
}
