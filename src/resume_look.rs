//! Which conversation a tab has, when that depends on the transcripts (#298).
//! A thread reads them, and the window decides when they are read. The rules
//! are in docs/window-and-rustermd.md, "The conversation of a tab".

use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::claude_scan::{Pass, ScanOutcome};
use crate::claude_session::{names, ClaudeSessionInfo, NameSource};
use crate::live::SessionId;
use crate::names::CLI;
use crate::resume_guard::{Guard, Places};
use crate::resume_notice::{Notice, Told};
use crate::resume_once::{Found, Pending};
use crate::sessions::Sessions;
use crate::stop_check::{next_seq, Check};
use crate::terminal::{ExitStatus, ProgramStatus};
use crate::{resolved_claude, Rusterm, Session, Shared, SortOrder};

/// How many changes of a tab wait for the disk.
pub(crate) const MOST: usize = 32;
/// How long one of them waits.
pub(crate) const LONGEST: Duration = Duration::from_secs(60);
/// How soon the window looks again while a change waits.
pub(crate) const LOOK_AGAIN: Duration = Duration::from_secs(5);
/// How long a window that ends waits. It is a part of the second in which
/// `rustermd` gets the last words too (`Sessions::flush`), not one more. The
/// layout with these answers has the rest of it.
pub(crate) const AT_THE_END: Duration = Duration::from_millis(900);

/// The sessions in which each conversation went on, itself first.
pub(crate) type Chains = HashMap<String, Vec<String>>;

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

// ----- the disk ----------------------------------------------------------------

/// The conversations that a tab holds when it shows another one.
#[derive(Clone)]
pub(crate) struct Question {
    pub number: u64,
    pub places: Places,
    pub profile: String,
    pub ids: Vec<String>,
}

impl Question {
    /// Reads the transcripts, which can take long.
    pub(crate) fn read(&self) -> Chains {
        let mut guard = Guard::transcripts_of(&self.places, &self.profile);
        let ids = self.ids.iter();
        ids.map(|id| (id.clone(), guard.went_on(id))).collect()
    }

    /// The answer when nothing can be read: each went on nowhere.
    fn unread(&self) -> Chains {
        let ids = self.ids.iter();
        ids.map(|id| (id.clone(), vec![id.clone()])).collect()
    }
}

pub(crate) struct Answer {
    pub number: u64,
    pub chains: Chains,
}

/// The answers that the window has not taken yet.
#[derive(Default)]
pub(crate) struct Mailbox {
    answers: Mutex<Vec<Answer>>,
    came: Condvar,
    /// Called once when somebody begins to wait.
    #[cfg(test)]
    begun: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Mailbox {
    pub(crate) fn put(&self, answer: Answer) {
        lock(&self.answers).push(answer);
        self.came.notify_all();
    }

    fn take(&self) -> Vec<Answer> {
        std::mem::take(&mut lock(&self.answers))
    }

    /// Waits for an answer until `end`. Says whether there is one.
    fn wait(&self, end: Instant) -> bool {
        #[cfg(test)]
        if let Some(begun) = lock(&self.begun).take() {
            begun();
        }
        let left = end.saturating_duration_since(Instant::now());
        let answers = lock(&self.answers);
        let waited = self
            .came
            .wait_timeout_while(answers, left, |answers| answers.is_empty());
        let (answers, _) = waited.unwrap_or_else(PoisonError::into_inner);
        !answers.is_empty()
    }
}

/// Where the window asks, and where the answers come.
pub(crate) struct Desk {
    pub ask: Box<dyn Fn(Question)>,
    /// The question with this number needs no answer any more.
    pub forget: Box<dyn Fn(u64)>,
    pub answers: Arc<Mailbox>,
}

/// The questions that the thread has not begun, and whether more can come.
#[derive(Default)]
struct Asked {
    questions: VecDeque<Question>,
    closed: bool,
}

type Inbox = Arc<(Mutex<Asked>, Condvar)>;

/// Ends the thread with the window.
struct Closing(Inbox);

impl Drop for Closing {
    fn drop(&mut self) {
        lock(&self.0 .0).closed = true;
        self.0 .1.notify_all();
    }
}

impl Desk {
    /// Reads on a thread of its own, one question after the other. `woken`
    /// is called there after each answer.
    pub(crate) fn reading(
        read: impl Fn(&Question) -> Chains + Send + 'static,
        woken: impl Fn() + Send + 'static,
    ) -> Self {
        let inbox = Inbox::default();
        let answers = Arc::<Mailbox>::default();
        let (from, to) = (Arc::clone(&inbox), Arc::clone(&answers));
        let woken = Arc::new(Mutex::new(woken));
        let wake = Arc::clone(&woken);
        let work = move || loop {
            let next = {
                let asked = lock(&from.0);
                let idle = |asked: &mut Asked| asked.questions.is_empty() && !asked.closed;
                let asked = from.1.wait_while(asked, idle);
                let mut asked = asked.unwrap_or_else(PoisonError::into_inner);
                match asked.questions.pop_front() {
                    Some(next) if !asked.closed => next,
                    _ => return,
                }
            };
            // Whatever happens here, the window gets an answer.
            let chains = catch_unwind(AssertUnwindSafe(|| read(&next)));
            to.put(Answer {
                number: next.number,
                chains: chains.unwrap_or_else(|_| next.unread()),
            });
            (*lock(&wake))();
        };
        let started = std::thread::Builder::new()
            .name("conversations".to_owned())
            .spawn(work);
        if let Err(error) = &started {
            eprintln!("{CLI}: no thread for the transcripts: {error}");
        }
        let (runs, unread) = (started.is_ok(), Arc::clone(&answers));
        let (asks, forgets) = (Closing(Arc::clone(&inbox)), inbox);
        Self {
            ask: Box::new(move |question| {
                if runs {
                    lock(&asks.0 .0).questions.push_back(question);
                    asks.0 .1.notify_all();
                } else {
                    unread.put(Answer {
                        number: question.number,
                        chains: question.unread(),
                    });
                    (*lock(&woken))();
                }
            }),
            forget: Box::new(move |number| {
                let mut asked = lock(&forgets.0);
                asked.questions.retain(|question| question.number != number);
            }),
            answers,
        }
    }
}

// ----- what waits ----------------------------------------------------------------

/// What a look at a tab says of its conversation, and nothing else of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sight {
    claude: Option<ClaudeSessionInfo>,
    /// Its shell has ended, or what reports there: Claude Code or not. Without
    /// a meaning when a Claude is seen.
    ended: bool,
    reports: Option<bool>,
    /// The ids stay, whatever runs there: the shell ends with a stop, or it
    /// cannot be told.
    keep: bool,
    /// Whether the profile was signed in by then.
    signed_in: bool,
}

