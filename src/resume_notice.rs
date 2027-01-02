//! The notice in a tab whose conversation was not resumed, and what its
//! buttons do (docs/rename.md 5.1).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use surface::{Align, Color, Length, Node, Role, Style, TextSpan};
use surface_app::{CursorStyle, View};
use surface_material::MaterialSymbol;
use weave_desktop::{action, Action, Sender};
use weave_surface::desktop::{BannerSeverity, BannerView};

use crate::claude_session::is_valid_session_id;
use crate::live::SessionId;
use crate::look::UI_FONT_FAMILY;
use crate::names::APP;
use crate::profiles::{Binding, DEFAULT};
use crate::resume_guard::{Answer, Guard, Places, Why};
use crate::resume_look::Held;
use crate::sessions::Sessions;
use crate::start_claude::{resume_line, Click};
use crate::start_claude_view::reason;
use crate::terminal::Prompt;
use crate::transport::SessionTransport;
use crate::two_tabs::Says;
use crate::view::{banner_inset, group, icon_button_colored, medium, pad, type_style, V};
use crate::{Program, Rusterm, Session, Shared, Ui};

/// What is known of the conversation of a notice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// A background job of Claude Code has it: the id of the job, and the
    /// configuration folder it was found in.
    Job { job: String, config: PathBuf },
    /// Another process or another tab has it.
    Elsewhere,
    /// It cannot be told whether something has it. `end` is the session that
    /// the user can resume by hand, if there is one.
    Unknown { end: Option<String> },
    /// Nothing has it: it can be resumed.
    Free,
    /// The agent no longer has it.
    Missing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Notice {
    /// The conversation.
    pub id: String,
    pub state: State,
    /// What the user can run, as it is shown and copied.
    pub command: Option<String>,
    pub checking: bool,
    /// The time of the last check, when it changed nothing.
    pub checked: Option<String>,
    pub dismissed: bool,
    /// "Resume" of the Inspector asked for it: the tab does not keep it.
    pub listed: bool,
    /// The tab gave the conversation up at the start, as another tab got it
    /// (#291). It is `listed` too: the tab does not keep it. A message to the
    /// tab is told what it was told without this notice.
    pub left: bool,
    /// The id that the conversation went on with, when another tab got that
    /// one. A tab holds `id` or this one.
    pub end: Option<String>,
    /// The other conversation that the tab had when the notice came. The
    /// notice goes when that one runs in the tab.
    pub own: Option<String>,
    /// A conversation of `agy`, and not of Claude Code.
    pub agy: bool,
}

impl Notice {
    pub(crate) fn new(id: &str, state: State, binding: &Binding, home: Option<&Path>) -> Self {
        Self {
            command: command(&state, binding, home),
            id: id.to_owned(),
            state,
            checking: false,
            checked: None,
            dismissed: false,
            listed: false,
            left: false,
            end: None,
            own: None,
            agy: false,
        }
    }

    pub(crate) fn title(&self) -> &'static str {
        if self.agy {
            return match self.state {
                State::Job { .. } | State::Elsewhere => {
                    "This tab’s agy conversation is still open somewhere else"
                }
                State::Unknown { .. } | State::Missing => {
                    "This tab’s agy conversation was not resumed"
                }
                State::Free => "This tab’s agy conversation can be resumed",
            };
        }
        match self.state {
            State::Job { .. } => "This tab’s Claude conversation still runs in the background",
            State::Elsewhere => "This tab’s Claude conversation is still open somewhere else",
            State::Unknown { .. } | State::Missing => {
                "This tab’s Claude conversation was not resumed"
            }
            State::Free => "This tab’s Claude conversation can be resumed",
        }
    }

    /// `off` is why "Resume" is off.
    pub(crate) fn text(&self, off: Option<&str>) -> String {
        let command = self.command.as_deref();
        let mut text = match self.state {
            State::Unknown { .. } if self.agy => {
                format!("{APP} could not check whether it is open somewhere else.")
            }
            State::Missing => "agy no longer has it. To begin a new one, run: agy".to_owned(),
            State::Job { .. } => {
                let run = command.map(|line| format!(" To open it here, run: {line}"));
                format!(
                    "It was not opened a second time.{}",
                    run.unwrap_or_default()
                )
            }
            State::Elsewhere => {
                "It was not opened a second time. Close it there, then check again.".to_owned()
            }
            State::Unknown { .. } => {
                let run = command
                    .map(|line| format!(" Only if you are sure that it has ended, run: {line}"));
                format!(
                    "{APP} could not tell whether it still runs.{}",
                    run.unwrap_or_default()
                )
            }
            State::Free if self.agy => "It is no longer open anywhere else.".to_owned(),
            State::Free => "It no longer runs anywhere else.".to_owned(),
        };
        if let Some(off) = off.filter(|_| self.state == State::Free) {
            text.push_str(&format!(" Resume is off: {off}."));
        }
        if let Some(time) = &self.checked {
            text.push_str(&format!(" Last checked at {time}."));
        }
        text
    }
}

/// `path` as a word that each shell expands to it, with a `~` for the home
/// folder. The `~` is not quoted, or the shell takes it as it is.
fn for_the_shell(path: &Path, home: Option<&Path>) -> String {
    let below = home.and_then(|home| path.strip_prefix(home).ok());
    let mut word = String::from(if below.is_some() { "~" } else { "" });
    for part in below.unwrap_or(path).components() {
        let Component::Normal(part) = part else {
            continue;
        };
        let part = part.to_string_lossy();
        let plain = |c: char| c.is_ascii_alphanumeric() || "._-+@%,".contains(c);
        word.push('/');
        if part.chars().all(plain) {
            word.push_str(&part);
        } else {
            word.push_str(&format!("'{}'", part.replace('\'', r"'\''")));
        }
    }
    word
}

