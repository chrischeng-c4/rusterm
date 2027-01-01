//! When a saved tab starts (#217): the shown one and the pinned ones with the
//! window, every other one when it is first shown. The rules are in
//! docs/restart-window.md, "Resume a tab when it is first shown".

use std::cell::Cell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use weave_desktop::Sender;

use crate::daemon::SessionInfo;
use crate::live::SessionId;
use crate::names::CLI;
use crate::resume_guard::{Answer, Guard, Places};
use crate::resume_once::{self, Look, Pending, Place};
use crate::sessions::{NoShell, Sessions, Tab};
use crate::{apply_started_session, claude_session, git_head};
use crate::{Program, Rusterm, Session, Status};

/// How many pinned tabs start at a time.
const GROUP: usize = 4;
/// After this long a group no longer holds the next one.
const GROUP_WAITS: Duration = Duration::from_secs(10);

thread_local! {
    static WAITS: Cell<Duration> = const { Cell::new(GROUP_WAITS) };
}

/// For tests: how long a group holds the next one, in the windows of this
/// thread. A busy computer can need more than 10 s to start a few shells.
#[doc(hidden)]
pub fn set_group_wait(wait: Duration) {
    WAITS.with(|waits| waits.set(wait));
}

/// After this long without a report of Claude, a text for it is dropped.
const TEXT_WAITS: Duration = Duration::from_secs(60);

thread_local! {
    static TEXTS: Cell<Duration> = const { Cell::new(TEXT_WAITS) };
}

/// For tests: how long a text waits, in the windows of this thread.
#[doc(hidden)]
pub fn set_text_wait(wait: Duration) {
    TEXTS.with(|texts| texts.set(wait));
}

pub(crate) fn text_wait() -> Duration {
    TEXTS.with(Cell::get)
}

/// What a thread of a start tells the window.
pub(crate) enum Told {
    /// The shell of a tab, or why there is none.
    Started {
        start: Start,
        shell: Result<Box<SessionInfo>, NoShell>,
    },
    /// The branches of the tabs that have no shell, by tab id.
    Branches(Vec<(String, String)>),
    /// The group with this number has had its time.
    GroupIsLate(u64),
    /// The texts for some tab have had their time.
    TextsAreLate,
    /// What became of the text that was typed into the tab.
    TextIsDone {
        tab_id: String,
        answer: serde_json::Value,
        /// Whether remaining held keys/texts for this tab must be dropped as
        /// not delivered (for example after `NotShown` left an unconfirmed
        /// draft in a reporting agent's input box).
        stop_rest: bool,
    },
}

/// A start that is on its way: the tab says so until its terminal can be shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Starting {
    number: u64,
    /// The resume line is in the shell, or will not be typed.
    pub(crate) checked: bool,
}

/// One start of one tab. A tab that is closed and opened again keeps its id,
/// so each start has a number too.
#[derive(Clone, Debug)]
pub(crate) struct Start {
    tab_id: String,
    number: u64,
    /// See [`Rusterm::holders_gone`].
    gone: Option<SystemTime>,
    /// An earlier window has started the shell.
    left: bool,
}

#[derive(Default)]
pub(crate) struct Starts {
    /// `None` in a window of a unit test: its shells start at once.
    pub(crate) tx: Option<Sender<Told>>,
    last: u64,
    /// The pinned tabs whose group has not come yet.
    waiting: VecDeque<String>,
    group: Vec<String>,
    group_number: u64,
    /// The group had its time while the window was about to end.
    late: bool,
    gone: Option<SystemTime>,
    /// Shells that a former start of a tab found while a new one is on its
    /// way, by tab id. The new one may find the same shell.
    spare: Vec<(String, SessionId)>,
}

impl Session {
    /// Whether the tab has a conversation, or waits for one.
    pub(crate) fn has_conversation(&self) -> bool {
        self.waiting_agy().is_some() || self.has_claude_conversation()
    }

