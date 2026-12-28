//! What happens before something stops tabs (#125): the Claude sessions are
//! looked for again, what was found is put on the tabs, and the user decides
//! when a conversation could not be resumed. It also keeps one conversation in
//! one tab.

use crate::names::APP;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use surface::Color;

use crate::claude_scan::{Pass, ScanOutcome};
use crate::claude_session::is_valid_session_id;
use crate::claude_session::ClaudeSessionInfo;
use crate::live::SessionId;
use crate::look::{ON_SURFACE_VARIANT, WAITING};
use crate::restart_claude::WouldEnd;
use crate::restart_window::{Flush, Flushed};
use crate::sessions::Sessions;
use crate::store::Saved;
use crate::{Program, Rusterm, Session, Shared};

/// How long a look for the Claude sessions may take.
pub(crate) const MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// What the last look for Claude sessions said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Check {
    Checking,
    /// Nothing is in the way.
    Clean,
    /// These conversations could not be resumed.
    Missing(Missing),
    /// It timed out or could not ask. That does not say it is safe.
    Failed,
}

/// The conversations that could not be resumed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Missing {
    pub(crate) names: Vec<String>,
    /// Some of them have a saved id that may be the wrong one.
    pub(crate) doubt: bool,
}

/// What waits for the look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    /// ⌘Q "stop all and quit".
    Quit,
    /// "Stop all and update…" of the notice.
    Update { tabs: usize },
    /// A restart that ends some tabs.
    WouldEnd(WouldEnd),
}

/// The question on screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ask {
    pub(crate) stop: Stop,
    pub(crate) check: Check,
    /// The answer that lets the stop go on: the one the user saw when they
    /// pressed. `None` while the user has not pressed.
    pub(crate) then: Option<Check>,
    /// The look that this question waits for.
    pub(crate) seq: u64,
    /// Why the tabs could not be written, once the user has to be told.
    pub unsaved: Option<String>,
    /// "Stop all and quit" waits for rustermd.
    pub(crate) stopping: bool,
    /// Why it could not stop.
    pub(crate) failed: Option<String>,
}

impl Ask {
    pub(crate) fn new(stop: Stop) -> Self {
        Self {
            stop,
            check: Check::Clean,
            then: None,
            seq: 0,
            unsaved: None,
            stopping: false,
            failed: None,
        }
    }
}

/// What the window can tell of the Claude of one tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Seen {
    Unknown,
    Runs(Option<ClaudeSessionInfo>),
}

fn sessions_of(rusterm: &Rusterm) -> impl Iterator<Item = (&str, &Session)> {
    rusterm
        .profiles
        .iter()
        .flat_map(|profile| &profile.workspaces)
        .flat_map(|w| w.sessions.iter().map(move |s| (w.name.as_str(), s)))
}

impl Session {
    /// The id of the `agy` conversation that the tab keeps.
    pub(crate) fn kept_agy(&self) -> Option<&str> {
        let agy = self.other_agent.as_ref()?;
        (agy.kind == crate::other_agent::AGY && agy.is_well_formed()).then_some(&agy.session_id)
    }
}

impl Rusterm {
    /// Whether a tab other than the one of `owner` has the conversation `id`.
    pub(crate) fn holds_elsewhere(&self, owner: SessionId, id: &str) -> bool {
        sessions_of(self)
            .any(|(_, s)| s.live != Some(owner) && s.claude_session_id.as_deref() == Some(id))
    }

    /// Whether the conversation of the tab of `owner` waits for the disk.
    fn waits_for_disk(&self, owner: SessionId) -> bool {
        sessions_of(self).any(|(_, s)| s.live == Some(owner) && !s.changes.is_empty())
    }

    /// Whether the profile has a tab that runs, or one that would lose its
    /// conversation with the profile.
    pub(crate) fn has_tabs_in_use(&self) -> bool {
        self.workspaces.iter().flat_map(|w| &w.sessions).any(|t| {
            t.exit.is_none() && (t.live.is_some() || t.is_starting_shell())
                || t.is_still_to_resume()
        })
    }