impl Sight {
    fn adds_a_name(&self, last: &Self) -> bool {
        let id = |sight: &Self| {
            sight
                .claude
                .as_ref()
                .map(|c| (c.id.clone(), c.resumed.clone(), c.inner))
        };
        self.claude.is_some()
            && id(self) == id(last)
            && (self.keep, self.signed_in) == (last.keep, last.signed_in)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
    Seen(Sight),
    /// The profile was found signed in.
    SignedIn,
    /// The answer of a resume that waits for its turn, in [`Looks::held`].
    Held,
}

/// Something that happened in a tab, and that is not decided yet.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Change {
    number: u64,
    since: Instant,
    event: Event,
    chains: Chains,
    /// A question of it is out.
    asked: bool,
}

/// What happened in a tab and waits for the disk, the first one first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Changes {
    list: VecDeque<Change>,
    /// Where the conversations of the tab went on, for a Claude that is seen
    /// while the ids stay: it is seen again and again.
    kept: Option<(String, Chains)>,
}

impl Changes {
    pub(crate) fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    fn push(&mut self, event: Event) -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        self.list.push_back(Change {
            number,
            since: Instant::now(),
            event,
            chains: Chains::new(),
            asked: false,
        });
        number
    }

    /// Notes what was seen, once for each change.
    fn see(&mut self, sight: Sight) {
        if let Some(Event::Seen(last)) = self.list.back_mut().map(|last| &mut last.event) {
            if sight == *last {
                return;
            }
            if sight.adds_a_name(last) {
                let Some(last_c) = &last.claude else {
                    return;
                };
                let Some(now_c) = &sight.claude else {
                    return;
                };
                if !supersedes(last_c, now_c) {
                    return;
                }
                // A given name after an earlier look must not replace the look
                // that established the conversation (else a tab named in Rusterm
                // would take the `/rename` for its first look and ignore it).
                if now_c.name_source() != NameSource::Given {
                    if let (Some(last_c), Some(now_c)) = (&mut last.claude, sight.claude) {
                        last_c.name = now_c.name;
                        last_c.derived = now_c.derived;
                        last_c.auto = now_c.auto;
                    }
                    return;
                }
            }
        }
        self.push(Event::Seen(sight));
    }

    /// Whether `sight` says something new after what waits.
    fn is_new(&self, sight: &Sight) -> bool {
        match self.list.back().map(|last| &last.event) {
            Some(Event::Seen(last)) => {
                if sight == last {
                    return false;
                }
                if sight.adds_a_name(last) {
                    return match (&last.claude, &sight.claude) {
                        (Some(last_c), Some(now_c)) => supersedes(last_c, now_c),
                        _ => false,
                    };
                }
                true
            }
            _ => true,
        }
    }
}

/// Whether `now` brings a name that can change what `last` already says.
fn supersedes(last: &ClaudeSessionInfo, now: &ClaudeSessionInfo) -> bool {
    let Some(now_name) = &now.name else {
        return false;
    };
    if last.name.is_none() {
        return true;
    }
    if last.name.as_ref() == Some(now_name) && last.name_source() == now.name_source() {
        return false;
    }
    matches!(
        (last.name_source(), now.name_source()),
        (_, NameSource::Given) | (NameSource::Derived | NameSource::Auto, NameSource::Auto)
    )
}