    pub(crate) fn has_claude_conversation(&self) -> bool {
        [&self.claude_session_id, &self.waiting_claude_session_id]
            .into_iter()
            .flatten()
            .any(|id| claude_session::is_valid_session_id(id))
    }

    /// Whether the conversation of the tab was seen in it, and not its end.
    pub(crate) fn runs_its_own(&self) -> bool {
        self.claude_session_id.is_some() && !self.resume_pending
    }

    /// A saved Claude tab in which nothing runs yet.
    pub(crate) fn not_started(&self) -> bool {
        self.live.is_none()
            && self.starting.is_none()
            && self.exit.is_none()
            && self.has_conversation()
    }

    /// A saved Claude tab without a shell, also when that is on its way: with
    /// the tab its conversation would be lost.
    pub(crate) fn is_still_to_resume(&self) -> bool {
        self.live.is_none() && self.exit.is_none() && self.has_conversation()
    }

    /// A tab whose shell is on its way.
    pub(crate) fn is_starting_shell(&self) -> bool {
        self.live.is_none() && self.starting.is_some()
    }

    /// Puts the status of the last run aside: nothing runs, so it must not
    /// count. The file keeps it.
    fn park(&mut self) {
        if self.status != Status::Idle {
            self.parked_status = Some(self.status);
            self.status = Status::Idle;
        }
    }
}

impl Rusterm {
    pub(crate) fn place_of(&self, tab_id: &str) -> Option<Place> {
        self.profiles.iter().enumerate().find_map(|(p, desk)| {
            desk.workspaces.iter().enumerate().find_map(|(w, ws)| {
                let t = ws.sessions.iter().position(|tab| tab.tab_id == tab_id)?;
                Some((p, w, t))
            })
        })
    }

    fn tab_mut(&mut self, (p, w, t): Place) -> &mut Session {
        &mut self.profiles[p].workspaces[w].sessions[t]
    }

    /// Whether the tab that keeps the conversation of `loser` surely has it: it
    /// is still to be started, or its Claude is seen in it (#125). A shell
    /// without Claude lets an old id go at its next look, or when it ends.
    fn is_surely_held(&self, loser: Place, losers: &[Place]) -> bool {
        let id = &self.tab_at(loser).claude_session_id;
        self.holds_for_good(id.as_deref(), losers)
    }

    /// Whether no tab that has `id`, but those in `but`, may let it go.
    pub(crate) fn holds_for_good(&self, id: Option<&str>, but: &[Place]) -> bool {
        let desks = self.profiles.iter().enumerate();
        desks
            .flat_map(|(p, desk)| {
                desk.workspaces.iter().enumerate().flat_map(move |(w, ws)| {
                    ws.sessions
                        .iter()
                        .enumerate()
                        .map(move |(t, tab)| ((p, w, t), tab))
                })
            })
            .filter(|(place, tab)| !but.contains(place) && tab.claude_session_id.as_deref() == id)
            .all(|(_, tab)| {
                tab.live.is_none()
                    || tab.exit.is_none() && tab.program == Program::Claude && !tab.resume_pending
            })
    }

    fn is_shown(&self, (p, w, t): Place) -> bool {
        p == self.profile_index && w == self.selected && t == self.workspaces[w].selected
    }