/// Nothing for an id that a shell or `claude` would take for something else.
fn command(state: &State, binding: &Binding, home: Option<&Path>) -> Option<String> {
    let (line, config) = match state {
        State::Job { job, config } => {
            let safe = is_valid_session_id(job) && !job.starts_with('-');
            let line = safe.then(|| format!("claude attach {job}"))?;
            (line, Some(config.clone()))
        }
        // Not the id of the notice: an older one opens the older part.
        State::Unknown { end } => {
            let own = home.map(|home| binding.config(home));
            (resume_line(end.as_deref()?)?, own)
        }
        State::Elsewhere | State::Free | State::Missing => return None,
    };
    if binding.profile_id == DEFAULT {
        return Some(line);
    }
    let folder = for_the_shell(&config?, home);
    Some(format!("CLAUDE_CONFIG_DIR={folder} {line}"))
}

impl Guard {
    /// What `answer`, the last one of this guard, means for the notice.
    pub(crate) fn state(&self, answer: &Answer) -> State {
        match answer {
            Answer::Free(_) => State::Free,
            Answer::Unknown => self.cannot_tell(),
            Answer::Held => self.held_by(),
        }
    }

    pub(crate) fn why(&self, why: Why) -> State {
        match why {
            Why::Held => self.held_by(),
            Why::Unknown => self.cannot_tell(),
        }
    }

    /// For a conversation that is free, and cannot be resumed all the same.
    pub(crate) fn unknown(&mut self, id: &str) -> State {
        self.by_hand = self.by_hand(id);
        self.cannot_tell()
    }

    fn cannot_tell(&self) -> State {
        State::Unknown {
            end: self.by_hand.clone(),
        }
    }

    fn held_by(&self) -> State {
        match self.job.clone() {
            Some((job, config)) => State::Job { job, config },
            None => State::Elsewhere,
        }
    }
}

// ----- one conversation, one tab ------------------------------------------------

/// How long a typed line needs at most until its `claude` is among the
/// processes, where the guard sees it.
const STARTS: Duration = Duration::from_secs(30);

/// The conversations that a tab resumes just now. Two checks can both say
/// "free" before either `claude` runs.
#[derive(Clone, Debug, Default)]
pub(crate) struct Typed(Arc<Mutex<HashMap<String, (String, Instant)>>>);

impl Typed {
    /// Reserves the conversation `end` for the tab. `None` when another tab has
    /// it, and `false` when this tab had it already.
    pub(crate) fn reserve(&self, end: &str, tab_id: &str) -> Option<bool> {
        let mut typed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        typed.retain(|_, (_, at)| at.elapsed() < STARTS);
        let known = typed.get(end).map(|(tab, _)| tab == tab_id);
        if known == Some(false) {
            return None;
        }
        if known.is_none() {
            typed.insert(end.to_owned(), (tab_id.to_owned(), Instant::now()));
        }
        Some(known.is_none())
    }

    /// Nothing was typed.
    pub(crate) fn release(&self, end: &str) {
        let mut typed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        typed.remove(end);
    }
}

// ----- what a button asks -------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A check of a conversation that has no notice yet.
    First,
    /// The same for a conversation of `agy`.
    FirstAgy,
    /// Which of the two conversations of a tab is resumed.
    WhoResumes,
    /// Types nothing.
    Check,
    /// "Resume" of the notice.
    Resume,
    /// "Resume" of the Inspector.
    Listed,
    /// "Copy command" of a command that names a conversation.
    Copy,
}

pub(crate) enum Outcome {
    Refused(State),
    Free,
    /// Free, and the line for it. It is typed only when the tab is still open.
    Ready(Line),
    /// The line of this session was typed.
    Typed(String),
    NotTyped,
}

/// A press of a button, to be done off the thread that draws.
pub(crate) struct Press {
    kind: Kind,
    click: Click,
    live: Option<SessionId>,
    transport: Option<Arc<dyn SessionTransport>>,
}

/// What is typed after a press, also off the thread that draws.
pub(crate) struct Line {
    end: String,
    line: String,
    typed: Typed,
    transport: Arc<dyn SessionTransport>,
    /// What the user had typed when the press began.
    seq: u64,
}

pub(crate) struct Told {
    kind: Kind,
    tab_id: String,
    id: String,
    live: Option<SessionId>,
    outcome: Outcome,
}

/// The answer about a conversation of `agy` of which nothing was noted.
fn agy_checked(tab_id: String, id: String, live: Option<SessionId>, state: State) -> Told {
    let outcome = match state {
        State::Free => Outcome::Free,
        state => Outcome::Refused(state),
    };
    Told {
        kind: Kind::FirstAgy,
        tab_id,
        id,
        live,
        outcome,
    }
}

impl Told {
    /// Nothing to say about the tab.
    fn nothing(tab_id: String) -> Self {
        Self {
            kind: Kind::WhoResumes,
            tab_id,
            id: String::new(),
            live: None,
            outcome: Outcome::NotTyped,
        }
    }

    pub(crate) fn tab_id(&self) -> &str {
        &self.tab_id
    }
}

impl Press {
    pub(crate) fn new(
        kind: Kind,
        click: Click,
        live: Option<SessionId>,
        transport: Option<Arc<dyn SessionTransport>>,
    ) -> Self {
        Self {
            kind,
            click,
            live,
            transport,
        }
    }