    /// The conversation `id` runs in the tab of `owner`: no other tab shows it.
    /// A tab of which that is not certain stays as it is. A tab without a
    /// shell waits for it, and asks for it when it starts. A tab that waits
    /// goes on: the guard asks before each resume.
    pub(crate) fn claim_claude(
        &mut self,
        owner: SessionId,
        id: &str,
        seen: &dyn Fn(SessionId) -> Seen,
    ) {
        let others = self
            .profiles
            .iter_mut()
            .flat_map(|profile| &mut profile.workspaces)
            .flat_map(|workspace| &mut workspace.sessions)
            .filter(|s| s.live != Some(owner) && s.claude_session_id.as_deref() == Some(id));
        for session in others {
            // It is not known yet what it holds.
            if !session.changes.is_empty() {
                continue;
            }
            if session.live.is_none() {
                let other = session.waiting_claude_session_id.replace(id.to_owned());
                session.claude_session_id = other.filter(|other| other != id);
                session.tidy_waiting();
                continue;
            }
            let own = match session.live {
                None => None,
                Some(_) if session.resume_pending => continue,
                Some(live) => match seen(live) {
                    Seen::Unknown => continue,
                    Seen::Runs(Some(info)) if info.id == id => continue,
                    Seen::Runs(own) => own,
                },
            };
            session.claude_session_id = own.as_ref().map(|info| info.id.clone());
            if !session.named_here {
                // The name was that of the conversation that left.
                session.session_name = own.and_then(|info| info.name);
            }
        }
    }

    /// The names of the tabs whose conversation could not be resumed. `unsure`
    /// are the sessions of which the look could not say what runs in them.
    pub(crate) fn not_resumable(&self, unsure: &[SessionId]) -> Missing {
        let mut missing = Missing {
            names: Vec::new(),
            doubt: false,
        };
        // What another tab gets at the resume is not resumed here.
        let also: Vec<&str> = self
            .also_holding()
            .into_iter()
            .map(|place| self.tab_at(place).tab_id.as_str())
            .collect();
        for (workspace, s) in sessions_of(self).filter(|(_, s)| s.exit.is_none()) {
            let Some(live) = s.live else {
                continue;
            };
            let unsure = unsure.contains(&live);
            // A tab that waits for its conversation has not lost it.
            let without = s.claude_session_id.is_none() && s.waiting_claude_session_id.is_none();
            let claude = s.program == Program::Claude;
            let taken = also.contains(&s.tab_id.as_str());
            if (claude && (without || unsure)) || (unsure && without) || taken {
                missing.doubt |= !without;
                let name = s.session_name.clone();
                missing
                    .names
                    .push(name.unwrap_or_else(|| workspace.to_owned()));
            }
        }
        missing
    }

    /// How many saved tabs resume a conversation, and how many do not. A tab
    /// with one of Claude Code and one of `agy` counts as the one that the
    /// resume takes.
    pub(crate) fn saved_counts(&self) -> crate::daemon_upgrade::Saved {
        let mut saved = crate::daemon_upgrade::Saved::default();
        // One conversation is resumed in one tab only.
        let mut counted = std::collections::HashSet::new();
        for desk in &self.profiles {
            for tab in desk.workspaces.iter().flat_map(|w| &w.sessions) {
                let claude = [&tab.claude_session_id, &tab.waiting_claude_session_id];
                let claude: Vec<_> = claude.into_iter().flatten().map(String::as_str).collect();
                let agy = tab.kept_agy();
                // With one of each, `ask_who_resumes` has read the transcripts.
                let takes_agy = agy.is_some()
                    && (!claude.iter().any(|id| is_valid_session_id(id))
                        || self.agy_taken.contains(&tab.tab_id));
                let again = takes_agy && !agy.is_some_and(|agy| counted.insert(agy));
                saved.agy += usize::from(takes_agy && !again);
                match claude.is_empty() && agy.is_none() || again {
                    true => saved.others += 1,
                    false => saved.resumable += 1,
                }
            }
        }
        saved
    }