    /// What the window does with the saved Claude tabs before it shows any:
    /// one conversation stays in one tab, the attached tabs say why theirs
    /// waits, and the pinned tabs are put in line. It starts nothing.
    pub(crate) fn sort_out_saved_tabs(&mut self, sessions: &Sessions) {
        let losers = self.also_holding();
        // Those whose conversation is kept by a tab that may let it go.
        let unsure: Vec<bool> = losers
            .iter()
            .map(|&loser| !self.is_surely_held(loser, &losers))
            .collect();
        let mut gave_up = Vec::new();
        for (place, unsure) in losers.into_iter().zip(unsure) {
            let binding = self.profiles[place.0].profile.binding();
            let tab = self.tab_mut(place);
            if tab.live.is_none() {
                // Another one that it waits for is still its own to resume.
                let own = tab.claude_session_id.clone();
                let other = tab.waiting_claude_session_id.take();
                let other = other.filter(|other| own.as_ref() != Some(other));
                if unsure {
                    resume_once::wait_for_its_own(tab, other);
                } else {
                    if let Some(id) = own {
                        let mut binding = binding;
                        binding.auth_source = tab.auth_source;
                        gave_up.push((tab.tab_id.clone(), id, binding));
                    }
                    resume_once::leave_the_conversation(tab);
                    tab.waiting_claude_session_id = other;
                }
                tab.tidy_waiting();
            }
        }
        for (tab_id, id, binding) in gave_up {
            self.note_left(&tab_id, &id, &binding);
        }
        for (place, id) in self.waiting_for_another() {
            self.tab_mut(place).stop_waiting_for(&id);
        }
        self.say_why_attached_tabs_wait(sessions);
        self.resume_left_shells(sessions);
        let mut without_shell = Vec::new();
        for desk in &mut self.profiles {
            for tab in desk.workspaces.iter_mut().flat_map(|w| &mut w.sessions) {
                if tab.not_started() {
                    tab.park();
                    without_shell.extend(tab.path.clone().map(|path| (tab.tab_id.clone(), path)));
                }
            }
        }
        self.read_branches(without_shell);
        let (first, others): (Vec<_>, Vec<_>) = self
            .profiles
            .iter()
            .enumerate()
            .partition(|(p, _)| *p == self.profile_index);
        self.starts.waiting = first
            .into_iter()
            .chain(others)
            .flat_map(|(_, desk)| &desk.workspaces)
            .flat_map(|ws| &ws.sessions)
            .filter(|tab| tab.pinned && tab.not_started())
            .map(|tab| tab.tab_id.clone())
            .collect();
        self.starts.gone = self.holders_gone;
    }

    /// An earlier window can have ended between the shell of a tab and its
    /// resume line. The line counts as input, so nothing was typed then.
    fn resume_left_shells(&mut self, sessions: &Sessions) {
        let mut left = Vec::new();
        let mut asked = Vec::new();
        for (p, desk) in self.profiles.iter().enumerate() {
            for (w, ws) in desk.workspaces.iter().enumerate() {
                for (t, tab) in ws.sessions.iter().enumerate() {
                    let live = tab.live.and_then(|id| sessions.live(id));
                    let live = live
                        .filter(|live| live.exit().is_none() && live.claude_session().is_none());
                    let waits = tab.resume_pending && tab.claude_session_id.is_some();
                    let Some(live) = live.filter(|_| waits && !tab.reported) else {
                        continue;
                    };
                    if !tab.has_conversation() {
                    } else if live.transport().user_input_seq() == 0 {
                        left.push(((p, w, t), tab.tab_id.clone()));
                    } else {
                        // The line is typed, and its Claude may be on the way.
                        asked.push(tab.tab_id.clone());
                    }
                }
            }
        }
        for tab_id in asked {
            self.await_claude(&tab_id);
        }
        for (place, tab_id) in left {
            self.await_claude(&tab_id);
            let number = self.starts.last + 1;
            self.starts.last = number;
            self.tab_mut(place).starting = Some(Starting {
                number,
                checked: false,
            });
            let start = Start {
                tab_id,
                number,
                gone: None,
                left: true,
            };
            self.check_and_resume(place, &start, sessions);
        }
    }

