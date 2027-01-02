//! One conversation is resumed in one tab (#125). A saved state can hold the
//! same Claude session id twice, as an older Hangar could save a wrong one;
//! two `claude --resume` of it would write one transcript from two places.

use crate::names::CLI;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use crate::claude_session::{is_valid_session_id, ClaudeSessionInfo};
use crate::held_text::{NO_PROMPT, TAKEN};
use crate::profiles::{Binding, DEFAULT};
use crate::resume_guard::{Answer, Free, Guard, Places, Why, WATCH};
use crate::resume_look::Held;
use crate::resume_notice::State;
use crate::sessions::Sessions;
use crate::terminal::Prompt;
use crate::transport::SessionTransport;
use crate::{Program, Rusterm, Session, Status};

/// A tab whose conversation is asked about off the thread that draws.
pub(crate) struct Pending {
    pub tab_id: String,
    pub live: crate::live::SessionId,
    pub binding: Binding,
    pub places: Places,
    /// What the user had typed into the shell by then.
    pub input_seq: u64,
    /// Keys typed by the user in this window by then.
    pub user_keys: u64,
    /// The saved id of the tab then. Another one later is another Claude.
    pub seen: Option<String>,
    pub look: Look,
}

/// What is left to ask.
pub(crate) enum Look {
    /// It was free; it is watched and looked at again.
    Again {
        saved: String,
        free: Free,
        /// The waiting id that the tab gets with it.
        waiting: Option<String>,
        /// The tab's own conversation, when `saved` is one that it waits for:
        /// it is asked about when `saved` is not free any more.
        own: Option<String>,
        /// Those that wait behind, asked when neither is free.
        further: Vec<String>,
        held: HashSet<String>,
        /// As in [`Look::First`]; its prompt is looked at again.
        left: Option<Arc<dyn SessionTransport>>,
    },
    /// Nothing was asked yet: the tab, and the ids that other tabs hold.
    First {
        tab: Box<Session>,
        held: HashSet<String>,
        /// For the move: when the recorded holders ended.
        gone: Option<SystemTime>,
        /// A shell that an earlier window left. Its line must be empty: what
        /// came over the control socket is not counted as typed.
        left: Option<Arc<dyn SessionTransport>>,
    },
}

/// What was found for a [`Pending`].
pub(crate) enum Found {
    Free {
        saved: String,
        end: String,
        /// The waiting id that the tab has with it.
        waiting: Option<String>,
    },
    /// The holder of the terminal looked, and typed it or not.
    Sent {
        saved: String,
        end: String,
        waiting: Option<String>,
        typed: bool,
    },
    Kept(String, State),
    /// As `Kept`, and another tab gets it under the id that it went on with,
    /// which is the last.
    Taken(String, State, String),
    /// Another tab has it; the waiting id that stays, and the id that the one
    /// that was given up went on with.
    Left(Option<String>, Option<String>),
    /// The shell is in use, so nothing is typed into it.
    InUse,
    /// The conversation of `agy` is the one to resume, when `state` says so.
    Agy {
        id: String,
        state: State,
    },
    /// Its line: the holder of the terminal looked, and typed it or not.
    AgySent {
        id: String,
        typed: bool,
    },
}

/// How long a shell that an earlier window left may take to its prompt.
const PROMPT_WAITS: Duration = Duration::from_secs(5);