    /// Reads files and processes, and waits when the conversation was written
    /// lately. It types nothing.
    pub(crate) fn run(self) -> Told {
        let outcome = if matches!(self.kind, Kind::First | Kind::Check) {
            match self.click.free() {
                Ok(_) => Outcome::Free,
                Err(state) => Outcome::Refused(state),
            }
        } else {
            // This is not the thread that draws, so it may ask.
            if let Some(transport) = &self.transport {
                let _ = transport.sync_state();
            }
            let seq = self.transport.as_ref().map_or(0, |t| t.user_input_seq());
            match (self.click.line(), self.transport) {
                (Err(state), _) => Outcome::Refused(state),
                (Ok(_), None) => Outcome::NotTyped,
                (Ok((end, line)), Some(transport)) => Outcome::Ready(Line {
                    end,
                    line,
                    typed: self.click.typed,
                    transport,
                    seq,
                }),
            }
        };
        Told {
            kind: self.kind,
            tab_id: self.click.tab_id,
            id: self.click.id,
            live: self.live,
            outcome,
        }
    }
}

impl Line {
    fn type_for(self, tab_id: &str) -> Outcome {
        if !crate::resume_once::untouched(self.transport.as_ref(), self.seq) {
            return Outcome::NotTyped;
        }
        let Some(new) = self.typed.reserve(&self.end, tab_id) else {
            return Outcome::Refused(State::Elsewhere);
        };
        // Only at an empty prompt: the holder of the terminal looks.
        match crate::start_claude::type_line(self.transport.as_ref(), &self.line) {
            Some(Prompt::Ready) => Outcome::Typed(self.end),
            Some(_) => {
                if new {
                    self.typed.release(&self.end);
                }
                Outcome::NotTyped
            }
            // The answer was lost, so it may be typed.
            None => Outcome::NotTyped,
        }
    }
}

impl Rusterm {
    fn tab(&self, tab_id: &str) -> Option<(&crate::ProfileState, &Session)> {
        self.profiles.iter().find_map(|desk| {
            let mut tabs = desk.workspaces.iter().flat_map(|w| &w.sessions);
            Some((desk, tabs.find(|tab| tab.tab_id == tab_id)?))
        })
    }

    /// The notice of the tab, as long as the tab keeps its conversation.
    pub(crate) fn notice(&self, tab_id: &str) -> Option<&Notice> {
        let notice = self.notices.get(tab_id)?;
        let (_, tab) = self.tab(tab_id)?;
        let id = Some(notice.id.as_str());
        if notice.agy {
            let keeps = tab.waiting_agy() == id && !tab.asked_agy();
            return keeps.then_some(notice);
        }
        let keeps = if tab.claude_session_id.as_deref() == id {
            // Else the conversation runs in the tab.
            tab.resume_pending
        } else {
            tab.waiting_claude_session_id.as_deref() == id
        };
        // Not over a conversation that the tab has by now.
        let over = notice.left && tab.claude_session_id.is_some();
        ((notice.listed || keeps) && !over).then_some(notice)
    }

    /// The conversation that the tab `tab_id` did not resume, and why, as long
    /// as the tab keeps it.
    pub(crate) fn not_resumed(&self, tab_id: &str) -> Option<(&str, Why)> {
        let notice = self.notice(tab_id);
        let notice = notice.filter(|notice| !notice.listed && !notice.agy)?;
        let why = match notice.state {
            State::Job { .. } | State::Elsewhere => Why::Held,
            State::Unknown { .. } => Why::Unknown,
            State::Free | State::Missing => return None,
        };
        Some((&notice.id, why))
    }

    /// Notes that the tab did not resume `id`.
    pub(crate) fn note(&mut self, tab_id: &str, id: &str, state: State, binding: &Binding) {
        let home = Places::current().home;
        let mut notice = Notice::new(id, state, binding, home.as_deref());
        notice.own = match self.notices.get(tab_id).filter(|old| old.id == id) {
            // Another Claude can run in the tab by now.
            Some(old) => old.own.clone(),
            None => {
                let own = self.tab(tab_id).map(|(_, tab)| &tab.claude_session_id);
                own.cloned().flatten().filter(|own| own != id)
            }
        };
        self.notices.insert(tab_id.to_owned(), notice);
    }

    /// Notes that the tab gave `id` up, as another tab got it at the start.
    pub(crate) fn note_left(&mut self, tab_id: &str, id: &str, binding: &Binding) {
        self.note(tab_id, id, State::Elsewhere, binding);
        if let Some(notice) = self.notices.get_mut(tab_id) {
            (notice.listed, notice.left) = (true, true);
        }
    }

    /// Notes where the conversation of the notice of the tab went on.
    pub(crate) fn note_went_on(&mut self, tab_id: &str, end: &str) {
        if let Some(notice) = self.notices.get_mut(tab_id) {
            notice.end = (notice.id != end).then(|| end.to_owned());
        }
    }

    /// What a press in the tab asks about. The tabs that have a conversation
    /// count, and not those that wait for one: each of them may get it.
    pub(crate) fn click(&self, tab_id: &str, id: &str) -> Option<Click> {
        let (desk, tab) = self.tab(tab_id)?;
        let mut binding = desk.profile.binding();
        binding.auth_source = tab.auth_source;
        let open = self
            .profiles
            .iter()
            .flat_map(|desk| &desk.workspaces)
            .flat_map(|workspace| &workspace.sessions)
            .filter(|tab| tab.tab_id != tab_id)
            .filter_map(crate::resume_look::own_by_now)
            .collect();
        Some(Click {
            tab_id: tab_id.to_owned(),
            id: id.to_owned(),
            open,
            binding,
            places: Places::current(),
            typed: self.typed.clone(),
            efforts: self.tab(tab_id)?.1.efforts.clone(),
            read_only: self.is_claude_conversation_read_only(tab, id),
            folder: tab.path.clone(),
        })
    }

    /// Asks the guard again about the conversation of the notice, and types
    /// nothing. `false` when there is nothing to ask about.
    pub(crate) fn check_again(&mut self, tab_id: &str, sessions: &Sessions) -> bool {
        self.press(Kind::Check, tab_id, sessions)
    }

