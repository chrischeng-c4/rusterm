//! The questions that the window has, and what the user does with them. A
//! question belongs to the terminal that asked (`session_id`). It lives only
//! here and only while its caller is connected.

use std::collections::{BTreeSet, HashMap, HashSet};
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
/// How long a question that took the place of another one takes nothing: a
/// click or a key was still meant for the other.
const FRESH: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(crate) struct Asks {
    /// In the order of arrival.
    waiting: Vec<Waiting>,
    /// What a tab says of the questions whose callers left, with their texts
    /// to copy.
    pub notices: HashMap<SessionId, Vec<String>>,
    /// The tabs whose notice is of a question that went back to the agent.
    pub went_back: HashSet<SessionId>,
    /// What a tab says of the answer that was just sent.
    pub answered: HashMap<SessionId, (u64, String)>,
    count: u64,
    /// The tabs whose question came or went since the window last looked.
    pub news: Vec<SessionId>,
}

pub(crate) struct Waiting {
    /// Names this question. Whatever the panel does carries it.
    pub token: String,
    /// Set for a moment after it took the place of another one.
    pub fresh: Option<u64>,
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
    /// Keeps the text of a question whose caller left, and of those before
    /// it, as many as a tab can have waiting.
    fn keep(&mut self, one: &Waiting, back: bool) {
        // The notice says of all its questions that they went back, or of
        // none.
        if back && !self.notices.contains_key(&one.session) {
            self.went_back.insert(one.session);
        } else if !back {
            self.went_back.remove(&one.session);
        }
        let texts = self.notices.entry(one.session).or_default();
        texts.push(one.copy());
        let over = texts.len().saturating_sub(OF_A_TAB);
        texts.drain(..over);
    }

    /// The question that the terminal `session` shows now.
    pub(crate) fn of(&self, session: SessionId) -> Option<&Waiting> {
        self.waiting.iter().find(|one| one.session == session)
    }

    fn of_mut(&mut self, session: SessionId) -> Option<&mut Waiting> {
        self.waiting.iter_mut().find(|one| one.session == session)
    }

    /// The question `token`, when the terminal still shows it and it takes
    /// what the user does.
    fn shown_mut(&mut self, session: SessionId, token: &str) -> Option<&mut Waiting> {
        let one = self.of_mut(session)?;
        Some(one).filter(|one| one.token == token && one.fresh.is_none())
    }

    /// Another question of `session` came to the front.
    fn freshen(&mut self, session: SessionId) -> Option<u64> {
        let line = self.count + 1;
        self.of_mut(session)?.fresh = Some(line);
        self.count = line;
        Some(line)
    }

    /// The terminals that have a panel: of a question, or of the notice that
    /// one went without an answer.
    pub(crate) fn panels(&self) -> Vec<SessionId> {
        let waiting = self.waiting.iter().map(|one| one.session);
        let mut all: Vec<_> = waiting
            .chain(
                // A question that went back is one of the agent's own screen.
                self.notices
                    .keys()
                    .filter(|id| !self.went_back.contains(id))
                    .copied(),
            )
            .collect();
        all.sort_unstable();
        all.dedup();
        all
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
        let Some((ws, at)) = crate::find_session_location(app, id) else {
            return;
        };
        let tab = &mut app.workspaces[ws].sessions[at];
        let before = tab.shown_status();
        tab.asking = asks;
        if tab.shown_status() != before {
            let seq = app.next_activity_seq();
            app.moved_up(ws, at, seq);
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
pub(crate) fn take(shared: Shared, envelope: ControlEnvelope) {
    let id = envelope.request.id.clone();
    let reply = envelope.reply.clone();
    // The server said that it is too late.
    if envelope.call.is_gone() {
        return;
    }
    match check(shared, &envelope.request.params) {
        Ok((token, session, program, questions)) => {
            let count = questions.len();
            // Room for this and for the answer.
            let waits = ControlResponse::ok(id.clone(), json!({ "state": "waiting" }));
            if reply.try_send(waits).is_err() {
                return;
            }
            shared.1.update(|h| {
                h.asks.answered.remove(&session);
                h.asks.waiting.push(Waiting {
                    token,
                    fresh: None,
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

fn check(shared: Shared, params: &Value) -> Result<Checked, String> {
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
    let request = json!({ "questions": params["questions"] });
    let questions = match params[super::HOOK] == true {
        true => super::parse_hook(&request)?,
        false => super::parse(&request)?,
    };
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
            .of(h.asks.waiting[at].session)
            .is_some_and(|one| one.token == token);
        let one = h.asks.waiting.remove(at);
        h.asks.keep(&one, back);
        if shown {
            next = h.asks.freshen(one.session).map(|line| (one.session, line));
        }
        mark(h, one.session);
    });
    if let Some((id, line)) = next {
        sessions.after(id, line, FRESH);
    }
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

/// Does what the panel of the question `token` says. A question that is gone,
/// or that has just come to the front, takes nothing.
pub(crate) fn act(shared: Shared, sessions: &Rc<Sessions>, id: SessionId, token: &str, act: Act) {
    let mut sent = None;
    let mut next = None;
    shared.1.update(|h| {
        let Some(one) = h.asks.shown_mut(id, token) else {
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
        if sent.is_some() {
            next = h.asks.freshen(id);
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
        sessions.after(id, seq, ANSWERED);
    }
    if let Some(line) = next {
        sessions.after(id, line, FRESH);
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
    // A text of an answer has no line break, so this parts them.
    app.asks.answered.insert(id, (seq, said.join("\n")));
    Some(seq)
}

/// The time of the line "Answered: …", or of a fresh question, is over.
pub(crate) fn time_is_over(shared: Shared, (id, line): (SessionId, u64)) {
    let said = |h: &Rusterm| h.asks.answered.get(&id).is_some_and(|said| said.0 == line);
    let fresh = |h: &Rusterm| h.asks.of(id).is_some_and(|one| one.fresh == Some(line));
    if shared.0.with(|h| said(h) || fresh(h)) {
        shared.1.update(|h| {
            if said(h) {
                h.asks.answered.remove(&id);
            }
            if let Some(one) = h.asks.of_mut(id).filter(|one| one.fresh == Some(line)) {
                one.fresh = None;
            }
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
            fresh: None,
            session: 7,
            questions: Vec::new().into(),
            draft: Draft::default(),
            since: Instant::now(),
            program: Program::Claude,
            reply: reply.clone(),
            request: Value::Null,
        };
        let mut asks = Asks {
            waiting: vec![waiting("a"), waiting("b")],
            ..Asks::default()
        };
        assert!(asks.shown_mut(7, "a").is_some());
        assert!(asks.shown_mut(7, "b").is_none());
        asks.waiting.remove(0);
        let line = asks.freshen(7);
        assert!(asks.shown_mut(7, "a").is_none(), "it is gone");
        assert!(asks.shown_mut(7, "b").is_none(), "it has just come");
        assert_eq!(asks.waiting[0].fresh, line);
        asks.waiting[0].fresh = None;
        assert!(asks.shown_mut(7, "b").is_some());
        // The one that is gone takes nothing, also when the other one is old.
        assert!(asks.shown_mut(7, "a").is_none());
    }
}