    /// The tabs whose `agy` conversation will not come back. `unsent` says of
    /// a running shell that its `agy` has no conversation yet.
    pub(crate) fn agy_lost(
        &self,
        unsent: &dyn Fn(SessionId) -> bool,
        there: &dyn Fn(SessionId) -> bool,
    ) -> Vec<String> {
        sessions_of(self)
            .filter(|(_, s)| s.exit.is_none() && !s.runs_agy())
            .filter(|(_, s)| {
                s.live.is_some_and(|live| match s.program {
                    Program::Agy => !unsent(live),
                    // One that is stopped or in the background.
                    Program::Shell => s.kept_agy().is_none() && there(live) && !unsent(live),
                    _ => false,
                })
            })
            .map(|(workspace, s)| {
                let name = s.session_name.clone();
                name.unwrap_or_else(|| workspace.to_owned())
            })
            .collect()
    }
}

/// After the wake of `owner`: no other tab keeps the conversation it runs. Not
/// before the tab has it itself, when that waits for the disk.
pub(crate) fn settle((state, set_state): Shared, sessions: &Rc<Sessions>, owner: SessionId) {
    let Some(info) = sessions.live(owner).and_then(|live| live.claude_session()) else {
        return;
    };
    if sessions.claude_unknown(owner)
        || sessions.daemon_unreachable()
        || state.with(|h| {
            h.quit_confirmed || !h.holds_elsewhere(owner, &info.id) || h.waits_for_disk(owner)
        })
    {
        return;
    }
    let seen = |id| match sessions.live(id) {
        None => Seen::Runs(None),
        Some(_) if sessions.claude_unknown(id) => Seen::Unknown,
        Some(live) => Seen::Runs(live.claude_session()),
    };
    set_state.update(|h| h.claim_claude(owner, &info.id, &seen));
}

/// The names as a line shows them: a line break or another control character in
/// one is a space.
pub(crate) fn on_one_line(names: &[String]) -> Vec<String> {
    let plain = |c: char| match c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
        true => ' ',
        false => c,
    };
    let names = names.iter().map(|name| name.chars().map(plain).collect());
    names.collect()
}

/// The line that names the conversations, in Chinese.
pub(crate) fn missing_line_zh(missing: &Missing) -> Option<String> {
    const NAMED: usize = 3;
    let names = &missing.names;
    let count = names.len();
    if count == 0 {
        return None;
    }
    let names = on_one_line(&names[..count.min(NAMED)]);
    let mut list = names.join("、");
    if count > NAMED {
        list.push_str(&format!("，另外還有 {} 個", count - NAMED));
    }
    let why = if missing.doubt {
        "可能無法自動接回"
    } else {
        "沒有存到 id，無法自動接回"
    };
    Some(format!("{count} 個 Claude 對話{why}：{list}。"))
}

/// How many names a line about `agy` tabs has.
const NAMED_AGY: usize = 3;

/// The line that names the `agy` tabs, in English.
pub(crate) fn agy_line_en(names: &[String]) -> Option<String> {
    let count = names.len();
    let (noun, have) = match count {
        0 => return None,
        1 => ("conversation", "has"),
        _ => ("conversations", "have"),
    };
    let mut list = on_one_line(&names[..count.min(NAMED_AGY)]).join(", ");
    if count > NAMED_AGY {
        list.push_str(&format!(" and {} more", count - NAMED_AGY));
    }
    Some(format!(
        "{count} agy {noun} {have} no saved id and cannot be resumed automatically: {list}."
    ))
}

/// The line that names the `agy` tabs, in Chinese.
pub(crate) fn agy_line_zh(names: &[String]) -> Option<String> {
    let count = names.len();
    if count == 0 {
        return None;
    }
    let mut list = on_one_line(&names[..count.min(NAMED_AGY)]).join("、");
    if count > NAMED_AGY {
        list.push_str(&format!("，還有 {} 個", count - NAMED_AGY));
    }
    Some(format!(
        "{count} 個 agy 對話沒有存到 id，無法自動接回：{list}。"
    ))
}