    /// Asks the guard again, and types the line at the empty prompt.
    pub(crate) fn resume_again(&mut self, tab_id: &str, sessions: &Sessions) -> bool {
        self.press(Kind::Resume, tab_id, sessions)
    }

    fn press(&mut self, kind: Kind, tab_id: &str, sessions: &Sessions) -> bool {
        let Some(notice) = self.notice(tab_id).filter(|notice| !notice.checking) else {
            return false;
        };
        let (id, agy) = (notice.id.clone(), notice.agy);
        if let Some(notice) = self.notices.get_mut(tab_id) {
            notice.checking = true;
        }
        if kind == Kind::Resume {
            self.await_pressed(tab_id, sessions);
        }
        if agy {
            self.press_agy(kind, tab_id, id, sessions);
            return true;
        }
        self.ask(kind, tab_id, &id, sessions);
        true
    }

    /// Asks about a conversation of which nothing is known yet: its notice
    /// comes with the answer.
    pub(crate) fn check_first(&mut self, tab_id: &str, id: &str, sessions: &Sessions) {
        self.ask(Kind::First, tab_id, id, sessions);
    }

    /// The same for `agy`. Asking takes a while when a lock is there, so it is
    /// done off this thread too.
    pub(crate) fn check_agy_first(&mut self, tab_id: &str, id: &str) {
        let live = self.tab(tab_id).and_then(|(_, tab)| tab.live);
        let (home, tab_id, id) = (Places::current().home, tab_id.to_owned(), id.to_owned());
        self.off_this_thread(move || {
            let state = crate::agy_resume::check(home.as_deref(), &id);
            agy_checked(tab_id, id, live, state)
        });
    }

    /// A tab with a conversation of each: the transcripts say which one it
    /// waits for, and they can be long. So all of it is asked off this thread.
    pub(crate) fn check_both_first(&mut self, tab: Session, places: Places, binding: Binding) {
        let gone = self.holders_gone;
        let waits = tab.waiting_claude_session_id.clone();
        let waits = waits.filter(|id| Some(id) != tab.claude_session_id.as_ref());
        let claude = waits.and_then(|id| {
            let click = self.click(&tab.tab_id, &id)?;
            Some((id, Press::new(Kind::First, click, tab.live, None)))
        });
        self.off_this_thread(move || {
            let mut guards = Default::default();
            let of = (&places, &binding);
            if crate::resume_once::agy_first(&tab, of, gone, &mut guards) {
                let id = tab.waiting_agy().unwrap_or_default().to_owned();
                let state = crate::agy_resume::check(places.home.as_deref(), &id);
                return agy_checked(tab.tab_id.clone(), id, tab.live, state);
            }
            let Some((id, press)) = claude else {
                return Told::nothing(tab.tab_id.clone());
            };
            let guard = Guard::of(&places, &binding.profile_id);
            let mut guard = match gone {
                Some(at) => guard.holders_gone(at),
                None => guard,
            };
            match guard.ask(&id) {
                // It has to be watched first.
                Answer::Free(free) if free.written.is_some() => press.run(),
                answer => Told {
                    kind: Kind::First,
                    tab_id: tab.tab_id.clone(),
                    id,
                    live: tab.live,
                    outcome: Outcome::Refused(guard.state(&answer)),
                },
            }
        });
    }

    /// Asks for each tab with a conversation of both which one is resumed.
    pub(crate) fn ask_who_resumes(&mut self) {
        self.agy_taken.clear();
        let places = Places::current();
        let mut both = Vec::new();
        for desk in &self.profiles {
            let profile = desk.profile.binding().profile_id;
            for tab in desk.workspaces.iter().flat_map(|w| &w.sessions) {
                let claude = [&tab.claude_session_id, &tab.waiting_claude_session_id];
                let claude: Vec<_> = claude
                    .into_iter()
                    .flatten()
                    .filter(|id| crate::claude_session::is_valid_session_id(id))
                    .cloned()
                    .collect();
                let agy = tab.other_agent.as_ref();
                let agy = agy.filter(|a| a.kind == crate::other_agent::AGY && a.is_well_formed());
                if let Some(agy) = agy.filter(|_| !claude.is_empty()) {
                    let agy = agy.session_id.clone();
                    both.push((tab.tab_id.clone(), agy, claude, profile.clone()));
                }
            }
        }
        for (tab_id, id, claude, profile) in both {
            let places = places.clone();
            self.off_this_thread(move || {
                let claude: Vec<_> = claude.iter().map(String::as_str).collect();
                let of = (&places, profile.as_str());
                let mut guards = Default::default();
                let agy = crate::resume_once::agy_used_last(&id, &claude, of, None, &mut guards);
                Told {
                    kind: Kind::WhoResumes,
                    tab_id,
                    id,
                    live: None,
                    outcome: if agy {
                        Outcome::Free
                    } else {
                        Outcome::NotTyped
                    },
                }
            });
        }
    }

    /// The answer of [`Self::check_agy_first`].
    fn agy_first_told(&mut self, tab_id: &str, id: &str, state: State) {
        let waits = self.tab(tab_id).is_some_and(|(_, tab)| {
            tab.waiting_agy() == Some(id) && !tab.asked_agy() && !tab.runs_its_own()
        });
        // A notice that is there stays, also one of Claude Code.
        if !waits || self.notice(tab_id).is_some() {
            return;
        }
        // Another tab may have been given it while it was asked about.
        let state = match crate::agy_resume::holder(self, tab_id, id) {
            Some(_) => State::Elsewhere,
            None => state,
        };
        self.note_agy(tab_id, id, state);
    }