    /// The notices of the attached tabs that wait for a conversation.
    fn say_why_attached_tabs_wait(&mut self, sessions: &Sessions) {
        let places = Places::current();
        let mut notes = Vec::new();
        let mut later = Vec::new();
        let mut agys = Vec::new();
        let mut boths = Vec::new();
        for desk in &self.profiles {
            let binding = desk.profile.binding();
            let mut guard = None;
            for tab in desk.workspaces.iter().flat_map(|w| &w.sessions) {
                let agy = tab.waiting_agy().filter(|_| !tab.asked_agy());
                if let Some(id) = agy.filter(|_| tab.live.is_some() && !tab.runs_its_own()) {
                    // With one of each, which comes first is in the transcripts.
                    match tab.has_claude_conversation() {
                        true => boths.push((tab.clone(), binding.clone())),
                        false => agys.push((tab.tab_id.clone(), id.to_owned())),
                    }
                    continue;
                }
                let waits = tab.waiting_claude_session_id.as_ref();
                let Some(id) = waits
                    .filter(|id| tab.live.is_some() && Some(*id) != tab.claude_session_id.as_ref())
                    .filter(|_| !tab.runs_its_own())
                else {
                    continue;
                };
                let guard = guard.get_or_insert_with(|| {
                    let guard = Guard::of(&places, &binding.profile_id);
                    match self.holders_gone {
                        Some(at) => guard.holders_gone(at),
                        None => guard,
                    }
                });
                match guard.ask(id) {
                    // It has to be watched first.
                    Answer::Free(free) if free.written.is_some() => {
                        later.push((tab.tab_id.clone(), id.clone()));
                    }
                    answer => {
                        let state = guard.state(&answer);
                        notes.push((tab.tab_id.clone(), id.clone(), state, binding.clone()));
                    }
                }
            }
        }
        for (tab, id, state, binding) in notes {
            self.note(&tab, &id, state, &binding);
        }
        for (tab, id) in later {
            self.check_first(&tab, &id, sessions);
        }
        for (tab, id) in agys {
            self.check_agy_first(&tab, &id);
        }
        for (tab, binding) in boths {
            self.check_both_first(tab, places.clone(), binding);
        }
    }

    /// The file does not have the branches, and the window reads no checkout
    /// itself.
    fn read_branches(&self, tabs: Vec<(String, PathBuf)>) {
        let Some(tx) = self.starts.tx.clone().filter(|_| !tabs.is_empty()) else {
            return;
        };
        std::thread::spawn(move || {
            let branch = |(tab, path): (String, PathBuf)| Some((tab, git_head::branch_for(&path)?));
            tx.send(Told::Branches(
                tabs.into_iter().filter_map(branch).collect(),
            ));
        });
    }

    /// Starts the shell of the shown tab, if it has none. Every way to show a
    /// tab comes through here.
    pub(crate) fn start_shown(&mut self, sessions: &Sessions) {
        // It holds for the tabs that start with the window.
        let gone = self.holders_gone.take();
        let shown = self.current().and_then(crate::Workspace::current);
        if let Some(tab) = shown.map(|tab| tab.tab_id.clone()) {
            self.start_tab(&tab, gone, sessions);
        }
    }

    /// Starts the shell of the tab, once, and resumes its conversation when
    /// nothing else has it. With `rustermd` the shell is asked for on a thread
    /// of its own.
    pub(crate) fn start_tab(
        &mut self,
        tab_id: &str,
        gone: Option<SystemTime>,
        sessions: &Sessions,
    ) {
        let Some(place) = self.place_of(tab_id) else {
            return;
        };
        let shown = self.is_shown(place);
        let mut binding = self.profiles[place.0].profile.binding();
        let workspace = self.profiles[place.0].workspaces[place.1].name.clone();
        let number = self.starts.last + 1;
        let tab = self.tab_mut(place);
        if tab.live.is_some() || tab.starting.is_some() {
            return;
        }
        binding.auth_source = tab.auth_source;
        tab.starting = Some(Starting {
            number,
            checked: false,
        });
        if let Some(status) = tab.parked_status.take() {
            tab.status = status;
        }
        // Until a Claude is seen in it, or its shell ends: a plain shell must
        // not clear the id. Also when its shell cannot start now.
        tab.resume_pending = tab.claude_session_id.is_some();
        let path = tab.path.clone();
        if tab.has_conversation() {
            self.await_claude(tab_id);
        }
        self.starts.last = number;
        // Nothing of an earlier start goes into this one.
        sessions.drop_kept(tab_id, None);
        let start = Start {
            tab_id: tab_id.to_owned(),
            number,
            gone,
            left: false,
        };
        if let Some(tx) = self.starts.tx.clone() {
            let of = start.clone();
            let tell = move |shell: Result<SessionInfo, NoShell>| {
                let shell = shell.map(Box::new);
                tx.send(Told::Started { start: of, shell });
            };
            let path = path.as_deref();
            if sessions.start_off_thread(tab_id, path, &workspace, &binding, tell) {
                return;
            }
        }
        let started = sessions.start_in(tab_id, path.as_deref(), Some(&workspace), shown, &binding);
        self.has_shell(place, started, &start, sessions);
    }