/// Whether the shell shows an empty prompt. May wait.
fn at_prompt(transport: &dyn SessionTransport) -> bool {
    let start = Instant::now();
    loop {
        match transport.prompt() {
            Prompt::Ready => return true,
            Prompt::Typed => return false,
            _ if start.elapsed() > PROMPT_WAITS => return false,
            _ => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// Whether the conversation of `agy` of the tab was used after those of
/// Claude Code. When that cannot be told, Claude Code comes first.
pub(crate) fn agy_first(
    tab: &Session,
    (places, binding): (&Places, &Binding),
    gone: Option<SystemTime>,
    guards: &mut HashMap<(String, Option<SystemTime>), Guard>,
) -> bool {
    let Some(agy) = tab.waiting_agy() else {
        return false;
    };
    let (claude, waiting) = ids(tab);
    let claude: Vec<_> = claude.iter().chain(&waiting).map(String::as_str).collect();
    agy_used_last(agy, &claude, (places, &binding.profile_id), gone, guards)
}

/// The same of the ids alone: `agy` against the conversations `claude`.
pub(crate) fn agy_used_last(
    agy: &str,
    claude: &[&str],
    (places, profile): (&Places, &str),
    gone: Option<SystemTime>,
    guards: &mut HashMap<(String, Option<SystemTime>), Guard>,
) -> bool {
    if claude.is_empty() {
        return true;
    }
    let Some(agy) = crate::agy_resume::last_used(places.home.as_deref(), agy) else {
        return false;
    };
    // The same guard as the ask for Claude Code has, if it comes to that.
    let guard = guards.entry((profile.to_owned(), gone)).or_insert_with(|| {
        let guard = Guard::of(places, profile);
        match gone {
            Some(at) => guard.holders_gone(at),
            None => guard,
        }
    });
    claude
        .iter()
        .all(|id| guard.last_used(id).is_some_and(|at| at < agy))
}

/// Asks the guards, and waits once when something was written lately.
pub(crate) fn look(pending: Vec<Pending>) -> Vec<(Pending, Found)> {
    let mut guards: HashMap<(String, Option<SystemTime>), Guard> = HashMap::new();
    let mut ready: Vec<(Pending, Found)> = Vec::new();
    let mut again = Vec::new();
    for mut wait in pending {
        let found = match &mut wait.look {
            Look::Again { .. } => None,
            Look::First { left, .. } if left.as_deref().is_some_and(|left| !at_prompt(left)) => {
                Some(Found::InUse)
            }
            Look::First { tab, gone, .. }
                if agy_first(tab, (&wait.places, &wait.binding), *gone, &mut guards) =>
            {
                let id = tab.waiting_agy().unwrap_or_default().to_owned();
                let state = crate::agy_resume::check(wait.places.home.as_deref(), &id);
                Some(Found::Agy { id, state })
            }
            Look::First {
                tab,
                held,
                gone,
                left,
            } => {
                let profile = &wait.binding.profile_id;
                let guard = guards.entry((profile.clone(), *gone)).or_insert_with(|| {
                    let guard = Guard::of(&wait.places, profile);
                    match *gone {
                        Some(at) => guard.holders_gone(at),
                        None => guard,
                    }
                });
                match decide(tab, guard, |end| held.contains(end)) {
                    Ok((saved, free)) if !bring(guard, &wait.places, &wait.binding, &free) => {
                        let state = guard.unknown(&saved);
                        Some(Found::Kept(saved, state))
                    }
                    Ok((saved, free)) if free.written.is_none() => Some(Found::Free {
                        saved,
                        end: free.end,
                        waiting: tab.waiting_claude_session_id.clone(),
                    }),
                    Ok((saved, free)) => {
                        let waiting = tab.waiting_claude_session_id.clone();
                        let own = wait.seen.clone().filter(|own| *own != saved);
                        let further = behind(tab, &saved, own.as_ref());
                        wait.look = Look::Again {
                            saved,
                            free,
                            waiting,
                            own: own.filter(|own| is_valid_session_id(own)),
                            further,
                            held: std::mem::take(held),
                            left: left.take(),
                        };
                        None
                    }
                    Err(Refused {
                        why: Some((saved, why)),
                        gone_to,
                    }) => {
                        let state = guard.why(why);
                        Some(match gone_to {
                            Some(end) => Found::Taken(saved, state, end),
                            None => Found::Kept(saved, state),
                        })
                    }
                    Err(Refused { why: None, gone_to }) => {
                        let waiting = tab.waiting_claude_session_id.clone();
                        Some(Found::Left(waiting, gone_to))
                    }
                }
            }
        };
        match found {
            Some(found) => ready.push((wait, found)),
            None => again.push(wait),
        }
    }
    // At most twice: the second time for the own conversations of tabs whose
    // other one was not free any more.
    while !again.is_empty() {
        again = look_again(again, &mut ready);
    }
    ready
}

/// Watches what was written lately, and puts what it finds into `ready`. The
/// tabs whose own conversation has to be watched too are returned.
fn look_again(again: Vec<Pending>, ready: &mut Vec<(Pending, Found)>) -> Vec<Pending> {
    let mut later = Vec::new();
    std::thread::sleep(WATCH);
    #[cfg(test)]
    crate::resume_guard::test::WAITS.with(|waits| waits.set(waits.get() + 1));
    // All asked before any line is typed, so none is among the processes.
    let mut guards: HashMap<String, Guard> = HashMap::new();
    for mut wait in again {
        let Look::Again {
            saved,
            free,
            waiting,
            own,
            further,
            held,
            left,
        } = &mut wait.look
        else {
            continue;
        };
        let profile = &wait.binding.profile_id;
        let guard = guards
            .entry(profile.clone())
            .or_insert_with(|| Guard::of(&wait.places, profile));
        let answer = guard.confirm(saved, free);
        let found = match answer {
            // A text may have been sent meanwhile; the line would follow it.
            Answer::Free(_) if left.as_deref().is_some_and(|left| !at_prompt(left)) => Found::InUse,
            Answer::Free(_) => Found::Free {
                saved: saved.clone(),
                end: free.end.clone(),
                waiting: waiting.clone(),
            },
            _ => {
                // The notice is about this one, also when the own one is not
                // free either.
                let state = guard.state(&answer);
                let mut then: Vec<String> = own.take().into_iter().collect();
                then.append(further);
                let own = (0..then.len()).find_map(|at| match guard.ask(&then[at]) {
                    Answer::Free(free) if !held.contains(&free.end) => Some((at, free)),
                    _ => None,
                });
                let own = own.map(|(at, free)| (then.remove(at), free));
                match own {
                    Some((own, free)) if bring(guard, &wait.places, &wait.binding, &free) => {
                        let other = std::mem::replace(saved, own);
                        *waiting = Some(other);
                        if free.written.is_some() {
                            wait.look = Look::Again {
                                saved: std::mem::take(saved),
                                free,
                                waiting: waiting.take(),
                                own: None,
                                further: then,
                                held: std::mem::take(held),
                                left: left.take(),
                            };
                            later.push(wait);
                            continue;
                        }
                        if left.as_deref().is_some_and(|left| !at_prompt(left)) {
                            Found::InUse
                        } else {
                            Found::Free {
                                saved: saved.clone(),
                                end: free.end,
                                waiting: waiting.clone(),
                            }
                        }
                    }
                    _ => Found::Kept(saved.clone(), state),
                }
            }
        };
        ready.push((wait, found));
    }
    later
}

/// Whether nobody has typed into the tab since `seq`. The holder of the
/// terminal is asked, and without its answer it is `false`. May wait.
pub(crate) fn untouched(transport: &dyn SessionTransport, seq: u64) -> bool {
    transport.sync_state().is_ok() && transport.user_input_seq() == seq
}

/// Runs [`look`] off this thread, and hands what it found on.
pub(crate) fn watch(
    pending: Vec<Pending>,
    done: impl FnOnce(Vec<(Pending, Found)>) + Send + 'static,
) {
    std::thread::spawn(move || {
        done(look(pending));
    });
}

/// What a terminal in this process said at once, and whether a later answer
/// goes to the window.
type Told = Arc<Mutex<(Option<(Pending, Found)>, bool)>>;

/// Brings the answer of a line that is on its way. Dropped with a tab that
/// closed, it says that nothing was typed.
struct Telling {
    what: Option<(Pending, String, String, Option<String>)>,
    /// The line of `agy`, in place of `what`.
    agy: Option<(Pending, String)>,
    told: Told,
    tx: Option<weave_desktop::Sender<Vec<(Pending, Found)>>>,
}

impl Telling {
    fn tell(&mut self, typed: bool) {
        let (wait, found) = if let Some((wait, id)) = self.agy.take() {
            (wait, Found::AgySent { id, typed })
        } else if let Some((wait, saved, end, waiting)) = self.what.take() {
            let found = Found::Sent {
                saved,
                end,
                waiting,
                typed,
            };
            (wait, found)
        } else {
            return;
        };
        let mut told = self.told.lock().unwrap_or_else(PoisonError::into_inner);
        match &self.tx {
            Some(tx) if told.1 => {
                tx.send(vec![(wait, found)]);
            }
            _ => told.0 = Some((wait, found)),
        }
    }
}

impl Drop for Telling {
    fn drop(&mut self) {
        self.tell(false);
    }
}

/// The saved id and the waiting id of `tab`, as far as they are safe.
fn ids(tab: &Session) -> (Option<String>, Option<String>) {
    let safe = |id: &Option<String>| id.clone().filter(|id| is_valid_session_id(id));
    (
        safe(&tab.claude_session_id),
        safe(&tab.waiting_claude_session_id),
    )
}

fn say_kept(tab: &Session, id: &str) {
    eprintln!(
        "{CLI}: the tab {} does not resume {id}: it may still run",
        tab.session_name.as_deref().unwrap_or(&tab.tab_id),
    );
}

/// Makes `tab` a plain shell that waits for the conversation `id`, which was
/// not resumed. A tab with two ids keeps both as they are.
pub(crate) fn keep(tab: &mut Session, id: &str) {
    match ids(tab) {
        // As a resume that was asked and not done: a plain shell clears
        // nothing then.
        (Some(claude), Some(waiting)) if claude != waiting => {
            (tab.resume_pending, tab.own_waits) = (true, true);
        }
        _ => {
            tab.hold_conversations(None, Some(id.to_owned()), &[]);
            tab.resume_pending = false;
        }
    }
    tab.program = Program::Shell;
    tab.status = Status::Idle;
    tab.restored_status_pending = false;
}

/// Why [`decide`] resumes nothing.
#[derive(Default)]
pub(crate) struct Refused {
    /// The conversation that the notice is about, and why it is not resumed.
    /// Without one, the tab gave its own up.
    why: Option<(String, Why)>,
    /// Where that conversation went on, when another tab gets it there.
    gone_to: Option<String>,
}

/// Asks the guard for the conversation of `tab`, of two the one that was used
/// last. When it
/// is free, its end is the tab's saved id; else the tab is a plain shell that
/// keeps the id, and the reason is returned. `taken` says that another tab gets
/// the end. When the newer one is one that the tab waits for, and it is not free
/// or taken, the tab's own is resumed, if that is free, and the other one waits.
pub(crate) fn decide(
    tab: &mut Session,
    guard: &mut Guard,
    taken: impl Fn(&str) -> bool,
) -> Result<(String, Free), Refused> {
    let (claude, waiting) = ids(tab);
    let shown = claude.clone();
    let had_waiting = waiting.is_some();
    let (first, other) = match (claude, waiting) {
        (Some(claude), Some(waiting)) if claude != waiting => {
            if guard.last_used(&waiting) > guard.last_used(&claude) {
                (waiting, Some(claude))
            } else {
                (claude, Some(waiting))
            }
        }
        (claude, waiting) => (claude.or(waiting).ok_or_else(Refused::default)?, None),
    };
    // Its own conversation, when the one asked first is only waited for.
    let own = shown.clone().filter(|own| *own != first);
    let mut gone_to = None;
    let why = match guard.ask(&first) {
        Answer::Free(free) if !taken(&free.end) => {
            tab.claude_session_id = Some(free.end.clone());
            tab.waiting_claude_session_id = other.or_else(|| had_waiting.then(|| free.end.clone()));
            tab.tidy_waiting();
            tab.program = Program::Claude;
            return Ok((first, free));
        }
        Answer::Free(free) if shown.as_ref() == Some(&first) => {
            leave_the_conversation(tab);
            tab.waiting_claude_session_id = other;
            tab.tidy_waiting();
            return Err(Refused {
                why: None,
                gone_to: Some(free.end),
            });
        }
        Answer::Free(free) => {
            gone_to = Some(free.end);
            Why::Held
        }
        Answer::Held => Why::Held,
        Answer::Unknown => Why::Unknown,
    };
    if let Some(own) = own {
        // The notice is about the first one, so what is known of it stays when
        // the own one is not free either.
        let (job, by_hand) = (guard.job.take(), guard.by_hand.take());
        if let Answer::Free(free) = guard.ask(&own) {
            if !taken(&free.end) {
                tab.claude_session_id = Some(free.end.clone());
                tab.waiting_claude_session_id = Some(first);
                tab.program = Program::Claude;
                return Ok((own, free));
            }
        }
        (guard.job, guard.by_hand) = (job, by_hand);
    }
    let (job, by_hand) = (guard.job.take(), guard.by_hand.take());
    for further in behind(tab, &first, shown.as_ref()) {
        if let Answer::Free(free) = guard.ask(&further) {
            if !taken(&free.end) {
                resume_further(tab, &free, &further, &first);
                return Ok((further, free));
            }
        }
    }
    (guard.job, guard.by_hand) = (job, by_hand);
    keep(tab, &first);
    Err(Refused {
        why: Some((first, why)),
        gone_to,
    })
}

/// Those that are asked after the first one and the tab's own, when the tab
/// has more than two: the waiting one, if it was not asked, and the further
/// ones. A tab with two is asked about as before.
fn behind(tab: &Session, first: &str, own: Option<&String>) -> Vec<String> {
    if tab.further_waiting_session_ids.is_empty() {
        return Vec::new();
    }
    let asked = |id: &String| *id == first || own == Some(id);
    tab.all_waiting()
        .filter(|id| !asked(id) && is_valid_session_id(id))
        .cloned()
        .collect()
}

/// The tab resumes `further`, one that it waits for behind the others. All that
/// it had waits on, `first` as the one that the notice is about.
fn resume_further(tab: &mut Session, free: &Free, further: &str, first: &str) {
    let end = Some(free.end.clone());
    tab.hold_conversations(end, Some(first.to_owned()), &[further, &free.end]);
    tab.program = Program::Claude;
}

/// Copies what an older folder of a custom profile has more of. `false` when
/// that could not be done: the conversation must not be resumed then.
pub(crate) fn bring(guard: &mut Guard, places: &Places, binding: &Binding, free: &Free) -> bool {
    let Some(home) = places
        .home
        .as_deref()
        .filter(|_| binding.profile_id != DEFAULT)
    else {
        return true;
    };
    match guard.bring(&binding.config(home), &free.chain) {
        Ok(()) => true,
        Err(error) => {
            eprintln!("{CLI}: cannot copy the conversation {}: {error}", free.end);
            false
        }
    }
}

impl Session {
    /// Rusterm resumes `end` in the tab, while `other` waits. In a profile that
    /// was not seen signed in, `end` waits again when its Claude ends at once.
    pub(crate) fn resumes_one_of_two(
        &mut self,
        end: &str,
        other: Option<&String>,
        signed_in: bool,
    ) {
        let two = other.is_some_and(|other| other != end);
        self.taken_up_early = (two && !signed_in).then(|| end.to_owned());
    }
}

/// A tab: profile, workspace and tab.
pub(crate) type Place = (usize, usize, usize);

/// Whether the Claude in the tab has this conversation, by its saved id or by
/// the end of its chain.
fn took_up(info: &ClaudeSessionInfo, saved: &str, end: &str) -> bool {
    let from = info.resumed.as_deref();
    [saved, end]
        .iter()
        .any(|id| info.id == *id || from.is_some_and(|from| crate::claude_session::names(from, id)))
}

impl Rusterm {
    /// The tabs that hold a conversation which another tab gets.
    ///
    /// The one that gets it shows it rather than waits for it, has a running
    /// shell, else it was not still resuming (that conversation was seen
    /// there), else it is the first in the window. The name says nothing: the
    /// window does not know the name of the conversation before it resumed.
    pub(crate) fn also_holding(&self) -> Vec<Place> {
        self.losers(false)
            .into_iter()
            .map(|(place, _)| place)
            .collect()
    }

    /// The tabs that wait for a conversation for which another tab waits
    /// before them, with that conversation. One that another tab shows can be
    /// waited for.
    pub(crate) fn waiting_for_another(&self) -> Vec<(Place, String)> {
        self.losers(true)
    }

    fn losers(&self, waiting: bool) -> Vec<(Place, String)> {
        // What the tab does with it: shows it, waits for it, or has it
        // further behind.
        type Rank = (u8, bool, bool, Place);
        let mut holders: HashMap<&str, Vec<Rank>> = HashMap::new();
        for (p, profile) in self.profiles.iter().enumerate() {
            for (w, workspace) in profile.workspaces.iter().enumerate() {
                for (t, tab) in workspace.sessions.iter().enumerate() {
                    let stopped = tab.live.is_none() || tab.exit.is_some();
                    let shows = tab.claude_session_id.as_deref();
                    if let Some(id) = shows {
                        let rank = (0, stopped, tab.resume_pending, (p, w, t));
                        holders.entry(id).or_default().push(rank);
                    }
                    for (at, id) in tab.all_waiting().map(String::as_str).enumerate() {
                        if shows != Some(id) {
                            let kind = if at == 0 { 1 } else { 2 };
                            let rank = (kind, stopped, false, (p, w, t));
                            holders.entry(id).or_default().push(rank);
                        }
                    }
                }
            }
        }
        let mut others: Vec<(Place, String)> = holders
            .into_iter()
            .flat_map(|(id, mut ranks)| {
                ranks.sort_unstable();
                // While one tab shows it, the others can wait: it can close.
                let shown = ranks.first().is_some_and(|first| first.0 == 0);
                let ranks = ranks.into_iter().skip(1);
                ranks
                    .filter(move |rank| !(shown && rank.0 > 0))
                    .filter(move |rank| (rank.0 > 0) == waiting)
                    .map(move |rank| (rank.3, id.to_owned()))
            })
            .collect();
        others.sort_unstable();
        others
    }

    /// Asks off this thread, and types after.
    pub(crate) fn watch_for_writers(&mut self, pending: Vec<Pending>) {
        if pending.is_empty() {
            return;
        }
        match self.resume_tx.clone() {
            Some(tx) => watch(pending, move |found| {
                tx.send(found);
            }),
            None => self.pending_resume.extend(pending),
        }
    }

    /// Types what was found free, into a tab that the user has not used since.
    /// The others keep their id. While the ids of a tab wait for the disk, what
    /// was found waits too: it is about those ids.
    pub(crate) fn resume_confirmed(&mut self, found: Vec<(Pending, Found)>, sessions: &Sessions) {
        let mut now = Vec::new();
        for found in found {
            let tab_id = found.0.tab_id.clone();
            match self.hold(&tab_id, Held::Found(Box::new(found))) {
                Some(Held::Found(found)) => now.push(*found),
                _ => self.start_was_checked(&tab_id),
            }
        }
        self.resume_is_confirmed(now, sessions);
    }

    /// A Claude was seen in the tab, so its screen is shown when it is there.
    fn start_was_checked(&mut self, tab_id: &str) {
        let all = self.profiles.iter_mut().flat_map(|p| &mut p.workspaces);
        let mut all = all.flat_map(|w| &mut w.sessions);
        let tab = all.find(|tab| tab.tab_id == tab_id);
        if let Some(start) = tab.and_then(|tab| tab.starting.as_mut()) {
            start.checked = true;
        }
    }

    /// The same, for tabs whose ids are decided.
    pub(crate) fn resume_is_confirmed(
        &mut self,
        found: Vec<(Pending, Found)>,
        sessions: &Sessions,
    ) {
        let mut sent = Vec::new();
        for (wait, found) in found {
            if let Found::Sent {
                typed: false, end, ..
            } = &found
            {
                self.typed.release(end);
            }
            if let Found::Agy { .. } | Found::AgySent { .. } = found {
                sent.extend(self.agy_is_checked(wait, found, sessions));
                continue;
            }
            let elsewhere = |end: &str| {
                self.profiles.iter().flat_map(|p| &p.workspaces).any(|w| {
                    w.sessions.iter().any(|tab| {
                        tab.tab_id != wait.tab_id && crate::resume_look::has_by_now(tab, end)
                    })
                })
            };
            let taken = matches!(&found, Found::Free { end, .. } if elsewhere(end));
            let ro_elsewhere = match &found {
                Found::Free { saved, end, .. } => self
                    .profiles
                    .iter()
                    .flat_map(|p| &p.workspaces)
                    .flat_map(|w| &w.sessions)
                    .any(|s| {
                        s.read_only_sessions.contains(saved) || s.read_only_sessions.contains(end)
                    }),
                _ => false,
            };
            let signed_in = self.is_signed_in(&wait.binding.profile_id);
            let Some(tab) = self
                .profiles
                .iter_mut()
                .flat_map(|p| &mut p.workspaces)
                .flat_map(|w| &mut w.sessions)
                .find(|tab| tab.tab_id == wait.tab_id && tab.live == Some(wait.live))
            else {
                continue;
            };
            let Some(live) = sessions.live(wait.live) else {
                continue;
            };
            // A tab that does not resume is a plain shell, and shown at once.
            match (&found, &mut tab.starting) {
                (Found::Sent { typed: true, .. }, Some(start)) => start.checked = true,
                (Found::Free { .. }, _) => {}
                _ => tab.starting = None,
            }
            // It is typed, and was seen in the tab before this came.
            let seen = matches!(&found, Found::Sent { typed: true, end, .. }
                if tab.claude_session_id.as_ref() == Some(end));
            // Another Claude was seen in the tab: its id stays, and the saved
            // one waits.
            if tab.claude_session_id != wait.seen && !seen {
                tab.starting = None;
                if let Some(seen) = wait.seen.clone() {
                    if tab.waiting_claude_session_id.is_none() {
                        tab.waiting_claude_session_id = Some(seen);
                        tab.tidy_waiting();
                    } else if tab.conversations().all(|id| *id != seen) {
                        tab.also_waits_for(seen);
                    }
                }
                continue;
            }
            // It runs in the tab by now, for example because the user has
            // resumed it by hand: nothing is typed, and it stays.
            let running = live.claude_session();
            let runs = |saved: &str, end: &str| {
                let running = running.as_ref();
                running.is_some_and(|info| took_up(info, saved, end))
            };
            let runs = match &found {
                Found::Free { saved, end, .. }
                | Found::Sent {
                    saved,
                    end,
                    typed: false,
                    ..
                } => runs(saved, end),
                Found::Kept(saved, _) => runs(saved, saved),
                Found::Taken(saved, _, end) => runs(saved, end),
                _ => false,
            };
            if runs {
                tab.starting = None;
                continue;
            }
            let used = live.transport().user_input_seq() != wait.input_seq
                || live.exit().is_some()
                || live.claude_session().is_some();
            match found {
                Found::Free {
                    saved,
                    end,
                    waiting,
                } => {
                    // Or another tab has just typed it.
                    let new = if taken {
                        None
                    } else {
                        self.typed.reserve(&end, &wait.tab_id)
                    };
                    if !used && new.is_some() {
                        let is_ro = ro_elsewhere
                            || tab.is_claude_read_only(&saved)
                            || tab.is_claude_read_only(&end);
                        let read_only_settings = if is_ro {
                            let data_dir = crate::restart_window::data_dir();
                            let socket = crate::control::default_socket_path();
                            crate::roles::resolve_claude_read_only_resume(
                                true,
                                tab.path.as_deref(),
                                data_dir.as_deref(),
                                &socket,
                                Some(wait.binding.auth_source.as_str()),
                            )
                        } else {
                            Ok(None)
                        };
                        if is_ro {
                            tab.read_only_sessions.insert(end.clone());
                            tab.read_only = true;
                        }
                        let Ok(read_only_settings) = read_only_settings else {
                            tab.starting = None;
                            if new == Some(true) {
                                self.typed.release(&end);
                            }
                            say_kept(tab, &saved);
                            keep(tab, &saved);
                            self.note(
                                &wait.tab_id,
                                &saved,
                                State::Unknown {
                                    end: Some(end.clone()),
                                },
                                &wait.binding,
                            );
                            self.note_went_on(&wait.tab_id, &end);
                            continue;
                        };
                        // The holder of the terminal looks once more whether
                        // the user typed, right before it types.
                        let effort = crate::effort::of(&tab.efforts, &[&end, &saved]);
                        // The conversation keeps it under the id it goes on with.
                        if let Some(effort) = effort {
                            tab.efforts.insert(end.clone(), effort.to_owned());
                        }
                        let line = Self::resume_command(
                            &wait.binding,
                            &end,
                            effort,
                            read_only_settings.as_deref(),
                        );
                        let (seq, tx) = (wait.input_seq, self.resume_tx.clone());
                        let told = Told::default();
                        let telling = Telling {
                            what: Some((wait, saved, end, waiting)),
                            agy: None,
                            told: Arc::clone(&told),
                            tx,
                        };
                        let done = Box::new(move |typed| {
                            let mut telling = telling;
                            telling.tell(typed);
                        });
                        live.type_untouched(line, seq, done);
                        let mut told = told.lock().unwrap_or_else(PoisonError::into_inner);
                        sent.extend(told.0.take());
                        told.1 = true;
                        continue;
                    }
                    tab.starting = None;
                    if new == Some(true) {
                        self.typed.release(&end);
                    }
                    say_kept(tab, &saved);
                    keep(tab, &saved);
                    // The user was in the tab first, or another tab was.
                    let state = if new.is_none() {
                        State::Elsewhere
                    } else {
                        State::Free
                    };
                    self.note(&wait.tab_id, &saved, state, &wait.binding);
                    self.note_went_on(&wait.tab_id, &end);
                }
                Found::Sent {
                    saved,
                    end,
                    waiting,
                    typed,
                } => {
                    let running = live
                        .claude_session()
                        .is_some_and(|info| took_up(&info, &saved, &end));
                    if typed {
                        tab.resumes_one_of_two(&end, waiting.as_ref(), signed_in);
                        tab.hold_conversations(Some(end.clone()), waiting, &[&saved, &end]);
                        tab.own_waits = false;
                        tab.program = Program::Claude;
                        tab.resume_pending = !running;
                        self.notices.remove(&wait.tab_id);
                        continue;
                    }
                    say_kept(tab, &saved);
                    keep(tab, &saved);
                    self.note(&wait.tab_id, &saved, State::Free, &wait.binding);
                }
                Found::Kept(saved, state) => {
                    say_kept(tab, &saved);
                    keep(tab, &saved);
                    self.note(&wait.tab_id, &saved, state, &wait.binding);
                }
                Found::Taken(saved, state, end) => {
                    say_kept(tab, &saved);
                    keep(tab, &saved);
                    self.note(&wait.tab_id, &saved, state, &wait.binding);
                    self.note_went_on(&wait.tab_id, &end);
                }
                // Taken above.
                Found::Agy { .. } | Found::AgySent { .. } => {}
                Found::InUse => {
                    self.refuse_texts(&wait.tab_id, wait.live, NO_PROMPT, wait.user_keys);
                }
                Found::Left(waiting, end) => {
                    let gave_up = tab.claude_session_id.clone();
                    leave_the_conversation(tab);
                    tab.waiting_claude_session_id = waiting;
                    tab.tidy_waiting();
                    self.refuse_texts(&wait.tab_id, wait.live, TAKEN, wait.user_keys);
                    if let Some(id) = gave_up {
                        self.note_left(&wait.tab_id, &id, &wait.binding);
                        if let Some(end) = end {
                            self.note_went_on(&wait.tab_id, &end);
                        }
                    }
                }
            }
        }
        if !sent.is_empty() {
            self.resume_confirmed(sent, sessions);
        }
    }

    /// Types the line of `agy` into the tab, or says why not. Returns what a
    /// terminal in this process answered at once.
    fn agy_is_checked(
        &mut self,
        wait: Pending,
        found: Found,
        sessions: &Sessions,
    ) -> Option<(Pending, Found)> {
        let (Found::Agy { ref id, .. } | Found::AgySent { ref id, .. }) = found else {
            return None;
        };
        let id = id.clone();
        let other = crate::agy_resume::holder(self, &wait.tab_id, &id).is_some();
        let taken = self.typed.clone();
        let tab = self
            .profiles
            .iter_mut()
            .flat_map(|p| &mut p.workspaces)
            .flat_map(|w| &mut w.sessions)
            .find(|tab| tab.tab_id == wait.tab_id && tab.live == Some(wait.live))?;
        let live = sessions.live(wait.live)?;
        let key = crate::agy_resume::key(&id);
        match found {
            Found::Agy { state, .. } => {
                // Used since: an `agy` by hand, or a Claude.
                if tab.waiting_agy() != Some(id.as_str()) || tab.claude_session_id != wait.seen {
                    tab.starting = None;
                    return None;
                }
                tab.leave_for_agy();
                // Input since the check is seen by the terminal itself.
                let used = live.exit().is_some() || live.claude_session().is_some();
                let free = state == State::Free && !other && !used;
                let agy_ro = tab.is_agy_read_only(&id);
                let resume_cmd = crate::agy_resume::line_for_mode(&id, agy_ro);
                let new = free
                    .then_some(resume_cmd.as_ref())
                    .flatten()
                    .and_then(|_| taken.reserve(&key, &wait.tab_id));
                if let (Some(_), Some(cmd)) = (new, resume_cmd) {
                    let line = format!("{cmd}\r");
                    let slot = live.agy_slot();
                    let mut seen = slot.lock().unwrap_or_else(PoisonError::into_inner);
                    seen.typed(std::time::Instant::now());
                    drop(seen);
                    let seq = wait.input_seq;
                    let told = Told::default();
                    let telling = Telling {
                        what: None,
                        agy: Some((wait, id)),
                        told: Arc::clone(&told),
                        tx: self.resume_tx.clone(),
                    };
                    let done = Box::new(move |typed| {
                        let mut telling = telling;
                        telling.tell(typed);
                    });
                    live.type_untouched(line, seq, done);
                    let mut told = told.lock().unwrap_or_else(PoisonError::into_inner);
                    told.1 = true;
                    return told.0.take();
                }
                tab.starting = None;
                let state = match state {
                    State::Free if agy_ro => State::Unknown {
                        end: Some(id.clone()),
                    },
                    State::Free if other || (!used && new.is_none()) => State::Elsewhere,
                    state => state,
                };
                self.note_agy(&wait.tab_id, &id, state);
            }
            Found::AgySent { typed: true, .. } => {
                if let Some(start) = tab.starting.as_mut() {
                    start.checked = true;
                }
                if tab.waiting_agy() == Some(id.as_str()) {
                    tab.typed_agy();
                }
                self.notices.remove(&wait.tab_id);
            }
            _ => {
                taken.release(&key);
                tab.starting = None;
                self.note_agy(&wait.tab_id, &id, State::Free);
            }
        }
        None
    }

    /// The tab at `place`.
    pub(crate) fn tab_at(&self, (p, w, t): Place) -> &Session {
        &self.profiles[p].workspaces[w].sessions[t]
    }

    /// Whether any tab has the conversation `id`. One that only waits for it
    /// has not.
    pub(crate) fn shows_in_a_tab(&self, id: &str) -> bool {
        self.profiles
            .iter()
            .flat_map(|profile| &profile.workspaces)
            .flat_map(|workspace| &workspace.sessions)
            .any(|tab| crate::resume_look::has_by_now(tab, id))
    }
}

/// Makes `tab`, whose conversation a tab has that may let it go, wait for it.
/// `other`, which it waited for, is its own to resume meanwhile. So both stay.
pub(crate) fn wait_for_its_own(tab: &mut Session, other: Option<String>) {
    let own = tab.claude_session_id.take();
    eprintln!(
        "{CLI}: the tab {} waits for {}: another tab may still have that conversation",
        tab.session_name.as_deref().unwrap_or(&tab.tab_id),
        own.as_deref().unwrap_or_default(),
    );
    tab.waiting_claude_session_id = own;
    tab.claude_session_id = other;
    if tab.claude_session_id.is_none() {
        tab.program = Program::Shell;
        tab.status = Status::Idle;
        tab.restored_status_pending = false;
    }
    tab.resume_pending = false;
}

/// Makes `tab`, which holds a conversation that another tab gets, a plain
/// shell. Its name and pin stay.
pub(crate) fn leave_the_conversation(tab: &mut Session) {
    eprintln!(
        "{CLI}: the tab {} does not resume {}: another tab has that conversation",
        tab.session_name.as_deref().unwrap_or(&tab.tab_id),
        tab.claude_session_id.as_deref().unwrap_or_default(),
    );
    tab.claude_session_id = None;
    tab.waiting_claude_session_id = None;
    tab.parked_status = None;
    tab.program = Program::Shell;
    tab.status = Status::Idle;
    tab.resume_pending = false;
    tab.restored_status_pending = false;
}

#[cfg(test)]
#[path = "resume_once_tests.rs"]
mod tests;