/// The line of a question, in English.
pub(crate) fn line_en(check: &Check) -> Option<(String, Color)> {
    match check {
        Check::Checking => Some((
            "Checking Claude conversations…".to_owned(),
            ON_SURFACE_VARIANT,
        )),
        Check::Clean => None,
        Check::Missing(missing) => {
            crate::restart_claude::missing_line(missing).map(|line| (line, WAITING))
        }
        Check::Failed => Some((
            concat!(
                crate::names::app!(),
                " could not check the Claude conversations. Some may not be resumed automatically."
            )
            .to_owned(),
            WAITING,
        )),
    }
}

/// The line of a question, in Chinese.
pub(crate) fn line_zh(check: &Check) -> Option<(String, Color)> {
    match check {
        Check::Checking => Some(("正在確認 Claude 對話…".to_owned(), ON_SURFACE_VARIANT)),
        Check::Clean => None,
        Check::Missing(missing) => missing_line_zh(missing).map(|line| (line, WAITING)),
        Check::Failed => Some((
            "無法確認 Claude 對話，有些可能無法自動接回。".to_owned(),
            WAITING,
        )),
    }
}

pub(crate) fn next_seq() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Looks for the Claude sessions, and answers [`checked`] on the UI thread.
fn look(state: Shared, sessions: &Rc<Sessions>, seq: u64) {
    state
        .1
        .update(|h| h.looks.began = Some(std::time::Instant::now()));
    let answer = crate::restart_window::check_sender();
    if let Some(outcome) = unheard(sessions.is_daemon_connected(), answer.is_some()) {
        checked(state, sessions, seq, outcome);
    } else if let Some(answer) = answer {
        sessions.begin_claude_scan(MAX_WAIT, move |outcome| {
            answer.send((seq, outcome));
        });
    }
}

/// The answer of a look that no scan can give: `None` asks for a scan.
pub(crate) fn unheard(connected: bool, heard: bool) -> Option<ScanOutcome> {
    match (connected, heard) {
        // The window watches its own shells, so nothing is left to look for.
        (false, _) => Some(ScanOutcome::Done(Pass::default())),
        (true, false) => Some(ScanOutcome::Unavailable),
        (true, true) => None,
    }
}

/// Puts a new question on screen, unless one is already there.
fn put(state: Shared, stop: Stop) -> bool {
    if state.0.with(|h| h.restart_ask.is_some()) {
        return false;
    }
    state.1.update(|h| {
        h.quit_dialog = None;
        h.restart_ask = Some(Ask::new(stop));
        if matches!(stop, Stop::Update { .. }) {
            h.ask_who_resumes();
        }
    });
    true
}

/// ⌘Q "stop all and quit" was pressed.
pub(crate) fn open_quit(state: Shared, sessions: &Rc<Sessions>) {
    if put(state, Stop::Quit) {
        confirm(state, sessions);
    }
}

/// "Stop all and update…" of the notice was pressed.
pub(crate) fn ask_update(state: Shared, sessions: &Rc<Sessions>) {
    let tabs = sessions.live_session_count();
    if !put(state, Stop::Update { tabs }) {
        return;
    }
    let seq = next_seq();
    state.1.update(|h| {
        if let Some(ask) = &mut h.restart_ask {
            (ask.check, ask.seq) = (Check::Checking, seq);
        }
    });
    look(state, sessions, seq);
}

/// The stop button of the question was pressed: it looks again first.
pub(crate) fn confirm(state: Shared, sessions: &Rc<Sessions>) {
    let idle = state.0.with(|h| {
        h.restart_ask
            .as_ref()
            .is_some_and(|ask| ask.check != Check::Checking && !ask.stopping)
    });
    if !idle {
        return;
    }
    let seq = next_seq();
    state.1.update(|h| {
        if let Some(ask) = &mut h.restart_ask {
            ask.then = Some(std::mem::replace(&mut ask.check, Check::Checking));
            ask.seq = seq;
        }
    });
    look(state, sessions, seq);
}