    /// Takes what a thread of a start has told.
    pub(crate) fn heard_of_start(&mut self, told: Told, sessions: &Sessions) {
        match told {
            Told::Started { start, shell } => {
                let place = self.place_of(&start.tab_id).filter(|&place| {
                    let tab = self.tab_at(place);
                    tab.live.is_none() && tab.starting.is_some_and(|s| s.number == start.number)
                });
                let Some(place) = place else {
                    // The tab was closed meanwhile, and perhaps opened again.
                    let now = self.place_of(&start.tab_id);
                    if now.is_none() {
                        sessions.drop_kept(&start.tab_id, None);
                    }
                    if let Ok(info) = shell {
                        self.starts.spare.push((start.tab_id.clone(), info.id));
                    }
                    if !now.is_some_and(|now| self.tab_at(now).is_starting_shell()) {
                        self.close_spare(&start.tab_id, sessions);
                    }
                    return;
                };
                let path = self.tab_at(place).path.clone();
                let shell = shell.map(|info| *info);
                let started = sessions.attach_spawned(&start.tab_id, path.as_deref(), shell);
                let live = started.live.and_then(|id| sessions.live(id));
                self.has_shell(place, started, &start, sessions);
                self.close_spare(&start.tab_id, sessions);
                let takes_keys = !self.tab_at(place).has_conversation();
                if let Some(live) = live.filter(|_| takes_keys && self.is_shown(place)) {
                    live.keep_start_field();
                }
            }
            Told::Branches(all) => {
                for (tab_id, branch) in all {
                    if let Some(place) = self.place_of(&tab_id) {
                        let tab = self.tab_mut(place);
                        if tab.live.is_none() {
                            tab.branch = Some(branch);
                        }
                    }
                }
            }
            Told::GroupIsLate(number) => {
                if number == self.starts.group_number {
                    self.starts.late = true;
                    if self.next_group_is_due(sessions) {
                        self.start_next_group(sessions);
                    }
                }
            }
            Told::TextsAreLate => {
                self.move_texts(sessions);
                self.move_queued_messages(sessions);
            }
            Told::TextIsDone {
                tab_id,
                answer,
                stop_rest,
            } => self.heard_of_text(&tab_id, &answer, stop_rest),
        }
    }

    /// No start of the tab is on its way any more that may find these.
    fn close_spare(&mut self, tab_id: &str, sessions: &Sessions) {
        self.starts.spare.retain(|(tab, id)| {
            if tab == tab_id {
                sessions.close_unused(*id);
            }
            tab != tab_id
        });
    }

    fn has_shell(&mut self, place: Place, started: Session, start: &Start, sessions: &Sessions) {
        let shown = self.is_shown(place);
        let tab = self.tab_mut(place);
        apply_started_session(tab, started);
        let live = tab.live.and_then(|id| sessions.live(id));
        if let Some(live) = &live {
            live.set_visible(shown);
        }
        // What was typed while it started goes in first. A shell that did not
        // start gets none of it.
        match live.filter(|_| !tab.has_conversation()) {
            Some(live) => {
                if let Some(kept) = sessions.take_kept(&start.tab_id) {
                    kept.type_into(&live);
                }
            }
            None => sessions.drop_kept(&start.tab_id, Some(crate::typed_ahead::NOT_STARTED)),
        }
        self.check_and_resume(place, start, sessions);
    }