    /// Copies the command of the notice. One that names a conversation is made
    /// again first, off this thread: it can have gone on under another id
    /// since (#281).
    pub(crate) fn copy_command(&mut self, tab_id: &str, sessions: &Sessions) {
        let Some(notice) = self.notice(tab_id) else {
            return;
        };
        let Some(shown) = notice.command.clone() else {
            return;
        };
        let id = notice.id.clone();
        let names_one = matches!(notice.state, State::Unknown { .. });
        let Some((desk, tab)) = self.tab(tab_id).filter(|_| names_one) else {
            sessions.copy_text(&shown);
            return;
        };
        let mut binding = desk.profile.binding();
        binding.auth_source = tab.auth_source;
        let is_ro = self.is_claude_conversation_read_only(tab, &id);
        let folder = tab.path.clone();
        let (live, places) = (tab.live, Places::current());
        let tab_id = tab_id.to_owned();
        let (copying, clipboard) = sessions.copy_on_its_way();
        self.off_this_thread(move || {
            let mut guard = Guard::transcripts_of(&places, &binding.profile_id);
            let end = guard.by_hand(&id);
            let state = State::Unknown { end };
            // Empty when there is none or a read-only command cannot be built safely.
            let line = if is_ro {
                let data_dir = crate::restart_window::data_dir();
                let socket = crate::control::default_socket_path();
                match crate::roles::resolve_claude_read_only_resume(
                    true,
                    folder.as_deref(),
                    data_dir.as_deref(),
                    &socket,
                    Some(binding.auth_source.as_str()),
                ) {
                    Ok(Some(settings_file)) => command(&state, &binding, places.home.as_deref())
                        .map(|cmd| {
                            format!(
                                "{cmd} {}",
                                crate::roles::claude_read_only_resume_args(&settings_file)
                            )
                        }),
                    _ => None,
                }
            } else {
                command(&state, &binding, places.home.as_deref())
            };
            copying.finish(&clipboard, Some(line.unwrap_or_default()));
            Told {
                kind: Kind::Copy,
                tab_id,
                id,
                live,
                outcome: Outcome::Refused(state),
            }
        });
    }

    /// The notice shows the command that was copied.
    fn follow_command(&mut self, told: Told) {
        let Some((desk, tab)) = self.tab(&told.tab_id) else {
            return;
        };
        let mut binding = desk.profile.binding();
        binding.auth_source = tab.auth_source;
        let home = Places::current().home;
        let notice = self.notices.get_mut(&told.tab_id);
        let notice = notice.filter(|notice| notice.id == told.id);
        if let (Some(notice), Outcome::Refused(state)) = (notice, told.outcome) {
            if matches!(notice.state, State::Unknown { .. }) {
                notice.command = command(&state, &binding, home.as_deref());
                notice.state = state;
            }
        }
    }

    /// "Resume" of the Inspector.
    pub(crate) fn resume_listed(&mut self, tab_id: &str, id: &str, sessions: &Sessions) {
        match crate::start_claude::resume_now(self, tab_id, id) {
            Some(click) => {
                self.await_pressed(tab_id, sessions);
                self.run(Kind::Listed, click, sessions);
            }
            // Another tab has opened it since the list was made.
            None => {
                let live = self.tab(tab_id).and_then(|(_, tab)| tab.live);
                self.told(Told {
                    kind: Kind::Listed,
                    tab_id: tab_id.to_owned(),
                    id: id.to_owned(),
                    live,
                    outcome: Outcome::Refused(State::Elsewhere),
                });
            }
        }
    }

    /// The same for a conversation of `agy`. "Resume" types also when it
    /// cannot be told whether something has it: the notice says so.
    fn press_agy(&mut self, kind: Kind, tab_id: &str, id: String, sessions: &Sessions) {
        let (live, agy_ro) = self
            .tab(tab_id)
            .map(|(_, tab)| (tab.live, tab.is_agy_read_only(&id)))
            .unwrap_or((None, false));
        let transport = live.and_then(|id| Some(sessions.live(id)?.transport().clone()));
        let other = crate::agy_resume::holder(self, tab_id, &id).is_some();
        // What was seen before the line says nothing of it.
        if kind == Kind::Resume {
            if let Some(live) = live.and_then(|id| sessions.live(id)) {
                let slot = live.agy_slot();
                let mut seen = slot.lock().unwrap_or_else(PoisonError::into_inner);
                seen.typed(Instant::now());
            }
        }
        let (home, typed) = (Places::current().home, self.typed.clone());
        let tab_id = tab_id.to_owned();
        self.off_this_thread(move || {
            if let Some(transport) = &transport {
                let _ = transport.sync_state();
            }
            let seq = transport.as_ref().map_or(0, |t| t.user_input_seq());
            let state = match other {
                true => State::Elsewhere,
                false => crate::agy_resume::check(home.as_deref(), &id),
            };
            let resume_cmd = crate::agy_resume::line_for_mode(&id, agy_ro);
            let outcome = match (kind == Kind::Resume, state, resume_cmd, transport) {
                (true, State::Free | State::Unknown { .. }, Some(cmd), Some(transport)) => {
                    Outcome::Ready(Line {
                        end: crate::agy_resume::key(&id),
                        line: cmd,
                        typed,
                        transport,
                        seq,
                    })
                }
                (true, State::Free | State::Unknown { .. }, Some(_), None) => Outcome::NotTyped,
                (_, State::Free, Some(_), _) => Outcome::Free,
                (_, state, _, _) => Outcome::Refused(state),
            };
            Told {
                kind,
                tab_id,
                id,
                live,
                outcome,
            }
        });
    }