/// The question was cancelled.
pub(crate) fn cancel((state, set_state): Shared, sessions: &Rc<Sessions>) {
    // The request to stop is out; nothing takes it back.
    if state.with(|h| h.restart_ask.as_ref().is_some_and(|ask| ask.stopping)) {
        return;
    }
    set_state.update(|h| {
        h.restart_ask = None;
        h.looks.no_stop();
    });
    sessions.focus(state.with(|h| h.shown_live()));
}

/// The saved state without what output changes all the time, which the writer
/// brings up to date by itself.
fn kept(mut saved: Saved) -> Saved {
    let desks = std::iter::once(&mut saved.active).chain(saved.inactive.iter_mut());
    for tab in desks
        .flat_map(|desk| &mut desk.workspaces)
        .flat_map(|workspace| &mut workspace.tabs)
    {
        (tab.last_status, tab.task_summary) = (None, None);
    }
    saved
}

/// Stops after the tabs are written: what ends with rustermd can only come back
/// from the file.
fn persist(state: Shared, sessions: &Rc<Sessions>, seq: u64, then: Check) {
    let Some(stop) = state.0.with(|h| h.restart_ask.as_ref().map(|ask| ask.stop)) else {
        return;
    };
    // A restart that ends tabs leaves rustermd and the window's file alone.
    if matches!(stop, Stop::WouldEnd(_)) {
        return proceed(state, sessions, stop);
    }
    state.1.update(|h| {
        if let Some(ask) = &mut h.restart_ask {
            (ask.check, ask.then) = (Check::Checking, Some(then));
        }
        // What the disk did not say by now is saved as it was seen last. An
        // answer that comes while this is written changes it again.
        h.tabs_end(true);
    });
    let saved = state.0.with(Rusterm::saved);
    match crate::restart_window::flush(seq, &saved) {
        Flush::Nothing => proceed(state, sessions, stop),
        Flush::Failed(reason) => flushed(state, sessions, (seq, Box::new(saved), Err(reason))),
        Flush::Asked => {}
    }
}

/// The write of the look `seq` ended.
pub(crate) fn flushed(state: Shared, sessions: &Rc<Sessions>, answer: Flushed) {
    let (seq, saved, result) = answer;
    let Some(ask) = state.0.with(|h| h.restart_ask.clone()) else {
        return;
    };
    if ask.seq != seq || ask.check != Check::Checking {
        return;
    }
    let then = ask.then.unwrap_or(Check::Clean);
    match result {
        // The tabs changed while they were written: write them again.
        Ok(()) if kept(state.0.with(Rusterm::saved)) != kept(*saved) => {
            persist(state, sessions, seq, then);
        }
        Ok(()) => proceed(state, sessions, ask.stop),
        // Said already, and the user presses on.
        Err(_) if ask.unsaved.is_some() => proceed(state, sessions, ask.stop),
        Err(reason) => state.1.update(|h| {
            h.tabs_end(false);
            if let Some(ask) = &mut h.restart_ask {
                (ask.check, ask.then, ask.unsaved) = (then, None, Some(reason));
            }
        }),
    }
}

/// That the tabs are not in the file, in English and in Chinese.
pub(crate) fn unsaved_en(reason: &str) -> String {
    format!(
        "{APP} could not save the tabs ({reason}). Tabs and Claude conversations may not come back."
    )
}

pub(crate) fn unsaved_zh(reason: &str) -> String {
    format!("分頁資料沒有存到（{reason}）。停止後，分頁和 Claude 對話可能無法接回。")
}

fn proceed(state: Shared, sessions: &Rc<Sessions>, stop: Stop) {
    match stop {
        Stop::Quit => quit(state, sessions),
        Stop::Update { .. } => crate::restart_window::confirm_stop_all(state, sessions),
        Stop::WouldEnd(_) => crate::restart_window::confirm_would_end(state),
    }
}