    /// Asks whether the conversation of the tab is free, and types the resume
    /// line into its shell then.
    fn check_and_resume(&mut self, place: Place, start: &Start, sessions: &Sessions) {
        let mut binding = self.profiles[place.0].profile.binding();
        let tab = self.tab_mut(place);
        binding.auth_source = tab.auth_source;
        let live = tab.live.and_then(|id| Some((id, sessions.live(id)?)));
        let Some((id, live)) = live else {
            tab.starting = None;
            return;
        };
        if !tab.has_conversation() {
            tab.starting = None;
            return;
        }
        // Asked now, and not at the start of the window: the conversation may
        // have been opened elsewhere since.
        let tab = Box::new(tab.clone());
        let held = self
            .profiles
            .iter()
            .flat_map(|desk| &desk.workspaces)
            .flat_map(|ws| &ws.sessions)
            .filter(|other| other.tab_id != tab.tab_id)
            .filter_map(crate::resume_look::own_by_now)
            .collect();
        self.watch_for_writers(vec![Pending {
            tab_id: start.tab_id.clone(),
            live: id,
            binding,
            places: Places::current(),
            input_seq: live.transport().user_input_seq(),
            user_keys: live.transport().user_keys(),
            seen: tab.claude_session_id.clone(),
            look: Look::First {
                tab,
                held,
                gone: start.gone,
                left: start.left.then(|| Arc::clone(live.transport())),
            },
        }]);
    }

    /// Shows the terminals that are ready for it: the resume line is typed or
    /// refused, and the shell has written something. Keys that came before the
    /// line would stop it. A tab in the background is not looked at for its
    /// first screen, and an ended shell has its last one.
    pub(crate) fn settle_starts(&mut self, sessions: &Sessions) {
        let shown = self.shown_live();
        for id in self.starting_shells() {
            let Some(live) = sessions.live(id) else {
                continue;
            };
            let ended = live.exit().is_some();
            let has_screen = shown != Some(id) || live.has_written();
            let all = self.profiles.iter_mut().flat_map(|p| &mut p.workspaces);
            let mut tabs = all.flat_map(|w| &mut w.sessions);
            if let Some(tab) = tabs.find(|tab| tab.live == Some(id)) {
                if ended || (has_screen && tab.starting.is_some_and(|s| s.checked)) {
                    tab.starting = None;
                }
            }
        }
    }

    fn starting_shells(&self) -> Vec<SessionId> {
        let all = self.profiles.iter().flat_map(|p| &p.workspaces);
        let tabs = all.flat_map(|w| &w.sessions);
        tabs.filter(|tab| tab.starting.is_some())
            .filter_map(|tab| tab.live)
            .collect()
    }

    /// How many tabs have asked for a shell that has not come yet.
    pub(crate) fn asked_shells(&self) -> usize {
        let all = self.profiles.iter().flat_map(|p| &p.workspaces);
        all.flat_map(|w| &w.sessions)
            .filter(|tab| tab.live.is_none() && tab.starting.is_some())
            .count()
    }

    /// Whether this shell belongs to a start that is on its way.
    pub(crate) fn is_starting(&self, id: SessionId) -> bool {
        self.starting_shells().contains(&id)
    }

    pub(crate) fn shown_is_starting(&self) -> bool {
        self.current()
            .and_then(crate::Workspace::current)
            .is_some_and(|tab| tab.starting.is_some())
    }