    /// The answer to a press on the notice of `agy`.
    fn agy_is_told(&mut self, told: Told) {
        let Told {
            kind,
            tab_id,
            id,
            live,
            outcome,
        } = told;
        let Some(notice) = self.notices.get(&tab_id) else {
            return;
        };
        let (dismissed, before) = (notice.dismissed, notice.state.clone());
        let state = match outcome {
            Outcome::Refused(state) => state,
            Outcome::Free => State::Free,
            Outcome::Ready(line) => {
                if let Some(notice) = self.notices.get_mut(&tab_id) {
                    notice.checking = true;
                }
                self.off_this_thread(move || Told {
                    kind,
                    outcome: line.type_for(&tab_id),
                    tab_id,
                    id,
                    live,
                });
                return;
            }
            Outcome::Typed(_) => {
                self.notices.remove(&tab_id);
                let all = self.profiles.iter_mut().flat_map(|p| &mut p.workspaces);
                let mut tabs = all.flat_map(|w| &mut w.sessions);
                if let Some(tab) = tabs.find(|tab| tab.tab_id == tab_id) {
                    tab.typed_agy();
                }
                return;
            }
            Outcome::NotTyped => return,
        };
        let same = kind == Kind::Check && before == state && state != State::Free;
        self.note_agy(&tab_id, &id, state);
        if let Some(notice) = self.notices.get_mut(&tab_id) {
            notice.dismissed = dismissed;
            notice.checked = same.then(clock);
        }
    }

    fn ask(&mut self, kind: Kind, tab_id: &str, id: &str, sessions: &Sessions) {
        if let Some(click) = self.click(tab_id, id) {
            self.run(kind, click, sessions);
        }
    }

    fn run(&mut self, kind: Kind, click: Click, sessions: &Sessions) {
        let live = self.tab(&click.tab_id).and_then(|(_, tab)| tab.live);
        let transport = live.and_then(|id| Some(sessions.live(id)?.transport().clone()));
        let press = Press::new(kind, click, live, transport);
        self.off_this_thread(move || press.run());
    }

    fn off_this_thread(&mut self, work: impl FnOnce() -> Told + Send + 'static) {
        match self.notice_tx.clone() {
            Some(tx) => {
                std::thread::spawn(move || tx.send(work()));
            }
            // Only a window has a thread to come back to.
            None => self.told(work()),
        }
    }

    /// Takes the answer to a press. Only a line that was typed changes the tab.
    /// While the ids of the tab wait for the disk, the answer waits too.
    pub(crate) fn told(&mut self, told: Told) {
        let tab_id = told.tab_id.clone();
        if let Some(Held::Told(told)) = self.hold(&tab_id, Held::Told(told)) {
            self.is_told(told);
        }
    }

    /// The same, for a tab whose ids are decided.
    pub(crate) fn is_told(&mut self, told: Told) {
        if told.kind == Kind::WhoResumes {
            if matches!(told.outcome, Outcome::Free) {
                self.agy_taken.insert(told.tab_id);
            }
            return;
        }
        if told.kind == Kind::Copy {
            self.follow_command(told);
            return;
        }
        // Also for a tab that was closed: it can come back.
        if let Some(notice) = self.notices.get_mut(&told.tab_id) {
            notice.checking = false;
        }
        let same_live = self
            .tab(&told.tab_id)
            .is_some_and(|(_, tab)| tab.live == told.live);
        let pressed = matches!(told.kind, Kind::Resume | Kind::Listed);
        match told.outcome {
            Outcome::Typed(_) if pressed && same_live => self.press_typed(&told.tab_id),
            Outcome::Ready(_) => {}
            _ if pressed && same_live => self.press_failed(&told.tab_id),
            _ => {}
        }
        // A conversation that moved keeps its level under the id it goes on
        // with.
        if let Outcome::Typed(end) = &told.outcome {
            self.keep_effort(&told.tab_id, &told.id, end);
        }
        let Some((desk, tab)) = self.tab(&told.tab_id) else {
            return;
        };
        let mut binding = desk.profile.binding();
        binding.auth_source = tab.auth_source;
        let Told {
            kind,
            tab_id,
            id,
            live,
            outcome,
        } = told;
        if kind == Kind::FirstAgy {
            let state = match outcome {
                Outcome::Refused(state) => state,
                _ => State::Free,
            };
            if tab.live == live {
                self.agy_first_told(&tab_id, &id, state);
            }
            return;
        }
        // A line that is not typed now never will be.
        let dropped = pressed && matches!(outcome, Outcome::Ready(_));
        // The shell was started again since.
        if tab.live != live {
            if dropped {
                self.press_failed(&tab_id);
            }
            return;
        }
        if self
            .notices
            .get(&tab_id)
            .is_some_and(|n| n.agy && n.id == id)
        {
            self.agy_is_told(Told {
                kind,
                tab_id,
                id,
                live,
                outcome,
            });
            return;
        }
        // Its own conversation came up while this one was watched.
        if kind == Kind::First && tab.runs_its_own() {
            return;
        }
        let known = self.notices.get(&tab_id).filter(|notice| notice.id == id);
        // The conversation was taken up since.
        if known.is_none() && matches!(kind, Kind::Check | Kind::Resume) {
            if dropped {
                self.press_failed(&tab_id);
            }
            return;
        }
        let dismissed = kind != Kind::Listed && known.is_some_and(|notice| notice.dismissed);
        let listed = known.map_or(kind == Kind::Listed, |notice| notice.listed);
        let left = known.is_some_and(|notice| notice.left);
        let end = known.and_then(|notice| notice.end.clone());
        let before = known.map(|notice| notice.state.clone());
        let state = match outcome {
            Outcome::Refused(state) => state,
            Outcome::Free => State::Free,
            Outcome::Ready(line) => {
                if let Some(notice) = self.notices.get_mut(&tab_id) {
                    notice.checking = true;
                }
                self.off_this_thread(move || Told {
                    kind,
                    outcome: line.type_for(&tab_id),
                    tab_id,
                    id,
                    live,
                });
                return;
            }
            Outcome::Typed(end) => {
                self.notices.remove(&tab_id);
                if kind == Kind::Resume && !listed {
                    self.resumes(&tab_id, &id, end);
                }
                return;
            }
            Outcome::NotTyped => return,
        };
        let same = kind == Kind::Check && before.as_ref() == Some(&state) && state != State::Free;
        self.note(&tab_id, &id, state, &binding);
        if let Some(notice) = self.notices.get_mut(&tab_id) {
            notice.listed = listed;
            notice.left = left;
            notice.end = end;
            notice.dismissed = dismissed;
            notice.checked = same.then(clock);
        }
    }