/// Copies transcript chains from a finished look to the immediately following
/// look of the same conversation so keeping both does not ask the disk twice.
fn share_chains(done: &Change, next: Option<&mut Change>) {
    if let (
        Event::Seen(done_sight),
        Some(Change {
            event: Event::Seen(next_sight),
            chains,
            ..
        }),
    ) = (&done.event, next)
    {
        if next_sight.adds_a_name(done_sight) {
            for (k, v) in &done.chains {
                chains.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
    }
}

/// The answer of a resume that waits until the ids of its tab are decided.
pub(crate) enum Held {
    Found(Box<(Pending, Found)>),
    Told(Told),
}

/// What the window knows of the looks.
#[derive(Default)]
pub(crate) struct Looks {
    /// Only a window has one. Without it the transcripts are read at once.
    pub desk: Option<Desk>,
    held: HashMap<u64, Held>,
    /// The shells of the tabs end now.
    ending: bool,
    /// The question that waits for the disk before something stops, and the
    /// sessions of which it was not certain what runs in them.
    stop: Option<(u64, Vec<SessionId>)>,
    /// When its look began.
    pub(crate) began: Option<Instant>,
    /// Wakes the window again in a moment, whatever else happens in it.
    pub(crate) clock: Option<Box<dyn Fn()>>,
}

impl Looks {
    /// The transcripts that `question` needs, when no window waits.
    fn ask(&self, question: Question) -> Option<Chains> {
        match &self.desk {
            Some(desk) => {
                (desk.ask)(question);
                self.look_again();
                None
            }
            None => Some(question.read()),
        }
    }

    /// Nothing else may happen in the window until the time of a change is over.
    fn look_again(&self) {
        if let Some(clock) = &self.clock {
            clock();
        }
    }

    fn forget(&self, change: &Change) {
        if let Some(desk) = self.desk.as_ref().filter(|_| change.asked) {
            (desk.forget)(change.number);
        }
    }

    /// The stop does not wait for the disk any more.
    pub(crate) fn no_wait(&mut self) {
        self.stop = None;
    }

    /// The question is over, or its tabs stay.
    pub(crate) fn no_stop(&mut self) {
        (self.stop, self.ending, self.began) = (None, false, None);
    }
}

// ----- what is decided -------------------------------------------------------------

/// Where conversations went on, as far as it is known.
struct Links<'a> {
    chains: &'a Chains,
    /// What was asked and is not known. It counts as gone on nowhere.
    missing: HashSet<String>,
}

impl<'a> Links<'a> {
    fn of(chains: &'a Chains) -> Self {
        Self {
            chains,
            missing: HashSet::new(),
        }
    }

    /// Whether the conversation `id` went on in `seen`, or in what a process
    /// was told to resume.
    fn leads_to(&mut self, id: &str, seen: &str, resumed: Option<&str>) -> bool {
        let has = |one: &str| one == seen || resumed.is_some_and(|from| names(from, one));
        if has(id) {
            return true;
        }
        match self.chains.get(id) {
            Some(chain) => chain.iter().any(|one| has(one)),
            None => {
                self.missing.insert(id.to_owned());
                false
            }
        }
    }

    /// Whether the Claude `seen` in the tab has the conversation `id`.
    fn shows(&mut self, tab: &Session, id: &str, seen: Option<&ClaudeSessionInfo>) -> bool {
        let Some(info) = seen else {
            return false;
        };
        if info.id == *id {
            return true;
        }
        // Only a conversation that is new in the tab says more than its id.
        if tab.claude_session_id.as_deref() == Some(info.id.as_str()) {
            return false;
        }
        let resumed = info.resumed.as_deref();
        let resumed = resumed.filter(|_| tab.counted_resume != info.resumed);
        self.leads_to(id, &info.id, resumed)
    }

    fn shows_waiting(&mut self, tab: &Session, seen: Option<&ClaudeSessionInfo>) -> bool {
        let waiting = tab.waiting_claude_session_id.as_deref();
        waiting.is_some_and(|waiting| self.shows(tab, waiting, seen))
    }

    /// The conversation of the tab that waits on when the tab takes up the
    /// other one. None when it went on in what the tab shows now.
    fn other_of_two(&mut self, tab: &Session, seen: Option<&ClaudeSessionInfo>) -> Option<String> {
        let own = tab.claude_session_id.as_ref()?;
        let two = tab.waiting_claude_session_id.as_ref() != Some(own);
        let waits = two && self.shows_waiting(tab, seen) && !self.leads_to(own, &seen?.id, None);
        waits.then(|| own.clone())
    }

    /// Whether the notice of the tab is about what it shows, or about another
    /// conversation than its own, and that is the one it shows.
    fn notice_is_over(
        &mut self,
        tab: &Session,
        notice: &Notice,
        seen: Option<&ClaudeSessionInfo>,
    ) -> bool {
        let own = notice.own.as_deref().filter(|_| !notice.listed);
        self.shows(tab, &notice.id, seen) || own.is_some_and(|own| self.shows(tab, own, seen))
    }
}

/// What else follows.
#[derive(Default)]
struct Outcome {
    notice_is_over: bool,
    /// An id of the tab depends on the sign-in of its profile.
    wants_sign_in: bool,
}

/// What was seen changes the conversation of the tab. `elsewhere` says that
/// another tab has one.
fn decide(
    tab: &mut Session,
    sight: &Sight,
    links: &mut Links,
    notice: Option<&Notice>,
    elsewhere: &dyn Fn(&str) -> bool,
) -> Outcome {
    let claude = sight.claude.as_ref();
    // A further one that is shown is taken up. Without a sign-in it takes the
    // waiting place, and is taken up from there as that one is.
    let mut took_further = false;
    // The waiting one that is shown is in the tab, whatever else its process
    // names.
    let waits_is_shown = claude
        .is_some_and(|claude| tab.waiting_claude_session_id.as_deref() == Some(claude.id.as_str()));
    if !sight.keep && !waits_is_shown {
        let further = tab.further_waiting_session_ids.iter();
        let shown = further
            .enumerate()
            .find(|(_, id)| links.shows(tab, id, claude));
        if let Some(at) = shown.map(|(at, _)| at) {
            let next = tab.further_waiting_session_ids.remove(at);
            if sight.signed_in {
                took_further = true;
            } else {
                let was = tab.waiting_claude_session_id.replace(next);
                tab.further_waiting_session_ids.splice(at..at, was);
            }
        }
    }
    // The ids of a profile that is not signed in stay, and the conversation is
    // in the tab all the same.
    let wants_sign_in = !sight.signed_in
        && (links.shows_waiting(tab, claude) || claude.is_some() && tab.taken_up_early.is_some());
    let notice_is_over = notice.is_some_and(|notice| links.notice_is_over(tab, notice, claude));
    if sight.keep {
        return Outcome {
            notice_is_over,
            wants_sign_in,
        };
    }
    let shows_waiting = links.shows_waiting(tab, claude);
    let taken_up = sight.signed_in && shows_waiting;
    let other = links.other_of_two(tab, claude);
    let early = tab.waiting_claude_session_id.clone();
    let early = early.filter(|_| shows_waiting && !sight.signed_in);
    // Its own conversation, when it was not resumed while another one waits
    // too, and the tab did not see it since (#289).
    let own = tab.claude_session_id.clone();
    let two = own.is_some() && tab.all_waiting().any(|id| Some(id) != own.as_ref());
    let own = own.filter(|_| two && (tab.resume_pending || tab.own_waits || took_further));
    let seen_own = own
        .as_deref()
        .is_some_and(|own| links.shows(tab, own, claude));
    let next = resolved_claude(tab, sight.ended, sight.reports, claude);
    let went_on = own.as_deref().is_some_and(|own| {
        let next = next.id.as_deref().filter(|next| *next != own);
        next.is_some_and(|next| links.leads_to(own, next, None))
    });
    if taken_up {
        tab.waiting_claude_session_id = None;
    }
    if other.is_some() {
        tab.waiting_claude_session_id = other;
    }
    if early.is_some() {
        tab.taken_up_early = early;
    }
    let previous_id = tab.claude_session_id.clone();
    tab.counted_resume = claude.and_then(|info| info.resumed.clone());
    tab.claude_session_id = next.id;
    tab.resume_pending = next.resume_pending;
    if tab.claude_session_id.is_none() {
        // Its Claude has ended, perhaps because there was no sign-in.
        let early = tab.taken_up_early.take();
        let back = !sight.signed_in && !sight.ended;
        if back && early.is_some() && early != tab.waiting_claude_session_id {
            let other = std::mem::replace(&mut tab.waiting_claude_session_id, early);
            tab.claude_session_id = other.filter(|other| !elsewhere(other));
            tab.resume_pending = tab.claude_session_id.is_some();
        }
    }
    if seen_own {
        tab.own_waits = false;
    }
    if let Some(own) = own.filter(|_| !seen_own && !went_on) {
        if tab.conversations().all(|id| *id != own) {
            tab.also_waits_for(own);
            tab.own_waits = false;
        } else {
            // A report can end the pending resume before the process is
            // seen; the next one seen must still find that it waits. Another
            // conversation in its place is one that the tab has seen.
            tab.own_waits = tab.claude_session_id.as_ref() == Some(&own);
        }
    }
    tab.tidy_waiting();
    // Rule 7 (#515): bind the read-only mark to the launched conversation ID
    // (and any continuation of it), never to a fresh conversation started by
    // hand in the same tab. Inner Claude sessions are already filtered out by #573.
    match tab.claude_session_id.clone() {
        Some(next_id) => {
            if tab.read_only_launch {
                tab.read_only_sessions.insert(next_id);
                tab.read_only_launch = false;
                tab.read_only = true;
            } else if tab.read_only_sessions.contains(&next_id) {
                tab.read_only = true;
            } else if previous_id.as_deref().is_some_and(|prev| {
                tab.read_only_sessions.contains(prev) && links.leads_to(prev, &next_id, None)
            }) {
                tab.read_only_sessions.insert(next_id);
                tab.read_only = true;
            } else {
                tab.read_only = false;
            }
        }
        None => {
            if !tab.read_only_launch && !tab.resume_pending && tab.waiting_agy().is_none() {
                tab.read_only = false;
            }
        }
    }
    if next.name.is_some() {
        tab.former_name.clone_from(&next.name);
    }
    tab.session_name = next.name;
    tab.claude_name = next.seen;
    Outcome {
        notice_is_over: notice_is_over || taken_up && notice.is_some(),
        wants_sign_in,
    }
}

/// The profile of the tab was found signed in.
fn signed_in(tab: &mut Session) {
    let early = tab.taken_up_early.take();
    let waiting = &mut tab.waiting_claude_session_id;
    if *waiting == tab.claude_session_id || early.is_some() && *waiting == early {
        *waiting = None;
    }
    tab.tidy_waiting();
}

/// Which changes are decided without the disk.
#[derive(Clone, Copy)]
enum Without {
    None,
    /// Those that wait since then or longer.
    Since(Instant),
    /// The first one.
    First,
    All,
}

impl Without {
    fn covers(self, change: &Change) -> bool {
        match self {
            Self::None => false,
            Self::Since(time) => change.since <= time,
            Self::First | Self::All => true,
        }
    }
}

/// The tab as it is when the disk never answers. It is what the window shows
/// of it meanwhile, and what is saved when its shell ends. Decided on
/// 2026-12-25 (#298): then the conversation that was seen last comes first,
/// and the one that the tab waited for stays. docs/restart-window.md names the
/// case in which that forgets one.
fn without_the_disk(tab: &Session, elsewhere: &dyn Fn(&str) -> bool) -> Session {
    let mut tab = tab.clone();
    let mut list = std::mem::take(&mut tab.changes.list);
    while let Some(change) = list.pop_front() {
        match &change.event {
            Event::Seen(sight) => {
                let mut links = Links::of(&change.chains);
                decide(&mut tab, sight, &mut links, None, elsewhere);
            }
            Event::SignedIn => signed_in(&mut tab),
            Event::Held => {}
        }
        share_chains(&change, list.front_mut());
    }
    tab
}

/// The conversation that `tab` has. One that it has only until the disk
/// answers is not: nobody else may give it up for this tab.
pub(crate) fn own_by_now(tab: &Session) -> Option<String> {
    if tab.changes.is_empty() {
        return tab.claude_session_id.clone();
    }
    without_the_disk(tab, &|_| false).claude_session_id
}

pub(crate) fn has_by_now(tab: &Session, id: &str) -> bool {
    if tab.changes.is_empty() {
        return tab.claude_session_id.as_deref() == Some(id);
    }
    own_by_now(tab).as_deref() == Some(id)
}

fn copy_conversation(from: Session, to: &mut Session) {
    to.efforts.extend(from.efforts);
    to.claude_session_id = from.claude_session_id;
    to.waiting_claude_session_id = from.waiting_claude_session_id;
    to.further_waiting_session_ids = from.further_waiting_session_ids;
    to.own_waits = from.own_waits;
    to.taken_up_early = from.taken_up_early;
    to.counted_resume = from.counted_resume;
    to.session_name = from.session_name;
    to.former_name = from.former_name;
    to.named_here = from.named_here;
    to.claude_name = from.claude_name;
    to.resume_pending = from.resume_pending;
    to.read_only = from.read_only;
    to.read_only_launch = from.read_only_launch;
    to.read_only_agent = from.read_only_agent;
    to.read_only_saw_agent = from.read_only_saw_agent;
    to.read_only_sessions = from.read_only_sessions;
    to.changes = from.changes;
}

impl Rusterm {
    /// What a look at a tab of the profile in view says of its conversation.
    fn sight(
        &self,
        exit: Option<ExitStatus>,
        report: Option<&ProgramStatus>,
        claude: Option<&ClaudeSessionInfo>,
        keep: bool,
    ) -> Sight {
        let (ended, app) = (exit.is_some(), report.map(|r| r.app.as_deref()));
        Sight {
            claude: claude.cloned(),
            ended: ended && claude.is_none(),
            reports: app
                .map(|app| app == Some("claude-code"))
                .filter(|_| claude.is_none() && !ended),
            keep,
            signed_in: self.is_signed_in(&self.profile.id),
        }
    }

    /// Whether what is seen in the tab can change its conversation, or its
    /// notice. It reads nothing.
    pub(crate) fn sees_something_new(
        &self,
        tab: &Session,
        exit: Option<ExitStatus>,
        report: Option<&ProgramStatus>,
        claude: Option<&ClaudeSessionInfo>,
    ) -> bool {
        if !tab.changes.is_empty() {
            // One that keeps the ids says no more than that they stay.
            let sight = self.sight(exit, report, claude, false);
            return tab.changes.is_new(&sight);
        }
        let next = resolved_claude(
            tab,
            exit.is_some(),
            report.map(|r| r.app.as_deref() == Some("claude-code")),
            claude,
        );
        // Another conversation than its own is new by its id, so whatever
        // needs a transcript is found here.
        let nothing = Chains::new();
        let mut links = Links::of(&nothing);
        let notice = self.notices.get(&tab.tab_id).filter(|n| !n.listed);
        let own = notice.and_then(|notice| notice.own.as_deref());
        (&next.id, &next.name, next.resume_pending)
            != (
                &tab.claude_session_id,
                &tab.session_name,
                tab.resume_pending,
            )
            // A `/rename` to the name that the pane has (or the same words
            // changing source, e.g. automatic to given) shows nothing, and is
            // still to be remembered.
            || next.seen != tab.claude_name
            || tab.counted_resume.as_ref() != claude.and_then(|info| info.resumed.as_ref())
            || self.is_signed_in(&self.profile.id) && links.shows_waiting(tab, claude)
            || (tab.further_waiting_session_ids.iter()).any(|id| links.shows(tab, id, claude))
            || own.is_some_and(|own| links.shows(tab, own, claude))
    }

    fn is_elsewhere_than(&self, tab_id: &str, id: &str) -> bool {
        let all = self.profiles.iter().flat_map(|p| &p.workspaces);
        let mut all = all.flat_map(|w| &w.sessions);
        all.any(|tab| tab.tab_id != tab_id && has_by_now(tab, id))
    }

    /// The tab as far as it can be told without the disk.
    pub(crate) fn without_the_disk(&self, tab: &Session) -> Session {
        let elsewhere = |id: &str| self.is_elsewhere_than(&tab.tab_id, id);
        without_the_disk(tab, &elsewhere)
    }

    /// The ids of the tab for the saved file: as they are, and those that were
    /// seen last when the shells end now.
    pub(crate) fn to_save(&self, tab: &Session) -> Option<Session> {
        (self.looks.ending && !tab.changes.is_empty()).then(|| self.without_the_disk(tab))
    }

    /// Something was seen in `tab`, which is of the profile in view and need
    /// not be in a workspace: it decides what it can, and asks the disk for
    /// the rest.
    pub(crate) fn see(
        &mut self,
        tab: &mut Session,
        exit: Option<ExitStatus>,
        report: Option<&ProgramStatus>,
        claude: Option<&ClaudeSessionInfo>,
        keep: bool,
    ) {
        let sight = self.sight(exit, report, claude, keep);
        tab.changes.see(sight);
        let profile = self.profile_index;
        self.go_on(tab, profile, Without::None);
        while tab.changes.list.len() > MOST && !self.waits_for_an_answer(tab) {
            self.go_on(tab, profile, Without::First);
        }
        self.ask_early(tab, profile);
    }

    fn waits_for_an_answer(&self, tab: &Session) -> bool {
        let first = tab.changes.list.front();
        first.is_some_and(|first| self.looks.held.contains_key(&first.number))
    }

    /// Decides what is known, from the first change on. Returns whether
    /// something was decided.
    fn go_on(&mut self, tab: &mut Session, profile: usize, mut without: Without) -> bool {
        let mut decided = false;
        while let Some(change) = tab.changes.list.front() {
            let sight = match &change.event {
                Event::Held if self.looks.held.contains_key(&change.number) => break,
                // It went on while the tab was in no list.
                Event::Held => {
                    tab.changes.list.pop_front();
                    continue;
                }
                Event::SignedIn => {
                    tab.changes.list.pop_front();
                    signed_in(tab);
                    decided = true;
                    continue;
                }
                Event::Seen(sight) => sight,
            };
            let mut next = tab.clone();
            let mut known = change.chains.clone();
            if let Some((id, chains)) = &tab.changes.kept {
                let same = sight.claude.as_ref().is_some_and(|info| info.id == *id);
                if sight.keep && same {
                    known.extend(chains.clone());
                }
            }
            let mut links = Links::of(&known);
            let elsewhere = |id: &str| self.is_elsewhere_than(&tab.tab_id, id);
            let notice = self.notices.get(&tab.tab_id).filter(|n| !n.left);
            let outcome = decide(&mut next, sight, &mut links, notice, &elsewhere);
            let missing = links.missing;
            if !missing.is_empty() {
                if !without.covers(change) {
                    if !change.asked && !self.ask_disk(tab, 0, profile, missing) {
                        continue;
                    }
                    break;
                }
                eprintln!(
                    "{CLI}: the transcripts of the tab {} did not come: its conversation is \
                     decided without them",
                    tab.session_name.as_deref().unwrap_or(&tab.tab_id),
                );
            }
            if matches!(without, Without::First) {
                without = Without::None;
            }
            self.looks.forget(change);
            let info = sight.claude.as_ref().filter(|_| sight.keep);
            if let Some(info) = info {
                next.changes.kept = Some((info.id.clone(), known));
            }
            if let Some(done) = next.changes.list.pop_front() {
                share_chains(&done, next.changes.list.front_mut());
            }
            *tab = next;
            decided = true;
            // The notice of a conversation that was given up is over, and stays
            // so, once the tab has one of its own.
            let left = self.notices.get(&tab.tab_id).is_some_and(|n| n.left);
            if outcome.notice_is_over || left && tab.claude_session_id.is_some() {
                self.notices.remove(&tab.tab_id);
            }
            if outcome.wants_sign_in {
                self.ask_sign_in(profile, tab.auth_source);
            }
        }
        decided
    }

    /// Asks where the conversations of the tab went on, for its change `at`.
    /// `false` when the answer is there at once.
    fn ask_disk(
        &self,
        tab: &mut Session,
        at: usize,
        profile: usize,
        also: HashSet<String>,
    ) -> bool {
        let notice = self.notices.get(&tab.tab_id);
        let notice = notice.map(|notice| [Some(&notice.id), notice.own.as_ref()]);
        let before = tab.changes.list.iter().take(at);
        let seen = before.filter_map(|change| match &change.event {
            Event::Seen(sight) => sight.claude.as_ref().map(|info| &info.id),
            _ => None,
        });
        let mut ids: HashSet<String> = [
            &tab.claude_session_id,
            &tab.waiting_claude_session_id,
            &tab.taken_up_early,
        ]
        .into_iter()
        .flatten()
        .chain(&tab.further_waiting_session_ids)
        .chain(notice.into_iter().flatten().flatten())
        .chain(seen)
        .cloned()
        .collect();
        ids.extend(also);
        let change = &mut tab.changes.list[at];
        if let Event::Seen(sight) = &change.event {
            ids.retain(|id| sight.claude.as_ref().is_none_or(|info| info.id != *id));
        }
        ids.retain(|id| !change.chains.contains_key(id));
        let answer = self.looks.ask(Question {
            number: change.number,
            places: Places::current(),
            profile: self.profiles[profile].profile.id.clone(),
            ids: ids.into_iter().collect(),
        });
        change.asked = answer.is_none();
        let now = answer.is_some();
        change.chains.extend(answer.into_iter().flatten());
        !now
    }

    /// The last change of the tab needs the disk as well, and does not wait
    /// for the ones before it to ask.
    fn ask_early(&self, tab: &mut Session, profile: usize) {
        let Some(at) = tab.changes.list.len().checked_sub(1).filter(|at| *at > 0) else {
            return;
        };
        let (before, last) = (&tab.changes.list[at - 1], &tab.changes.list[at]);
        let claude = |change: &Change| match &change.event {
            Event::Seen(sight) => sight.claude.as_ref().map(|info| info.id.clone()),
            _ => None,
        };
        let new = claude(last).is_some_and(|id| claude(before) != Some(id));
        if new && !last.asked && last.chains.is_empty() {
            self.ask_disk(tab, at, profile, HashSet::new());
        }
    }

    /// Every tab that can wait for the disk, with the place of its profile.
    fn waiting_tabs(&mut self) -> impl Iterator<Item = (usize, &mut Session)> {
        let profiles = self.profiles.iter_mut().enumerate();
        profiles
            .flat_map(|(at, profile)| {
                let crate::profiles::ProfileState {
                    workspaces,
                    closed_tabs,
                    ..
                } = profile;
                let open = workspaces.iter_mut().flat_map(|w| &mut w.sessions);
                let closed = closed_tabs.iter_mut().map(|closed| &mut closed.session);
                open.chain(closed).map(move |tab| (at, tab))
            })
            .filter(|(_, tab)| !tab.changes.is_empty())
    }

    /// Goes on in the tabs that `of` names, and returns the shells of those in
    /// which something was decided.
    fn go_on_in(&mut self, of: &HashSet<String>, without: Without) -> Vec<SessionId> {
        let mut decided = Vec::new();
        for tab_id in of {
            let tab = self.waiting_tabs().find(|(_, tab)| tab.tab_id == *tab_id);
            let Some((profile, mut tab)) = tab.map(|(at, tab)| (at, tab.clone())) else {
                continue;
            };
            let name = tab.session_name.clone();
            if !self.go_on(&mut tab, profile, without) {
                // Something can have been asked.
                self.put_conversation(tab, false);
                continue;
            }
            decided.extend(tab.live);
            let renamed = tab.session_name != name;
            self.put_conversation(tab, renamed);
        }
        decided
    }

    fn put_conversation(&mut self, tab: Session, renamed: bool) {
        let id = tab.tab_id.clone();
        let mut tab = Some(tab);
        for profile in &mut self.profiles {
            for ws in &mut profile.workspaces {
                if let Some(at) = ws.sessions.iter().position(|s| s.tab_id == id) {
                    if let Some(tab) = tab.take() {
                        copy_conversation(tab, &mut ws.sessions[at]);
                    }
                    if renamed && ws.tab_sort != SortOrder::Manual {
                        ws.apply_tab_sort();
                    }
                }
            }
            for closed in &mut profile.closed_tabs {
                if closed.session.tab_id == id {
                    if let Some(tab) = tab.take() {
                        copy_conversation(tab, &mut closed.session);
                    }
                }
            }
        }
    }

    /// Takes the answers that came, and returns the shells of the tabs in
    /// which something was decided.
    pub(crate) fn take_answers(&mut self) -> Vec<SessionId> {
        let desk = self.looks.desk.as_ref();
        let answers = desk.map(|desk| desk.answers.take()).unwrap_or_default();
        let mut of = HashSet::new();
        for answer in answers {
            for (_, tab) in self.waiting_tabs() {
                let mut list = tab.changes.list.iter_mut();
                let Some(change) = list.find(|change| change.number == answer.number) else {
                    continue;
                };
                change.asked = false;
                change.chains.extend(answer.chains);
                of.insert(tab.tab_id.clone());
                break;
            }
        }
        self.go_on_in(&of, Without::None)
    }

    /// Goes on with what waited until the ids of its tab were decided.
    pub(crate) fn go_on_after_looks(&mut self, sessions: &Sessions) -> bool {
        let mut went_on = false;
        while let Some(held) = self.next_held() {
            went_on = true;
            let tab_id = match held {
                Held::Found(found) => {
                    let tab_id = found.0.tab_id.clone();
                    self.resume_is_confirmed(vec![*found], sessions);
                    tab_id
                }
                Held::Told(told) => {
                    let tab_id = told.tab_id().to_owned();
                    self.is_told(told);
                    tab_id
                }
            };
            self.go_on_in(&HashSet::from([tab_id]), Without::None);
        }
        went_on
    }

    /// The next answer of a resume whose turn it is. One whose tab was given
    /// up is among them.
    fn next_held(&mut self) -> Option<Held> {
        let held: HashSet<u64> = self.looks.held.keys().copied().collect();
        if held.is_empty() {
            return None;
        }
        let mut waits = HashSet::new();
        let mut due = None;
        for (_, tab) in self.waiting_tabs() {
            let list = &mut tab.changes.list;
            let first = list.front().map(|first| first.number);
            if let Some(first) = first.filter(|first| held.contains(first)) {
                list.pop_front();
                due = Some(first);
                break;
            }
            waits.extend(list.iter().map(|change| change.number));
        }
        // One whose tab was given up, or is in no list now.
        let due = due.or_else(|| held.difference(&waits).next().copied())?;
        self.looks.held.remove(&due)
    }

    /// Keeps the answer of a resume while the ids of its tab are not decided:
    /// it is about what they are by then. Gives it back when none waits.
    pub(crate) fn hold(&mut self, tab_id: &str, held: Held) -> Option<Held> {
        let mut open = self.profiles.iter_mut().flat_map(|p| &mut p.workspaces);
        let tab = open.find_map(|w| w.sessions.iter_mut().find(|tab| tab.tab_id == tab_id));
        let Some(tab) = tab.filter(|tab| !tab.changes.is_empty()) else {
            return Some(held);
        };
        let number = tab.changes.push(Event::Held);
        self.looks.held.insert(number, held);
        None
    }

    /// Whether a tab that is saved waits for the disk.
    pub(crate) fn has_open_looks(&self) -> bool {
        let all = self.profiles.iter().flat_map(|p| &p.workspaces);
        let mut all = all.flat_map(|w| w.persistent_tabs());
        all.any(|tab| !tab.changes.is_empty())
    }

    /// Whether any tab waits for the disk, also a closed one.
    fn has_waiting_tabs(&self) -> bool {
        self.profiles.iter().any(|p| {
            let mut open = p.workspaces.iter().flat_map(|w| &w.sessions);
            let mut closed = p.closed_tabs.iter().map(|closed| &closed.session);
            open.any(|tab| !tab.changes.is_empty()) || closed.any(|tab| !tab.changes.is_empty())
        })
    }

    /// How many changes of the tab wait for the disk.
    #[cfg(test)]
    pub(crate) fn waiting_changes(&self, tab_id: &str) -> usize {
        let all = self.profiles.iter().flat_map(|p| &p.workspaces);
        let mut all = all.flat_map(|w| &w.sessions);
        all.find(|tab| tab.tab_id == tab_id)
            .map_or(0, |tab| tab.changes.list.len())
    }

    fn has_late_looks(&self, now: Instant) -> bool {
        let late = |tab: &Session| {
            let first = tab.changes.list.front();
            first.is_some_and(|first| {
                first.event == Event::Held || now.saturating_duration_since(first.since) >= LONGEST
            })
        };
        self.profiles.iter().any(|p| {
            let mut open = p.workspaces.iter().flat_map(|w| &w.sessions);
            open.any(late) || p.closed_tabs.iter().any(|closed| late(&closed.session))
        })
    }

    /// Decides without the disk what has waited for [`LONGEST`] at `now`.
    pub(crate) fn give_up_late_looks(&mut self, now: Instant) -> Vec<SessionId> {
        let Some(since) = now.checked_sub(LONGEST) else {
            return Vec::new();
        };
        let of = self.waiting_tabs().map(|(_, tab)| tab.tab_id.clone());
        let of = of.collect();
        self.go_on_in(&of, Without::Since(since))
    }

    /// Decides now what `tab` waits for: it gets another shell, and what was
    /// seen says nothing of that one.
    pub(crate) fn decide_now(&mut self, tab: &mut Session) {
        let profile = self.profile_index;
        while !tab.changes.is_empty() {
            self.go_on(tab, profile, Without::All);
            // The answer of a resume that waited is for the old shell.
            if self.waits_for_an_answer(tab) {
                tab.changes.list.pop_front();
            }
        }
    }

    /// The answers for `tab` may have come while it was in no list.
    pub(crate) fn ask_afresh(&mut self, tab: &mut Session) {
        for change in &mut tab.changes.list {
            change.asked = false;
        }
        self.go_on(tab, self.profile_index, Without::None);
    }

    /// Says whether the shells of the tabs end now, and with them the last
    /// chance to see again what is in them.
    pub(crate) fn tabs_end(&mut self, end: bool) {
        self.looks.ending = end;
    }

    /// The profiles of the tabs that wait were found signed in.
    pub(crate) fn is_signed_in_now(tab: &mut Session) {
        if tab.changes.is_empty() {
            signed_in(tab);
        } else {
            tab.changes.push(Event::SignedIn);
        }
    }
}

// ----- the window --------------------------------------------------------------------

/// Takes the answers that came, and goes on with what waited for them.
pub(crate) fn looked(shared: Shared, sessions: &Rc<Sessions>) {
    let mut decided = false;
    crate::while_starting(shared, sessions, |h| {
        decided = !h.take_answers().is_empty();
        decided |= h.go_on_after_looks(sessions);
    });
    if decided {
        settle_all(shared, sessions);
    }
    go_on_with_stop(shared, sessions);
}

/// A wake of the looks: the disk has answered, or it is time to look again.
pub(crate) fn woken(shared: Shared, sessions: &Rc<Sessions>) {
    looked(shared, sessions);
    give_up_late(shared, sessions);
    shared.0.with(|h| {
        if h.has_waiting_tabs() {
            h.looks.look_again();
        }
    });
}

/// Decides what has waited too long, and what can go on.
fn give_up_late(shared: Shared, sessions: &Rc<Sessions>) {
    let now = Instant::now();
    if shared.0.with(|h| h.has_late_looks(now)) {
        crate::while_starting(shared, sessions, |h| {
            h.give_up_late_looks(now);
            h.go_on_after_looks(sessions);
        });
        settle_all(shared, sessions);
        go_on_with_stop(shared, sessions);
    }
}

/// One conversation stays in one tab, also when it was decided only now which
/// one has it.
fn settle_all(shared: Shared, sessions: &Rc<Sessions>) {
    let live: Vec<_> = shared.0.with(|h| {
        let all = h.profiles.iter().flat_map(|p| &p.workspaces);
        all.flat_map(|w| &w.sessions)
            .filter_map(|t| t.live)
            .collect()
    });
    for id in live {
        crate::stop_check::settle(shared, sessions, id);
    }
}

/// The look `seq` of a stop is done, and a tab still waits for the disk. The
/// stop waits too, for what is left of the time of a look. `false` when nothing
/// is left.
pub(crate) fn stop_waits(shared: Shared, seq: u64, unsure: &[SessionId]) -> bool {
    let began = shared.0.with(|h| h.looks.began);
    let spent = began.map_or(Duration::ZERO, |began| began.elapsed());
    let left = crate::stop_check::MAX_WAIT.saturating_sub(spent);
    if left.is_zero() {
        return false;
    }
    shared
        .1
        .update(|h| h.looks.stop = Some((seq, unsure.to_vec())));
    if let Some(answer) = crate::restart_window::check_sender() {
        std::thread::spawn(move || {
            std::thread::sleep(left);
            answer.send((seq, ScanOutcome::TimedOut));
        });
    }
    true
}

/// The disk has answered for every tab, so a stop that waited for it goes on.
fn go_on_with_stop(shared: Shared, sessions: &Rc<Sessions>) {
    let (state, set_state) = shared;
    if state.with(|h| h.looks.stop.is_none() || h.has_open_looks()) {
        return;
    }
    // Another number, so that the end of the time says nothing any more.
    let seq = next_seq();
    let mut waits = None;
    set_state.update(|h| {
        let Some((of, unsure)) = h.looks.stop.take() else {
            return;
        };
        let ask = h.restart_ask.as_mut();
        if let Some(ask) = ask.filter(|ask| ask.seq == of && ask.check == Check::Checking) {
            ask.seq = seq;
            waits = Some(unsure);
        }
    });
    if let Some(unsure) = waits {
        let pass = Pass {
            changed: Vec::new(),
            unsure,
        };
        crate::stop_check::checked(shared, sessions, seq, ScanOutcome::Done(pass));
    }
}

/// Whether the shells end with this window: nothing runs on without a
/// `rustermd`. One that does not answer can be busy, as the disk is, so its
/// tabs count as running.
pub(crate) fn tabs_end_with_window(sessions: &Sessions) -> bool {
    !sessions.is_daemon_connected()
}

/// The window ends: waits for the disk until `end` at the most.
pub(crate) fn last_answers(shared: Shared, sessions: &Rc<Sessions>, end: Instant) {
    let (state, _) = shared;
    while state.with(Rusterm::has_open_looks) {
        let answers = state.with(|h| Some(Arc::clone(&h.looks.desk.as_ref()?.answers)));
        if !answers.is_some_and(|answers| answers.wait(end)) {
            return;
        }
        looked(shared, sessions);
    }
}

#[cfg(test)]
#[path = "resume_look_tests.rs"]
mod tests;

#[cfg(test)]
mod name_source_tests {
    use super::*;

    #[test]
    fn a_name_that_is_seen_later_brings_where_it_is_from() {
        let sight = |name: &str, derived| Sight {
            claude: Some(ClaudeSessionInfo {
                id: "one".to_owned(),
                name: Some(name.to_owned()),
                derived,
                auto: false,
                inner: false,
                resumed: None,
            }),
            ended: false,
            reports: None,
            keep: false,
            signed_in: true,
        };
        let mut changes = Changes::default();
        changes.see(sight("main-1a", true));
        changes.see(sight("typed", false));
        let last = changes.list.back().map(|last| &last.event);
        assert_eq!(last, Some(&Event::Seen(sight("typed", false))));
    }

    #[test]
    fn auto_title_and_inner_survive_adds_a_name_and_is_new() {
        let make = |val: serde_json::Value| Sight {
            claude: Some(serde_json::from_value(val).unwrap()),
            ended: false,
            reports: None,
            keep: false,
            signed_in: true,
        };
        let auto = make(serde_json::json!({"id": "one", "name": "Same", "auto": true}));
        let given_same = make(serde_json::json!({"id": "one", "name": "Same"}));
        let inner = make(serde_json::json!({"id": "one", "name": "Inner", "inner": true}));
        let other_auto = make(serde_json::json!({"id": "one", "name": "Other", "auto": true}));

        // `auto` followed by `given` with the SAME words is new and keeps the
        // first look so it still establishes the conversation.
        let mut changes = Changes::default();
        changes.see(auto.clone());
        assert!(changes.is_new(&given_same));
        changes.see(given_same.clone());
        assert_eq!(changes.list.len(), 2);
        assert_eq!(
            changes.list.front().map(|c| &c.event),
            Some(&Event::Seen(auto))
        );
        assert_eq!(
            changes.list.back().map(|c| &c.event),
            Some(&Event::Seen(given_same.clone()))
        );

        // `given` followed by `auto` does not lose `given` (and is not new).
        assert!(!changes.is_new(&other_auto));
        changes.see(other_auto);
        assert_eq!(changes.list.len(), 2);
        assert_eq!(
            changes.list.back().map(|c| &c.event),
            Some(&Event::Seen(given_same.clone()))
        );

        // `inner: false` and `inner: true` must not merge via `adds_a_name`.
        assert!(!inner.adds_a_name(&given_same));
        assert!(changes.is_new(&inner));
        changes.see(inner.clone());
        assert_eq!(changes.list.len(), 3);
        assert_eq!(
            changes.list.back().map(|c| &c.event),
            Some(&Event::Seen(inner))
        );
    }

    #[test]
    fn rule_7_read_only_binds_to_launched_conversation_and_not_hand_started_one() {
        use crate::{Program, Status};

        let mut tab = Session::new("~", None, Program::Claude, Status::Idle);
        tab.read_only = true;
        tab.read_only_launch = true;

        let sight_for = |id: Option<&str>, ended: bool| Sight {
            claude: id.map(|id| ClaudeSessionInfo {
                id: id.to_owned(),
                name: None,
                derived: false,
                auto: false,
                resumed: None,
                inner: false,
            }),
            ended,
            reports: Some(false),
            signed_in: true,
            keep: false,
        };
        let chains = Chains::default();
        let mut links = Links::of(&chains);

        // 1. First conversation after read-only launch binds to read_only_sessions.
        let _ = decide(
            &mut tab,
            &sight_for(Some("ro-1"), false),
            &mut links,
            None,
            &|_| false,
        );
        assert!(!tab.read_only_launch);
        assert!(tab.read_only);
        assert!(tab.read_only_sessions.contains("ro-1"));
        assert!(tab.is_claude_read_only("ro-1"));

        // 2. When ro-1 ends, tab.read_only clears, while ro-1 stays remembered.
        let _ = decide(&mut tab, &sight_for(None, true), &mut links, None, &|_| {
            false
        });
        assert!(!tab.read_only);
        assert!(tab.is_claude_read_only("ro-1"));

        // 3. A fresh conversation started by hand in the same tab gets NO mark.
        let _ = decide(
            &mut tab,
            &sight_for(Some("hand-2"), false),
            &mut links,
            None,
            &|_| false,
        );
        assert!(!tab.read_only);
        assert!(!tab.read_only_sessions.contains("hand-2"));
        assert!(!tab.is_claude_read_only("hand-2"));
        assert!(tab.is_claude_read_only("ro-1"));
    }

    #[test]
    fn rule_7_plain_tab_and_inner_claude_never_pollute_read_only_sessions() {
        use crate::{Program, Status};

        let mut plain = Session::new("~", None, Program::Shell, Status::Idle);
        let sight = Sight {
            claude: Some(ClaudeSessionInfo {
                id: "hand-1".to_owned(),
                name: None,
                derived: false,
                auto: false,
                resumed: None,
                inner: false,
            }),
            ended: false,
            reports: Some(false),
            signed_in: true,
            keep: false,
        };
        let chains = Chains::default();
        let mut links = Links::of(&chains);
        let _ = decide(&mut plain, &sight, &mut links, None, &|_| false);
        assert!(!plain.read_only);
        assert!(plain.read_only_sessions.is_empty());

        // Inner Claude (`keep = true` as filtered by #573) leaves outer read-only intact.
        let mut outer = Session::new("~", None, Program::Claude, Status::Idle);
        outer.claude_session_id = Some("outer-ro".to_owned());
        outer.read_only = true;
        outer.read_only_sessions.insert("outer-ro".to_owned());
        let inner = Sight {
            claude: Some(ClaudeSessionInfo {
                id: "inner-hand".to_owned(),
                name: None,
                derived: false,
                auto: false,
                resumed: None,
                inner: true,
            }),
            keep: true,
            ..sight
        };
        let _ = decide(&mut outer, &inner, &mut links, None, &|_| false);
        assert!(outer.read_only);
        assert_eq!(outer.claude_session_id.as_deref(), Some("outer-ro"));
        assert!(!outer.read_only_sessions.contains("inner-hand"));
    }
}