    /// Whether the next pinned tabs can start now.
    pub(crate) fn next_group_is_due(&self, sessions: &Sessions) -> bool {
        !self.quit_confirmed
            && !self.starts.waiting.is_empty()
            && (self.starts.late
                || !self
                    .starts
                    .group
                    .iter()
                    .any(|tab| self.is_on_its_way(tab, sessions)))
    }

    /// Whether the tab holds the next group: it is pinned, and its Claude has
    /// neither reported yet nor been refused.
    fn is_on_its_way(&self, tab_id: &str, sessions: &Sessions) -> bool {
        let Some(place) = self.place_of(tab_id) else {
            return false;
        };
        let tab = self.tab_at(place);
        let ready = tab.reported && tab.program == Program::Claude;
        let noticed = self.notice(tab_id).is_some_and(|notice| !notice.left);
        if !tab.pinned || tab.exit.is_some() || ready || noticed {
            return false;
        }
        let failed = |id| matches!(sessions.tab(id), Some(Tab::Failed(_)) | None);
        tab.starting.is_some() || (tab.claude_session_id.is_some() && !tab.live.is_none_or(failed))
    }

    /// Starts the next pinned tabs. A tab that was closed, unpinned or shown
    /// meanwhile is not among them.
    pub(crate) fn start_next_group(&mut self, sessions: &Sessions) {
        let gone = self.starts.gone;
        self.starts.group.clear();
        self.starts.late = false;
        self.starts.group_number += 1;
        while self.starts.group.len() < GROUP {
            let Some(tab_id) = self.starts.waiting.pop_front() else {
                break;
            };
            let due = self.place_of(&tab_id).is_some_and(|place| {
                let tab = self.tab_at(place);
                tab.pinned && tab.not_started()
            });
            if due {
                self.start_tab(&tab_id, gone, sessions);
                self.starts.group.push(tab_id);
            }
        }
        if self.starts.waiting.is_empty() {
            return;
        }
        if let Some(tx) = self.starts.tx.clone() {
            let number = self.starts.group_number;
            let wait = WAITS.with(Cell::get);
            let timer = std::thread::Builder::new().name("tab-group".into());
            let told = timer.spawn(move || {
                std::thread::sleep(wait);
                tx.send(Told::GroupIsLate(number));
            });
            if let Err(error) = told {
                eprintln!("{CLI}: a group of pinned tabs has no time limit: {error}");
            }
        }
    }
}

#[cfg(test)]
impl Rusterm {
    /// Shows every saved tab once, one after the other. What waits for the
    /// check of its conversation is in `pending_resume` then.
    pub(crate) fn start_every_tab(&mut self, sessions: &Sessions) {
        self.sort_out_saved_tabs(sessions);
        let gone = self.holders_gone.take();
        let all = self.profiles.iter().flat_map(|p| &p.workspaces);
        let tabs = all.flat_map(|w| &w.sessions);
        let cold: Vec<_> = tabs.filter(|tab| tab.not_started()).collect();
        let cold: Vec<_> = cold.iter().map(|tab| tab.tab_id.clone()).collect();
        for tab in cold {
            self.start_tab(&tab, gone, sessions);
        }
    }