    /// The level of the conversation `id` of a tab is that of `end` too, when
    /// that one has none.
    fn keep_effort(&mut self, tab_id: &str, id: &str, end: &str) {
        let tab = self
            .profiles
            .iter_mut()
            .flat_map(|desk| &mut desk.workspaces)
            .flat_map(|workspace| &mut workspace.sessions)
            .find(|tab| tab.tab_id == tab_id);
        let Some(tab) = tab else { return };
        if let Some(effort) = crate::effort::of(&tab.efforts, &[end, id]) {
            tab.efforts.insert(end.to_owned(), effort.to_owned());
        }
    }

    /// The tab resumes the session `end` of the conversation `id`.
    fn resumes(&mut self, tab_id: &str, id: &str, end: String) {
        let profile = self.tab(tab_id).map(|(desk, _)| desk.profile.id.clone());
        let signed_in = profile.is_some_and(|profile| self.is_signed_in(&profile));
        let ro_anywhere = self
            .profiles
            .iter()
            .flat_map(|p| &p.workspaces)
            .flat_map(|w| &w.sessions)
            .any(|s| s.read_only_sessions.contains(id));
        let tab = self
            .profiles
            .iter_mut()
            .flat_map(|desk| &mut desk.workspaces)
            .flat_map(|workspace| &mut workspace.sessions)
            .find(|tab| tab.tab_id == tab_id);
        let Some(tab) = tab else { return };
        if ro_anywhere || tab.is_claude_read_only(id) {
            tab.read_only_sessions.insert(id.to_owned());
            tab.read_only_sessions.insert(end.clone());
            tab.read_only = true;
        }
        // A second conversation of the tab waits on.
        let other = [&tab.claude_session_id, &tab.waiting_claude_session_id]
            .into_iter()
            .flatten()
            .find(|other| *other != id)
            .cloned();
        tab.resumes_one_of_two(&end, other.as_ref(), signed_in);
        let waiting = Some(other.unwrap_or_else(|| end.clone()));
        tab.hold_conversations(Some(end.clone()), waiting, &[id, &end]);
        tab.program = Program::Claude;
        tab.resume_pending = true;
    }
}

/// The time of day.
fn clock() -> String {
    // SAFETY: an all-zero `tm` is valid, and both pointers are to locals.
    let tm = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        tm
    };
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

// ----- the bar ------------------------------------------------------------------

/// The buttons of the bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Button {
    /// "Go to that tab".
    Go,
    Copy,
    Check,
    Resume,
    Dismiss,
}

/// The bar of a notice alone, as its tests draw it.
#[cfg(test)]
pub(crate) fn bar(notice: &Notice, off: Option<&str>, on: &dyn Fn(Button) -> Action) -> V {
    bar_naming(notice, off, None, false, on)
}

/// The approved bar, with the tab that has the conversation, when one does.
/// `BannerView` gives its box, but its text never gives up width: a long command
/// would push the buttons out of the window. So what is in the box is laid out
/// here.
fn bar_naming(
    notice: &Notice,
    off: Option<&str>,
    other: Option<&Says>,
    agy_read_only: bool,
    on: &dyn Fn(Button) -> Action,
) -> V {
    let theme = crate::dialog::theme();
    let colors = &theme.colors;
    let unsure = matches!(notice.state, State::Unknown { .. });
    let (severity, symbol, ink, action) = if unsure && !notice.agy {
        let ink = colors.on_tertiary_container;
        (BannerSeverity::Warning, MaterialSymbol::Warning, ink, ink)
    } else {
        let ink = colors.on_secondary_container;
        (
            BannerSeverity::Info,
            MaterialSymbol::Info,
            ink,
            colors.primary,
        )
    };
    let mut buttons = Vec::new();
    if other.is_some() {
        buttons.push(crate::two_tabs::go_button(action, on(Button::Go)));
    }
    if notice.command.is_some() {
        let press = Some(on(Button::Copy));
        buttons.push(button("resume-copy", "Copy command", action, press));
    }
    // Of `agy` there is no command to copy: "Resume" runs it only when allowed.
    if notice.agy && unsure && !notice.checking {
        let press = (off.is_none()
            && crate::agy_resume::line_for_mode(&notice.id, agy_read_only).is_some())
        .then(|| on(Button::Resume));
        buttons.push(button(
            "resume-check",
            "Check again",
            action,
            Some(on(Button::Check)),
        ));
        buttons.push(button("resume-now", "Resume", action, press));
    }
    let check = match (notice.checking, &notice.state) {
        (true, _) => button("resume-check", "Checking…", action, None),
        (false, State::Free) => {
            let blocked_agy =
                notice.agy && crate::agy_resume::line_for_mode(&notice.id, agy_read_only).is_none();
            let press = (off.is_none() && !blocked_agy).then(|| on(Button::Resume));
            button("resume-now", "Resume", action, press)
        }
        (false, _) => {
            let press = Some(on(Button::Check));
            button("resume-check", "Check again", action, press)
        }
    };
    let alone = notice.agy && !notice.checking && (unsure || notice.state == State::Missing);
    if !alone {
        buttons.push(check);
    }
    buttons.push(
        icon_button_colored(
            "resume-notice-dismiss",
            "Dismiss notice",
            32.,
            MaterialSymbol::Close,
            ink,
        )
        .on_press(on(Button::Dismiss)),
    );
    let (title, text) = match other {
        Some(says) => {
            let checked = notice.checked.as_deref();
            let checked = checked.map(|time| format!(" Last checked at {time}."));
            (
                says.title,
                format!("{}{}", says.text, checked.unwrap_or_default()),
            )
        }
        None => (notice.title(), notice.text(off)),
    };
    let words = View::new(
        Node::new(Role::Status, text.as_str())
            .text_spans(match notice.state {
                // The program to run is the last word.
                State::Missing => vec![
                    TextSpan::new(text.trim_end_matches("agy")),
                    TextSpan::new("agy").monospace(),
                ],
                _ => spans(&text, notice.command.as_deref()),
            })
            .styled(type_style(14., ink, UI_FONT_FAMILY)),
    );
    frame(
        "resume-notice",
        &text,
        (severity, symbol, ink),
        [medium(title, 14., ink), words],
        buttons,
    )
}