thread_local! {
    static STOPPED: RefCell<Option<weave_desktop::Sender<Result<(), String>>>> =
        const { RefCell::new(None) };
}

/// Called by the window setup: the way the end of a stop comes back.
pub(crate) fn hear_stops(stopped: weave_desktop::Sender<Result<(), String>>) {
    STOPPED.with(|s| *s.borrow_mut() = Some(stopped));
}

/// Stops everything and closes the window. A rustermd is waited for on another
/// thread, and the window closes only after it has stopped.
fn quit(state: Shared, sessions: &Rc<Sessions>) {
    let waits = state
        .0
        .with(|h| h.restart_ask.as_ref().is_some_and(|ask| ask.stopping));
    if waits {
        return;
    }
    crate::apply_details(state, sessions);
    // The shells end now; their Claude ids stay saved.
    state.1.update(|h| h.quit_confirmed = true);
    let answer = STOPPED.with(|s| s.borrow().clone());
    match (sessions.daemon_socket(), answer) {
        (Some(socket), Some(answer)) => {
            state.1.update(|h| {
                if let Some(ask) = &mut h.restart_ask {
                    ask.stopping = true;
                    ask.failed = None;
                    if let Some(shown) = ask.then.take() {
                        ask.check = shown;
                    }
                }
            });
            std::thread::spawn(move || {
                answer.send(crate::daemon_upgrade::stop(&socket));
            });
        }
        // The window's own shells.
        _ => {
            state.1.update(|h| h.restart_ask = None);
            sessions.shutdown_all();
            crate::end_window(state, sessions);
        }
    }
}

/// The stop of "stop all and quit" ended.
pub(crate) fn stopped(state: Shared, sessions: &Rc<Sessions>, result: Result<(), String>) {
    match result {
        Ok(()) => {
            state.1.update(|h| h.restart_ask = None);
            crate::end_window(state, sessions);
        }
        Err(reason) => state.1.update(|h| {
            h.quit_confirmed = false;
            h.tabs_end(false);
            if let Some(ask) = &mut h.restart_ask {
                (ask.stopping, ask.failed) = (false, Some(reason));
            }
        }),
    }
}

/// The look `seq` ended. What it changed is applied also when the question is
/// gone, as no wake will come for it.
pub(crate) fn checked(state: Shared, sessions: &Rc<Sessions>, seq: u64, outcome: ScanOutcome) {
    let unsure = match outcome {
        ScanOutcome::Done(pass) => {
            for &id in &pass.changed {
                crate::apply_claude(state, sessions, id);
            }
            for &id in &pass.changed {
                settle(state, sessions, id);
            }
            Some(pass.unsure)
        }
        ScanOutcome::TimedOut | ScanOutcome::Unavailable => None,
    };
    // The answers of the disk can be here already. The stop goes on with them,
    // under another number.
    crate::resume_look::looked(state, sessions);
    let Some(ask) = state.0.with(|h| h.restart_ask.clone()) else {
        return;
    };
    if ask.seq != seq || ask.check != Check::Checking {
        return;
    }
    // Some ids are still being decided: that is part of the look.
    let unsure = match unsure {
        Some(unsure) if state.0.with(Rusterm::has_open_looks) => {
            if crate::resume_look::stop_waits(state, seq, &unsure) {
                return;
            }
            None
        }
        other => other,
    };
    state.1.update(|h| h.looks.no_wait());
    let check = match unsure {
        None => Check::Failed,
        Some(unsure) => match state.0.with(|h| h.not_resumable(&unsure)) {
            missing if missing.names.is_empty() => Check::Clean,
            missing => Check::Missing(missing),
        },
    };
    match &ask.then {
        Some(then) if check == Check::Clean || check == *then => {
            persist(state, sessions, seq, check.clone());
        }
        _ => state.1.update(|h| {
            if let Some(ask) = &mut h.restart_ask {
                (ask.check, ask.then) = (check.clone(), None);
            }
        }),
    }
}

#[cfg(test)]
#[path = "stop_check_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "agy_stop_tests.rs"]
mod agy_tests;