    /// [`Self::start_every_tab`], and what the checks say.
    pub(crate) fn resume_every_tab(&mut self, sessions: &Sessions) {
        self.start_every_tab(sessions);
        let pending = std::mem::take(&mut self.pending_resume);
        self.resume_confirmed(resume_once::look(pending), sessions);
        self.settle_starts(sessions);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resume_guard::tests::{open, rusterm, tab, Home};
    use weave_desktop::testing::Harness;

    /// A new tab has no shell for a moment. Its profile is not empty (#174).
    #[test]
    fn a_tab_whose_shell_is_on_its_way_is_in_use() {
        let mut new = tab(None, None);
        new.starting = Some(Starting {
            number: 1,
            checked: false,
        });
        assert!(rusterm(vec![new]).has_tabs_in_use());
    }

    /// A tab with the conversation `own` starts, while the disk is late (#298):
    /// another tab still has "own", and "y" was seen in it.
    fn start_beside_a_late_look(own: &str) -> (Harness, std::rc::Rc<Sessions>, Rusterm) {
        let (harness, _, sessions) = open(rusterm(Vec::new()), Some("/var/empty".into()));
        let mut other = tab(Some("own"), Some("x"));
        other.live = Some(77);
        let mut starts = tab(Some(own), None);
        let binding = crate::profiles::Binding {
            profile_id: crate::profiles::DEFAULT.to_owned(),
            auth_source: starts.auth_source,
        };
        let shell = sessions.start_in(&starts.tab_id, None, Some("home"), true, &binding);
        starts.live = shell.live;
        let start = Start {
            tab_id: starts.tab_id.clone(),
            number: 1,
            gone: None,
            left: false,
        };
        let mut shown = rusterm(vec![other, starts]);
        shown.looks.desk = Some(crate::resume_look::Desk {
            ask: Box::new(|_| {}),
            forget: Box::new(|_| {}),
            answers: Arc::default(),
        });
        let seen = crate::claude_session::ClaudeSessionInfo {
            id: "y".to_owned(),
            name: None,
            resumed: None,
            derived: false,
            auto: false,
            inner: false,
        };
        shown.session_changed(77, None, None, Some(&seen), false);
        let first = &shown.workspaces[0].sessions[0].claude_session_id;
        assert_eq!(first.as_deref(), Some("own"));
        shown.check_and_resume((0, 0, 1), &start, &sessions);
        (harness, sessions, shown)
    }

    #[test]
    fn the_check_of_a_start_knows_the_conversation_that_was_seen_in_another_tab() {
        let (_harness, _sessions, shown) = start_beside_a_late_look("y");
        let Look::First { held, .. } = &shown.pending_resume[0].look else {
            panic!("it was asked already");
        };
        assert_eq!(Vec::from_iter(held), ["y"]);
    }

    /// The other tab gives it up when the disk answers: if the one that starts
    /// did so too, no tab had it.
    #[test]
    fn a_tab_that_starts_keeps_the_conversation_that_another_one_is_leaving() {
        let home = Home::new();
        for id in ["own", "x", "y"] {
            home.said(id);
        }
        let (_harness, sessions, mut shown) = start_beside_a_late_look("own");
        let pending = std::mem::take(&mut shown.pending_resume);
        shown.resume_confirmed(crate::resume_once::look(pending), &sessions);
        let kept = &shown.workspaces[0].sessions[1];
        let ids = [&kept.claude_session_id, &kept.waiting_claude_session_id];
        assert!(ids.contains(&&Some("own".to_owned())), "{ids:?}");
    }

    #[test]
    fn a_group_that_was_late_while_the_window_ended_goes_on_when_it_stays() {
        let (_harness, _, sessions) = open(rusterm(Vec::new()), Some("/var/empty".into()));
        let mut on_its_way = tab(Some("x"), None);
        on_its_way.pinned = true;
        on_its_way.starting = Some(Starting {
            number: 1,
            checked: false,
        });
        let mut shown = rusterm(vec![on_its_way, tab(Some("y"), None)]);
        let tabs = &shown.workspaces[0].sessions;
        let (first, next) = (tabs[0].tab_id.clone(), tabs[1].tab_id.clone());
        shown.starts.group = vec![first];
        shown.starts.waiting = VecDeque::from([next]);
        let number = shown.starts.group_number;
        shown.quit_confirmed = true;
        shown.heard_of_start(Told::GroupIsLate(number), &sessions);
        assert_eq!(shown.starts.waiting.len(), 1);
        assert!(!shown.next_group_is_due(&sessions));
        // The stop has failed, and the window stays.
        shown.quit_confirmed = false;
        assert!(shown.next_group_is_due(&sessions));
        shown.start_next_group(&sessions);
        assert_eq!(shown.starts.waiting.len(), 0);
    }
}