/// The box of a notice above a terminal: the sign, the title over the text, and
/// the buttons, which go below the text in a very narrow window.
pub(crate) fn frame(
    id: &str,
    summary: &str,
    (severity, symbol, ink): (BannerSeverity, MaterialSymbol, Color),
    lines: [V; 2],
    buttons: Vec<V>,
) -> V {
    let title = lines[0].node().name().to_owned();
    let copy = View::new(
        Node::new(Role::Group, "").styled(Style::column().width(Length::Px(200.)).grow(1.).gap(2.)),
    )
    .children(lines);
    BannerView::new(id, summary)
        .title(&title)
        .severity(severity)
        .build(crate::dialog::theme())
        .children([
            crate::view::symbol(&format!("{id}-icon"), symbol, ink),
            // In a very narrow window the buttons go below the text.
            View::new(
                Node::new(Role::Group, "")
                    .styled(
                        Style::row()
                            .align(Align::Center)
                            .gap(12.)
                            .grow(1.)
                            .wrap(true),
                    )
                    .shrink_to_fit_width(),
            )
            .children([
                copy,
                group("", Style::row().align(Align::Center).gap(4.), buttons),
            ]),
        ])
}

/// The command stands out, as it is typed.
fn spans(text: &str, command: Option<&str>) -> Vec<TextSpan> {
    let parts = command.and_then(|command| {
        let (before, after) = text.split_once(command)?;
        Some([
            TextSpan::new(before),
            TextSpan::new(command).monospace(),
            TextSpan::new(after),
        ])
    });
    match parts {
        Some(parts) => parts
            .into_iter()
            .filter(|span| !span.text.is_empty())
            .collect(),
        None => vec![TextSpan::new(text)],
    }
}

/// A text button. Without `press` it is off.
pub(crate) fn button(id: &str, label: &str, color: Color, press: Option<Action>) -> V {
    let ink = if press.is_some() {
        color
    } else {
        let Color(r, g, b, _) = color;
        Color(r, g, b, 128)
    };
    let node = crate::look::focusable(
        Role::Button,
        label,
        Style::row()
            .height(Length::Px(32.))
            .radius(16.)
            .align(Align::Center)
            .state_layer(ink),
    )
    .id(id)
    .disabled(press.is_none());
    let view = View::new(node).children([pad(10.), medium(label, 13., ink), pad(10.)]);
    match press {
        Some(press) => view.cursor(CursorStyle::Pointer).on_press(press),
        None => view,
    }
}

/// The notice above the terminal of the tab.
pub(crate) fn view(app: &Rusterm, session: &Session, state: Shared, ui: &Ui) -> Option<[V; 2]> {
    let notice = app
        .notice(&session.tab_id)
        .filter(|notice| !notice.dismissed)?;
    let sessions = ui.as_ref()?;
    let off = if session.program == Program::Shell {
        let facts = app.shell_panel.facts.get(&session.tab_id);
        reason(facts.map_or(Prompt::Unsure, |facts| facts.prompt))
    } else {
        reason(Prompt::Busy)
    };
    let other = crate::two_tabs::says(app, &session.tab_id);
    let on = |button: Button| {
        if let (Button::Go, Some(says)) = (button, &other) {
            return crate::two_tabs::go(state, ui, says.go.clone());
        }
        let (sessions, tab_id) = (Rc::clone(sessions), session.tab_id.clone());
        let live = session.live;
        action(move || {
            match button {
                Button::Go => {}
                Button::Copy => state.1.update(|h| {
                    h.copy_command(&tab_id, &sessions);
                }),
                Button::Check => state.1.update(|h| {
                    h.check_again(&tab_id, &sessions);
                }),
                Button::Resume => state.1.update(|h| {
                    h.resume_again(&tab_id, &sessions);
                }),
                Button::Dismiss => state.1.update(|h| {
                    if let Some(notice) = h.notices.get_mut(&tab_id) {
                        notice.dismissed = true;
                    }
                }),
            }
            sessions.focus(live);
        })
    };
    let agy_read_only = notice.agy && session.is_agy_read_only(&notice.id);
    Some(banner_inset(bar_naming(
        notice,
        off,
        other.as_ref(),
        agy_read_only,
        &on,
    )))
}

/// Where the answers of the presses come from.
pub(crate) type Answers = Sender<Told>;

#[cfg(test)]
#[path = "resume_notice_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "agy_notice_tests.rs"]
mod agy_tests;
