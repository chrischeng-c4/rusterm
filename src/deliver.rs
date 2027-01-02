//! Types a message into a tab, next to a draft of the user and never into it.
//! The rules are in `docs/message-and-draft.md`.

use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::caller::Outcome;
use crate::control::Call;
use crate::input;
use crate::input_box::{self, Content, InputBox};
use crate::last_keys::{Drawn, LastKeys};
use crate::terminal::{Prompt, State};
use crate::transport::{Now, SessionTransport, Steps};
use crate::Program;
use agent::{Agent, AGENTS};

const CTRL_S: &[u8] = b"\x13";
const ENTER: &[u8] = b"\r";
const BACKSPACE: u8 = 0x7f;
/// Without a key and without a change for this long, the box is as it looks.
const QUIET: Duration = Duration::from_millis(150);
/// How long a key may take until the screen shows what it did.
const SHOWS: Duration = Duration::from_millis(1500);
/// The same for the draft that comes back.
const COMES_BACK: Duration = Duration::from_secs(1);
/// What a look says is too old to type by it when the answer took longer.
const FRESH: Duration = Duration::from_millis(200);
const LOOK_AGAIN: Duration = Duration::from_millis(30);
/// What the user typed last can look like the message, for example as a mark
/// with the same number of lines. Then the message comes [`QUIET`] later at
/// the least, so this is longer.
const BEFORE_ENTER: Duration = Duration::from_millis(200);
/// No try starts later. The sender has 15 s in all.
const WAITS: Duration = Duration::from_secs(5);
const NEXT_TRY: Duration = Duration::from_millis(250);
/// A Claude Code whose box is there for so long after a text goes on.
const STAYS: Duration = Duration::from_secs(2);

/// The tab, for the one who types into it.
/// A write that was on its way when the tab was closed: nobody waits for its
/// answer, and it can still arrive.
#[derive(Debug)]
struct OnItsWay;

impl std::fmt::Display for OnItsWay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the tab was closed while the write was on its way")
    }
}

impl std::error::Error for OnItsWay {}

/// The error of such a write. A plain `Interrupted` is one that never left.
pub(crate) fn on_its_way() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, OnItsWay)
}

fn may_arrive(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<OnItsWay>())
}

/// A write that can submit what it types. Once it is out, nobody can say that
/// nothing was sent.
fn write_to_submit(tab: &mut dyn Tab, bytes: &[u8], course: &mut Course) -> io::Result<()> {
    tab.write(bytes)
        .inspect_err(|error| course.entered |= may_arrive(error))
}

pub(crate) trait Tab {
    fn look(&mut self) -> io::Result<Now>;
    /// One write of its own.
    fn write(&mut self, bytes: &[u8]) -> io::Result<()>;
    /// An error when the tab was closed.
    fn pause(&mut self, pause: Duration) -> io::Result<()>;
    fn now(&self) -> Instant;
    /// The keys that went through this window did not end with Enter.
    fn half_written(&self) -> bool;
    /// What was typed last, as far as it is known here.
    fn last_keys(&self) -> LastKeys {
        LastKeys::default()
    }
    /// All of it is in the box, or it is done with.
    fn keys_are_drawn(&mut self) {}
    /// The shell shows an empty prompt, so the reported program has ended.
    fn at_prompt(&mut self) -> bool;
    fn to_bottom(&mut self);
    /// The agents that are typed into by the shared way.
    fn agents(&self) -> &'static [Agent] {
        AGENTS
    }
    /// The one of them that runs in front of the terminal.
    fn in_front(&mut self) -> Option<&'static Agent> {
        None
    }
    /// The one of [`Self::in_front`] is below a wrapper such as `node`.
    fn wrapped(&mut self) -> bool {
        false
    }
    /// The job in front, as a report names its sender.
    fn front_job(&mut self) -> Option<u32> {
        None
    }
    /// Classification of the foreground process (shell, agent, other, unknown).
    fn front(&mut self) -> agent::Front {
        agent::Front::Unknown
    }
    /// Identity `(pid, start_ns)` of the foreground process of the tab's shell.
    fn recipient_proc(&mut self) -> Option<ProcIdentity> {
        None
    }
    /// Identity `(pid, start_ns)` of the tab's shell process itself.
    fn shell_proc(&mut self) -> Option<ProcIdentity> {
        None
    }
    /// Verifies that `expected` is still alive with the same start time and in
    /// front of this tab's shell.
    fn check_proc(&mut self, _expected: ProcIdentity) -> ProcCheck {
        ProcCheck::Same
    }
    /// Verifies that the tab's shell process `expected` is still alive and in front.
    fn check_shell_proc(&mut self, _expected: ProcIdentity) -> ProcCheck {
        ProcCheck::Same
    }
}

/// Fixed OS identity `(pid, start_ns)` of a recipient process for one delivery try.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProcIdentity {
    pub(crate) pid: u32,
    pub(crate) start_ns: u64,
}

/// Result of verifying a fixed [`ProcIdentity`] against the live process table.
/// Unreadable processes and stopped/obscured live recipients return `Wait`, never `Ended`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProcCheck {
    Same,
    Ended,
    Wait,
}

/// Fixed recipient chosen at the first look of one delivery try.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Recipient {
    Agent {
        program: Program,
        proc: Option<ProcIdentity>,
    },
    Shell {
        shell: Option<ProcIdentity>,
        at_shell: bool,
    },
}

/// Which of the two last looks [`final_look`] is checking.
/// Leave this as the single place where an atomic daemon check-and-write could sit later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LastLook {
    BeforeFirstByte {
        expected_writes: u64,
        from_queue: bool,
    },
    BeforeEnter {
        expected_writes: u64,
    },
}

/// Single last-look check shared by both last looks, every program, and both
/// transports. Nothing but the write follows it (no lock and no wait).
pub(super) fn final_look(
    tab: &mut dyn Tab,
    message: &Message,
    now: &Now,
    recipient: Recipient,
    phase: LastLook,
    course: &mut Course,
) -> Result<(), Why> {
    if now.exit.is_some() {
        course.terminal_ended = true;
        return Err(if course.typed {
            Why::EndedTyped
        } else {
            Why::Ended
        });
    }
    match phase {
        LastLook::BeforeFirstByte {
            expected_writes,
            from_queue,
        } => {
            if course.is_untouched() && message.call.is_gone() {
                return Err(Why::Gone);
            }
            if now.typed != expected_writes {
                return Err(if course.blanks {
                    Why::OtherFirst
                } else {
                    Why::Typing
                });
            }
            match recipient {
                Recipient::Agent {
                    proc: Some(expected),
                    ..
                } => match tab.check_proc(expected) {
                    ProcCheck::Same => {}
                    ProcCheck::Ended => return Err(Why::Ended),
                    ProcCheck::Wait => return Err(Why::Slow),
                },
                Recipient::Shell {
                    shell: Some(expected),
                    at_shell: true,
                } => match tab.check_shell_proc(expected) {
                    ProcCheck::Same => {}
                    ProcCheck::Ended => return Err(Why::Ended),
                    ProcCheck::Wait => return Err(Why::Slow),
                },
                _ => {}
            }
            if from_queue {
                if let Some(why) = message.guard.may_write(now) {
                    if now.exit.is_some() {
                        course.terminal_ended = true;
                    }
                    return Err(why);
                }
            }
        }
        LastLook::BeforeEnter { expected_writes } => {
            if now.typed != expected_writes {
                return Err(Why::TypedBehind);
            }
            match recipient {
                Recipient::Agent {
                    proc: Some(expected),
                    ..
                } => match tab.check_proc(expected) {
                    ProcCheck::Same => {}
                    ProcCheck::Ended => return Err(Why::EndedTyped),
                    ProcCheck::Wait => return Err(Why::NotReady),
                },
                Recipient::Shell {
                    shell: Some(expected),
                    at_shell: true,
                } => match tab.check_shell_proc(expected) {
                    ProcCheck::Same => {}
                    ProcCheck::Ended => return Err(Why::EndedTyped),
                    ProcCheck::Wait => return Err(Why::NotReady),
                },
                _ => {}
            }
        }
    }
    Ok(())
}

/// One delivery attempt's fixed recipient, background-handover proof, and
/// pre-Enter timestamp (#567). Every rule of the delivery is decided here.
pub(crate) struct Handover {
    session_id: u64,
    program: Program,
    expected: Option<crate::turn_over::Confirmed>,
    turn_over_dir: Option<std::path::PathBuf>,
    sessions_dir: Option<std::path::PathBuf>,
    shell_pid: Option<u32>,
    marks: crate::turn_over::TurnMarks,
    enter_sent_ns: std::sync::atomic::AtomicU64,
    empty_only_flag: bool,
    queued: bool,
    #[cfg(test)]
    test_check: Option<BeforeSend>,
    #[cfg(test)]
    proc_env: Option<Arc<dyn crate::turn_over::ProcEnv + Send + Sync>>,
    #[cfg(test)]
    proc_env_fn:
        Option<Arc<dyn Fn() -> Arc<dyn crate::turn_over::ProcEnv + Send + Sync> + Send + Sync>>,
}

impl Handover {
    /// Normal (idle/done) delivery from the queue: keeps existing
    /// scroll/stash/draft rules, still re-checks that the tab is at rest right
    /// before typing, and tracks `enter_sent_ns` and `marks` (Rules 3 and 4).
    pub(crate) fn new_normal(marks: crate::turn_over::TurnMarks) -> Arc<Self> {
        Arc::new(Self {
            session_id: 0,
            program: Program::Shell,
            expected: None,
            turn_over_dir: None,
            sessions_dir: None,
            shell_pid: None,
            marks,
            enter_sent_ns: std::sync::atomic::AtomicU64::new(0),
            empty_only_flag: false,
            queued: true,
            #[cfg(test)]
            test_check: None,
            #[cfg(test)]
            proc_env: None,
            #[cfg(test)]
            proc_env_fn: None,
        })
    }

    /// Background-work handover while `Working`: enforces empty-only, fixed
    /// recipient (from `expected`), and full turn-over re-evaluation before the
    /// first byte.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_background(
        session_id: u64,
        program: Program,
        expected: crate::turn_over::Confirmed,
        turn_over_dir: Option<std::path::PathBuf>,
        sessions_dir: Option<std::path::PathBuf>,
        shell_pid: Option<u32>,
        marks: crate::turn_over::TurnMarks,
    ) -> Arc<Self> {
        Arc::new(Self {
            session_id,
            program,
            expected: Some(expected),
            turn_over_dir,
            sessions_dir,
            shell_pid,
            marks,
            enter_sent_ns: std::sync::atomic::AtomicU64::new(0),
            empty_only_flag: true,
            queued: true,
            #[cfg(test)]
            test_check: None,
            #[cfg(test)]
            proc_env: None,
            #[cfg(test)]
            proc_env_fn: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_proc_env(
        mut self,
        proc_env: Arc<dyn crate::turn_over::ProcEnv + Send + Sync>,
    ) -> Self {
        self.proc_env = Some(proc_env);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_proc_env_fn(
        mut self,
        proc_env_fn: Arc<
            dyn Fn() -> Arc<dyn crate::turn_over::ProcEnv + Send + Sync> + Send + Sync,
        >,
    ) -> Self {
        self.proc_env_fn = Some(proc_env_fn);
        self
    }

    pub(crate) fn empty_only(&self) -> bool {
        self.empty_only_flag
    }

    pub(crate) fn is_background(&self) -> bool {
        self.expected.is_some() || self.empty_only_flag
    }

    pub(crate) fn is_queued(&self) -> bool {
        self.queued
    }

    /// Rule 3: records the timestamp immediately before Enter is handed over,
    /// never when the reply returns later.
    pub(crate) fn note_before_enter(&self) {
        let t = crate::turn_over::now_ns();
        self.enter_sent_ns
            .fetch_max(t, std::sync::atomic::Ordering::AcqRel);
        self.marks.note_enter(t);
    }

    /// Timestamp recorded before Enter was handed over (`0` if not yet sent).
    pub(crate) fn enter_sent_ns(&self) -> u64 {
        self.enter_sent_ns
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Rule 5: single decision point checked before any blank or paste byte.
    /// For a background handover, verifies that the proof's exact process
    /// (`over.pid` with `start_ns`) is still the foreground job in **every**
    /// state (including `Idle` and `Done`).
    pub(crate) fn may_write(&self, now: &Now) -> Option<Why> {
        if now.exit.is_some() {
            return Some(Why::Ended);
        }
        #[cfg(test)]
        if let Some(check) = &self.test_check {
            return check(now);
        }
        let Some(expected) = &self.expected else {
            if !self.queued {
                return None;
            }
            return match now.status.as_ref().map(|s| s.state) {
                Some(State::Blocked) => Some(Why::Question),
                Some(State::Working | State::Error) => Some(Why::Working),
                Some(State::Idle | State::Done) | None => None,
            };
        };
        #[cfg(test)]
        let stub_env = self
            .proc_env_fn
            .as_ref()
            .map(|f| f())
            .or_else(|| self.proc_env.clone());
        let live_env;
        let env: &dyn crate::turn_over::ProcEnv = {
            #[cfg(test)]
            if let Some(stub) = stub_env.as_deref() {
                stub
            } else {
                live_env = crate::turn_over::LiveProcEnv::snapshot(
                    self.shell_pid,
                    self.sessions_dir.clone(),
                );
                &live_env
            }
            #[cfg(not(test))]
            {
                live_env = crate::turn_over::LiveProcEnv::snapshot(
                    self.shell_pid,
                    self.sessions_dir.clone(),
                );
                &live_env
            }
        };
        // Rule 2: the proof IS the recipient. Check it in every state
        // (including Idle and Done); mismatch or unreadable -> Why::Working.
        if !expected.matches_running_process(self.shell_pid, env) {
            return Some(Why::Working);
        }
        let Some(status) = now.status.as_ref() else {
            return Some(Why::Working);
        };
        match status.state {
            State::Blocked => Some(Why::Question),
            State::Error => Some(Why::Working),
            State::Working => {
                let Some(dir) = self.turn_over_dir.as_deref() else {
                    return Some(Why::Working);
                };
                let again = crate::turn_over::evaluate(
                    dir,
                    self.session_id,
                    self.program,
                    status,
                    &self.marks,
                    &now.screen,
                    env,
                    crate::turn_over::now_ns(),
                );
                (again.as_ref() != Some(expected)).then_some(Why::Working)
            }
            State::Idle | State::Done => None,
        }
    }
}

/// Optional [`Handover`] carried with a queued delivery (`None` for direct
/// non-queued sends such as `tab send`).
#[derive(Clone, Default)]
pub(crate) struct TurnGuard {
    /// Wait instead of scrolling to bottom, pressing Ctrl+S, or typing beside
    /// a stashed draft.
    pub(crate) empty_only: bool,
    /// Called inside the input queue right before typing, with fresh `Now`.
    /// Returning `Some(why)` aborts without typing.
    pub(crate) before_send: Option<BeforeSend>,
    /// Single delivery object when created by `msg_queue` (#567).
    pub(crate) handover: Option<Arc<Handover>>,
}

impl TurnGuard {
    pub(crate) fn from_handover(handover: Arc<Handover>) -> Self {
        let empty_only = handover.empty_only();
        Self {
            empty_only,
            before_send: None,
            handover: Some(handover),
        }
    }

    pub(crate) fn empty_only(&self) -> bool {
        self.handover
            .as_ref()
            .map_or(self.empty_only, |h| h.empty_only())
    }

    pub(crate) fn is_background(&self) -> bool {
        self.handover
            .as_ref()
            .map_or(self.empty_only || self.before_send.is_some(), |h| {
                h.is_background()
            })
    }

    pub(crate) fn has_check(&self) -> bool {
        self.handover.as_ref().is_some_and(|h| h.is_queued()) || self.before_send.is_some()
    }

    pub(crate) fn may_write(&self, now: &Now) -> Option<Why> {
        if let Some(h) = &self.handover {
            return h.may_write(now);
        }
        if let Some(check) = &self.before_send {
            return check(now);
        }
        None
    }

    pub(crate) fn note_before_enter(&self) {
        if let Some(h) = &self.handover {
            h.note_before_enter();
        }
    }
}

pub(crate) type BeforeSend = Arc<dyn Fn(&Now) -> Option<Why> + Send + Sync>;

impl std::fmt::Debug for TurnGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnGuard")
            .field("empty_only", &self.empty_only())
            .field("has_check", &self.has_check())
            .field("handover", &self.handover.is_some())
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct Message {
    pub text: String,
    /// The sender wants a bracketed paste in any program.
    pub paste: bool,
    /// It has begun with the first key that is typed for it.
    pub(crate) call: Call,
    /// When it came. Letters of the user before that can still be on their way.
    pub(crate) came: Instant,
    pub(crate) whom: For,
    /// Each tab has its own. Clones share it, so it lasts for all tries.
    pub(crate) met: Met,
    /// Background-handover guard (#567); unset for normal delivery.
    pub(crate) guard: TurnGuard,
}

/// The program that a message has met first: a Claude Code, or an agent that
/// waits for the user. The message is for no other one.
pub(crate) type Met = Arc<OnceLock<String>>;

/// Remembers the program of this look for the message, if it is the first.
pub(crate) fn meet(met: &Met, now: &Now) {
    let app = now.status.as_ref().and_then(|status| status.app.clone());
    let there = || asks(now) || (now.is_claude_code() && input_box::read(&now.screen).is_some());
    if let Some(app) = app.filter(|_| now.exit.is_none() && there()) {
        let _ = met.set(app);
    }
}

/// The same for a Claude Code whose box is out of view, for example below a
/// page. At a prompt the report is an old one.
fn meet_any(tab: &mut dyn Tab, message: &Message, now: &Now) {
    meet(&message.met, now);
    let unknown = message.met.get().is_none();
    if unknown && now.exit.is_none() && now.is_claude_code() && !tab.at_prompt() {
        remember(message, now);
    }
}

fn remember(message: &Message, now: &Now) {
    let app = now.status.as_ref().and_then(|status| status.app.clone());
    let _ = message.met.set(app.unwrap_or_default());
}

/// Which program a message may reach.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum For {
    /// Also a shell.
    #[default]
    Anyone,
    /// Nothing is typed unless Claude Code runs in the tab.
    Claude,
    /// The same, and the text is typed as keys, with Enter or without.
    ClaudeKeys { enter: bool },
    /// Nothing is typed unless the named reporting agent (`deliver_agent`) runs.
    Agent(Program),
    /// The same, and the text is typed as keys, with Enter or without.
    AgentKeys { program: Program, enter: bool },
}

impl For {
    /// The non-Claude reporting agent this message is restricted to, if any.
    pub(crate) fn agent(self) -> Option<Program> {
        match self {
            Self::Agent(program) | Self::AgentKeys { program, .. } => Some(program),
            Self::Anyone | Self::Claude | Self::ClaudeKeys { .. } => None,
        }
    }

    /// Whether this message may be delivered to the given reporting agent.
    pub(crate) fn allows_agent(self, program: Program) -> bool {
        self == Self::Anyone || self == Self::Agent(program)
    }

    /// Whether this message may be delivered to Claude Code.
    pub(crate) fn allows_claude(self) -> bool {
        matches!(self, Self::Anyone | Self::Claude | Self::ClaudeKeys { .. })
    }
}

/// Inputs sampled once before a message waits for the tab's input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TabContext {
    /// True when the shell itself is in front or its prompt is ready.
    pub(crate) at_shell: bool,
    /// Agent named by the live report (`live.status()`), if any.
    pub(crate) reported_agent: Option<Program>,
    /// True when a Claude Code session file belongs to the tab.
    pub(crate) has_claude_session: bool,
    /// Agent recorded on the tab (`tab.program`), if not `Program::Shell`.
    pub(crate) recorded_agent: Option<Program>,
}

/// Maps a [`Program`] to its strict [`For`] recipient target.
pub(crate) fn for_agent(program: Program) -> For {
    match program {
        Program::Claude => For::Claude,
        Program::Agy => For::Agent(Program::Agy),
        Program::Codex => For::Agent(Program::Codex),
        Program::Shell => For::Anyone,
    }
}

/// Decides once per message which program kind it may reach. First match wins.
pub(crate) fn recipient_for(ctx: TabContext) -> For {
    if ctx.at_shell {
        return For::Anyone;
    }
    if let Some(program) = ctx.reported_agent {
        return for_agent(program);
    }
    if ctx.has_claude_session {
        return For::Claude;
    }
    if let Some(program) = ctx.recorded_agent {
        return for_agent(program);
    }
    For::Anyone
}

/// Forward-only delivery state carried by every [`Answer::Not`] result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Only looks so far; nothing of ours was typed.
    Untouched,
    /// `Ctrl+S` or blank/Backspace probe started; no text of the message was typed.
    /// `clean` is `true` only when a later look proved no blank and no stashed draft remain.
    Prepared { clean: bool },
    /// First byte of the message text was handed over; no Enter was pressed by us.
    InBox,
    /// Enter (or a submitting write) was handed over.
    Entered,
}

/// What became of a draft in the box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Draft {
    None,
    Restored,
    Stashed,
    /// Something covers the box.
    Unknown,
}

/// Why a message was not sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    Question,
    TwoDrafts,
    ShellMode,
    NoBox,
    HalfWritten,
    /// Nobody can see whether another draft is stashed.
    Menu,
    /// The box was not the same for a short time.
    Typing,
    /// The user typed a text that the box does not show.
    NotDrawn,
    Full,
    NoText,
    NoStash,
    /// It has a box, but does not take what is typed.
    TakesNothing,
    /// The same, and the box may have a blank.
    KeepsBlank,
    /// The looks take too long, see [`FRESH`].
    Slow,
    /// The same as below, before the text was typed.
    QuestionFirst,
    OtherFirst,
    LostFirst,
    /// Several lines go into an empty box only.
    HasDraft,
    /// The box of `agy` has a text, which cannot be put aside.
    DraftThere,
    NotShown,
    /// Nobody can see what became of the text.
    NotRead,
    /// The text is in the box, but the last look was not good enough for Enter.
    NotReady,
    QuestionCame,
    /// The same in `agy`, whose box keeps the text behind the question.
    QuestionBehind,
    /// The box is in shell mode behind the paste.
    ShellBehind,
    /// A menu is open behind the paste.
    MenuBehind,
    /// The agent runs, and nothing tells yet what it shows.
    NotReported(Program),
    /// The report names the agent in front, and an older `rustermd` does not
    /// say whether it is of this run.
    UnknownJob,
    /// A command of the agent with more lines, which it would lose.
    CommandLines,
    OtherInput,
    /// The same behind the message, so an Enter there has sent it.
    TypedBehind,
    StillThere,
    Ended,
    /// The same, after the text was typed and before its Enter.
    EndedTyped,
    /// The same, when only a blank was typed or blanks were removed.
    EndedBlank,
    Gone,
    NoAnswer,
    /// The tab is scrolled up (background handover waits instead of scrolling).
    ScrolledUp,
    /// The agent is working and background-handover confirmation no longer holds.
    Working,
    /// The connection was lost after something was typed.
    Unknown,
}

impl Why {
    /// It can be over soon without the sender, so it is tried again.
    pub(crate) fn passes(self) -> bool {
        matches!(
            self,
            Self::Question
                | Self::TwoDrafts
                | Self::ShellMode
                | Self::NoBox
                | Self::Menu
                | Self::Typing
                | Self::NotDrawn
                | Self::HalfWritten
                | Self::Full
                | Self::HasDraft
                | Self::DraftThere
                | Self::NotReported(_)
                | Self::UnknownJob
                | Self::Slow
                | Self::ScrolledUp
                | Self::Working
        )
    }

    /// What the box shows in front of the user, for `deliver_agent.rs`.
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::Question => "the program waits for an answer of the user",
            Self::TwoDrafts => "the input box has a draft, and another one is stashed",
            Self::ShellMode => "the input box is in shell mode",
            Self::NoBox => "the input box cannot be read",
            Self::HalfWritten => {
                "a line may be half written in this program; Enter or Ctrl+C there ends it"
            }
            Self::Menu => "a menu is open at the input box, so a stashed draft would not be seen",
            Self::Typing => "the input box changes all the time",
            Self::NotDrawn => {
                "what the user typed last is not to be seen in the input box yet; \
                wait 10 s and send it again; several lines without Enter, and a box \
                with only blanks, can need 60 s"
            }
            Self::Full => "too much input waits for this tab",
            Self::NoText => "the message has no text that can be pasted; send keys with --no-enter",
            Self::QuestionCame => {
                "a question came up while the message was typed, so Enter was not pressed"
            }
            Self::Unknown => {
                "the connection was lost while the message was typed; it may have been sent"
            }
            Self::QuestionBehind => {
                "a question came up while the message was typed, so Enter was not pressed; \
                 the message can still be in the input box"
            }
            Self::ShellBehind => {
                "the input box is in shell mode, so Enter was not pressed; \
                 the message can still be in the input box"
            }
            Self::MenuBehind => {
                "a menu is open at the input box, so Enter was not pressed; \
                 the message can still be in the input box"
            }
            Self::UnknownJob => concat!(
                "this ",
                crate::names::daemon!(),
                " cannot tell whether the report belongs to the running codex, \
                 so nothing was typed; press Enter in the tab once, with an empty box"
            ),
            Self::CommandLines => {
                "a message that starts with / is a command of codex, and its other lines \
                 would be lost, so nothing was typed"
            }
            Self::NotReported(Program::Codex) => {
                "codex has not reported its state yet, so nothing was typed"
            }
            Self::NotReported(_) => "agy has not reported its state yet, so nothing was typed",
            Self::NoStash => "Ctrl+S did not put the draft aside",
            Self::TakesNothing => {
                "the input box did not react to a key as it should, so the message was not typed"
            }
            Self::KeepsBlank => {
                "the input box did not react to a key as it should, so the message was not typed; \
                 a blank may be in the input box"
            }
            Self::LostFirst => concat!(
                crate::names::daemon!(),
                " did not answer, so the message was not typed; a blank may be in the input box"
            ),
            Self::Slow => concat!(
                crate::names::daemon!(),
                " answers too slowly, so the message was not typed"
            ),
            Self::QuestionFirst => {
                "a question came up, so the message was not typed; a blank may be in the input box"
            }
            Self::OtherFirst => {
                "something else typed into the tab, so the message was not typed; \
                 a blank may be in the input box"
            }
            Self::NotReady => {
                "the message is in the input box, but the program did not show that it still takes \
                 input, so Enter was not pressed"
            }
            Self::HasDraft => "the input box has a draft, so several lines were not typed",
            Self::DraftThere => "the input box has a draft, so the message was not typed",
            Self::NotRead => {
                "the input box could not be read after the message was typed, so Enter was not \
                 pressed; the message may have arrived"
            }
            Self::NotShown => {
                "the input box does not hold exactly the message, so Enter was not pressed; \
                 the message can still be in the input box"
            }
            Self::OtherInput => "something else typed into the tab, so Enter was not pressed",
            Self::TypedBehind => {
                "something else typed into the tab behind the message, so Enter was not pressed; \
                 the message may have been sent with that"
            }
            Self::StillThere => "the message is still in the input box after Enter",
            Self::ScrolledUp => "the tab is scrolled up",
            Self::Working => "the agent is working",
            Self::Ended => "the program has ended, or the tab was closed",
            Self::EndedTyped => {
                "the program has ended, or the tab was closed, so Enter was not pressed; \
                 the message can still be in the input box"
            }
            Self::EndedBlank => {
                "the program has ended, or the tab was closed, so the message was not typed; \
                 a blank may be in the input box"
            }
            Self::Gone => "the sender did not wait",
            Self::NoAnswer => concat!(
                crate::names::daemon!(),
                " did not answer, so the message was not typed"
            ),
        }
    }

    /// States in which this reason may end a delivery attempt according to the
    /// delivery state machine table. Exhaustive match so a new `Why` fails to
    /// compile until it is placed in the table.
    #[cfg(test)]
    pub(crate) fn allowed_stages(self) -> &'static [Stage] {
        use Stage::{Entered, InBox, Prepared, Untouched};
        const UNTOUCHED_ONLY: &[Stage] = &[Untouched];
        const UNTOUCHED_OR_CLEAN: &[Stage] = &[Untouched, Prepared { clean: true }];
        const DIRTY_PREPARED: &[Stage] = &[Prepared { clean: false }];
        const IN_BOX: &[Stage] = &[InBox];
        const ENTERED: &[Stage] = &[Entered];
        match self {
            Self::Question => &[
                Untouched,
                Prepared { clean: true },
                Prepared { clean: false },
            ],
            Self::TwoDrafts
            | Self::ShellMode
            | Self::NoBox
            | Self::HalfWritten
            | Self::Menu
            | Self::Typing
            | Self::NotDrawn
            | Self::Full
            | Self::NoText
            | Self::HasDraft
            | Self::DraftThere
            | Self::NotReported(_)
            | Self::UnknownJob
            | Self::CommandLines
            | Self::ScrolledUp
            | Self::Gone => UNTOUCHED_ONLY,
            Self::Working => UNTOUCHED_OR_CLEAN,
            Self::NoStash
            | Self::TakesNothing
            | Self::KeepsBlank
            | Self::LostFirst
            | Self::QuestionFirst
            | Self::OtherFirst
            | Self::OtherInput
            | Self::EndedBlank => DIRTY_PREPARED,
            Self::Slow => &[
                Untouched,
                Prepared { clean: true },
                Prepared { clean: false },
            ],
            Self::NoAnswer => &[Untouched, Prepared { clean: false }],
            Self::NotShown
            | Self::NotRead
            | Self::NotReady
            | Self::QuestionCame
            | Self::QuestionBehind
            | Self::ShellBehind
            | Self::MenuBehind
            | Self::TypedBehind
            | Self::EndedTyped => IN_BOX,
            Self::StillThere => ENTERED,
            Self::Ended => &[Untouched, Prepared { clean: false }, InBox],
            Self::Unknown => &[InBox, Entered],
        }
    }

    /// Obstacle-only wording for a message that stays `queued` and will be
    /// retried automatically: never asks the sender to send again and never
    /// mentions a stashed draft for an open menu (which Codex and `agy` do not
    /// have). Non-queued refusals (`tab send`) keep [`Self::text`].
    pub(crate) fn queued_text(self) -> &'static str {
        match self {
            Self::HalfWritten => "a line may be half written in this program",
            Self::Menu => "a menu is open at the input box",
            Self::NotDrawn => "what the user typed last is not to be seen in the input box yet",
            Self::HasDraft | Self::DraftThere => "the input box has a draft",
            Self::Slow => concat!(crate::names::daemon!(), " answers too slowly"),
            Self::QuestionFirst => "a question came up",
            Self::OtherFirst => "something else typed into the tab",
            other => other.text(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Sent(Draft),
    /// `stage`: how far the attempt progressed.
    /// `stashed`: the draft of the user was put aside, or may have been.
    Not {
        stage: Stage,
        why: Why,
        stashed: bool,
    },
}

impl Answer {
    /// How far this delivery attempt progressed.
    pub(crate) fn stage(self) -> Stage {
        match self {
            Self::Sent(_) => Stage::Entered,
            Self::Not { stage, .. } => stage,
        }
    }

    /// Whether another try can be better. Only `Untouched` and a clean
    /// `Prepared` look may be retried, and never after a draft was stashed.
    pub(crate) fn passes(self) -> bool {
        matches!(
            self,
            Self::Not {
                stage: Stage::Untouched | Stage::Prepared { clean: true },
                why,
                stashed: false,
            } if why.passes()
        )
    }

    /// Why it was not sent, for the sender.
    pub(crate) fn reason(self) -> Option<String> {
        let Self::Not { why, stashed, .. } = self else {
            return None;
        };
        let stashed = match (stashed, why) {
            (false, _) => "",
            (true, Why::NoStash) => {
                ". If the draft of the user is stashed, Ctrl+S brings it back once the box is empty"
            }
            (true, _) => {
                ". The draft of the user is stashed; Ctrl+S brings it back once the box is empty"
            }
        };
        Some(format!("{}{stashed}", why.text()))
    }

    /// Obstacle-only waiting reason for a retryable queued message.
    pub(crate) fn queued_reason(self) -> Option<String> {
        let Self::Not {
            stage: Stage::Untouched | Stage::Prepared { clean: true },
            why,
            stashed: false,
        } = self
        else {
            return None;
        };
        Some(why.queued_text().to_owned())
    }

    /// The same, and whether it can have been sent all the same. Claude Code
    /// can take an Enter later than anybody looks, and also a text that is in
    /// its box.
    pub(crate) fn not_sent(self) -> Option<(String, Outcome)> {
        let Self::Not { stage, why, .. } = self else {
            return None;
        };
        let outcome = match (stage, why) {
            (Stage::Entered, _) => Outcome::Unknown,
            (Stage::InBox, Why::Unknown | Why::TypedBehind | Why::NotReady | Why::NotRead) => {
                Outcome::Unknown
            }
            _ => Outcome::NotDone,
        };
        Some((self.reason()?, outcome))
    }

    /// What became of the draft of the user.
    pub(crate) fn draft(self) -> Option<&'static str> {
        match self {
            Self::Sent(Draft::Restored) => Some("restored"),
            Self::Sent(Draft::Stashed) => Some("stashed"),
            Self::Sent(Draft::Unknown) => Some("unknown"),
            Self::Sent(Draft::None) | Self::Not { .. } => None,
        }
    }
}

/// Whether a line is half written after `bytes` of the user.
pub(crate) fn half_written_after(before: bool, bytes: &[u8]) -> bool {
    // ⌘V without a text is an empty paste.
    if matches!(bytes, b"" | b"\x1b[200~\x1b[201~") {
        return before;
    }
    // Enter and Ctrl+C, also as the Kitty keyboard protocol writes them.
    if matches!(bytes, b"\x03" | b"\x1b[13u" | b"\x1b[99;5u") {
        return false;
    }
    // Escape and Enter make a new line in the text.
    if bytes.ends_with(ENTER) && !bytes.ends_with(b"\x1b\r") {
        return false;
    }
    // Up, Down, Ctrl+P and Ctrl+N can bring back an older prompt.
    if matches!(
        bytes,
        b"\x1b[A"
            | b"\x1bOA"
            | b"\x1b[B"
            | b"\x1bOB"
            | b"\x10"
            | b"\x0e"
            | b"\x1b[112;5u"
            | b"\x1b[110;5u"
    ) {
        return true;
    }
    let paste = bytes.starts_with(b"\x1b[200~");
    // Reports of the mouse and the focus, Escape, other arrows, page keys.
    let other = bytes[0] == 0x1b && !paste;
    let control = matches!(bytes, [0..=8 | 11..=31 | 127]);
    before || !(other || control)
}

/// The writes for a program without a box that can be read.
pub(crate) fn steps(text: &str, paste: bool, enter: bool, now: &Now) -> Steps {
    let claude = now.is_claude_code();
    let long = text.contains('\n') || text.len() > 32;
    let bytes = if paste || (claude && now.screen.bracketed_paste && long) {
        input::paste(text, true)
    } else {
        text.as_bytes().to_vec()
    };
    let pause = match bytes.len() {
        257.. => Duration::from_millis(80),
        33.. => Duration::from_millis(50),
        _ if claude || paste => Duration::from_millis(50),
        _ => Duration::ZERO,
    };
    let mut steps = vec![(Duration::ZERO, bytes)];
    if enter {
        steps.push((pause, ENTER.to_vec()));
    }
    steps
}

/// Tries until the message is sent, or until it is clear that it will not be.
/// It waits, so the thread that draws does not call it.
pub(crate) fn deliver(to: &dyn SessionTransport, message: &Message) -> Answer {
    deliver_until(to, message, Instant::now())
}

/// The same, until `end` when that is later.
pub(crate) fn deliver_until(to: &dyn SessionTransport, message: &Message, end: Instant) -> Answer {
    let end = end.max(Instant::now() + WAITS);
    loop {
        let answer = to.deliver(message.clone());
        if answer.passes() && Instant::now() < end {
            std::thread::sleep(NEXT_TRY);
            continue;
        }
        if matches!(answer, Answer::Sent(_)) {
            to.acknowledge_status();
        }
        return answer;
    }
}

/// Outcome of a strict-deadline delivery attempt that can stop early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeliverOr {
    /// `deliver` ran and returned this answer.
    Answer(Answer),
    /// Stopped before attempting delivery because `should_stop` returned `true`.
    Stopped,
}

/// Like [`deliver_until`], except it obeys `end` strictly (never extends it to
/// [`WAITS`]) and calls `should_stop` before every attempt, including the
/// first. Existing callers keep using [`deliver`] and [`deliver_until`].
pub(crate) fn deliver_until_if(
    to: &dyn SessionTransport,
    message: &Message,
    end: Instant,
    mut should_stop: impl FnMut() -> bool,
) -> DeliverOr {
    loop {
        if should_stop() {
            return DeliverOr::Stopped;
        }
        let answer = to.deliver(message.clone());
        if matches!(answer, Answer::Sent(_)) {
            to.acknowledge_status();
            return DeliverOr::Answer(answer);
        }
        if !answer.passes() {
            return DeliverOr::Answer(answer);
        }
        let now = Instant::now();
        if now >= end {
            return DeliverOr::Answer(answer);
        }
        let wait = NEXT_TRY.min(end.saturating_duration_since(now));
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
    }
}

/// Waits until it is clear that the expected agent has outlived the text
/// before: while it shuts down, its box and its report can stay for a moment.
/// It works since that text, which `worked` says it did not before; or its box
/// and its report stay for [`STAYS`]. After `until` it does not wait for a box
/// that is gone.
pub(crate) fn outlived(
    tab: &mut dyn Tab,
    whom: For,
    worked: bool,
    until: Instant,
) -> Result<(), Why> {
    let expected = whom.agent();
    let end = until.max(tab.now() + 2 * STAYS);
    let mut since = None;
    loop {
        let now = tab.look().map_err(|error| match error.kind() {
            io::ErrorKind::Interrupted | io::ErrorKind::BrokenPipe => Why::Ended,
            _ => Why::NoAnswer,
        })?;
        let there = match expected {
            None => {
                if now.exit.is_some() || !now.is_claude_code() || tab.at_prompt() {
                    return Err(Why::Ended);
                }
                now.screen.bracketed_paste && input_box::read(&now.screen).is_some()
            }
            Some(program) => {
                let Some(agent) =
                    agent::of(tab.agents(), &now).filter(|agent| agent.program == program)
                else {
                    return Err(Why::Ended);
                };
                if !agent::same_front_agent(agent, tab, &now, whom != For::Anyone) {
                    return Err(Why::Ended);
                }
                agent::has_box(agent, &now)
            }
        };
        if there && !asks(&now) {
            let since = *since.get_or_insert(tab.now());
            if (works(&now) && !worked) || tab.now() - since >= STAYS {
                return Ok(());
            }
        } else if tab.now() >= end {
            return Err(if asks(&now) {
                Why::Question
            } else {
                Why::NoBox
            });
        } else {
            since = None;
            // The box is below what the user looks at.
            if now.screen.scroll_offset > 0 && !asks(&now) {
                tab.to_bottom();
            }
        }
        tab.pause(NEXT_TRY).map_err(|_| Why::Ended)?;
    }
}

fn works(now: &Now) -> bool {
    let status = now.status.as_ref();
    status.is_some_and(|status| status.state == State::Working)
}

/// Says for the next text whether Claude Code is at work without this one. Only
/// the look that the Enter or the held keys are based on says it: in an older
/// one it may not have begun yet (#326).
fn note_work(message: &Message, now: &Now) {
    message.call.idle.store(!works(now), Ordering::Release);
}

/// Whether Claude Code was at work before the Enter of this message, or before
/// its keys. When neither was typed nobody knows, and it counts as working.
pub(crate) fn worked(message: &Call) -> bool {
    !message.idle.load(Ordering::Acquire)
}

/// How far a message is.
#[derive(Default)]
pub(super) struct Course {
    /// `Ctrl+S` was pressed for a draft.
    stashed: bool,
    /// Blanks were typed or removed, and nobody has seen the box empty since.
    blanks: bool,
    /// Blanks were probed and a later look proved the box empty again (clean).
    cleaned: bool,
    typed: bool,
    /// A write of the text has gone through.
    written: bool,
    entered: bool,
    /// True when the terminal itself was observed exited.
    terminal_ended: bool,
}

impl Course {
    fn is_untouched(&self) -> bool {
        !self.typed && !self.entered && !self.blanks && !self.stashed && !self.cleaned
    }

    fn stage(&self) -> Stage {
        if self.entered {
            Stage::Entered
        } else if self.typed {
            Stage::InBox
        } else if self.stashed || self.blanks {
            Stage::Prepared { clean: false }
        } else if self.cleaned {
            Stage::Prepared { clean: true }
        } else {
            Stage::Untouched
        }
    }
}

/// Tries once.
pub(crate) fn try_now(tab: &mut dyn Tab, message: &Message) -> Answer {
    let mut course = Course::default();
    let not = attempt(tab, message, &mut course).unwrap_or_else(|error| {
        if matches!(
            error.kind(),
            io::ErrorKind::Interrupted | io::ErrorKind::BrokenPipe
        ) || crate::window_transport::daemon_gone(&error)
        {
            course.terminal_ended = true;
        }
        // Events table: one failed look before anything is written waits again.
        // Only a closed tab or gone daemon ends the try.
        if course.is_untouched() && !course.terminal_ended {
            return Err(Why::Slow);
        }
        // The tab was closed, or there was no answer.
        Err(match (error.kind(), course.typed, course.entered) {
            (_, _, true) => Why::Unknown,
            (io::ErrorKind::Interrupted, _, false) if course.written => Why::EndedTyped,
            (io::ErrorKind::Interrupted, _, false) if course.blanks => Why::EndedBlank,
            (io::ErrorKind::Interrupted, _, false) => Why::Ended,
            (_, true, false) => Why::Unknown,
            (_, false, false) if course.blanks => Why::LostFirst,
            (_, false, false) => Why::NoAnswer,
        })
    });
    let stage = course.stage();
    // Row 1 (single place): for a background handover, every refusal before
    // the first byte returns to the queue to retry, except a terminal that has
    // exited, a text that can never be sent, or a withdrawn message.
    let not = not.map_err(|why| {
        let can_retry_stage = matches!(stage, Stage::Untouched | Stage::Prepared { clean: true });
        let keep_end = matches!(why, Why::NoText | Why::CommandLines | Why::Gone)
            || (why == Why::Ended && course.terminal_ended);
        let keep_reason = why.passes() && !matches!(why, Why::NotReported(_) | Why::UnknownJob);
        if can_retry_stage && message.guard.is_background() && !keep_end && !keep_reason {
            Why::Working
        } else {
            why
        }
    });
    not.map_or_else(
        |why| Answer::Not {
            stage,
            why,
            stashed: course.stashed,
        },
        Answer::Sent,
    )
}

/// The inner result says what became of the message, the outer one that the
/// tab did not answer.
fn attempt(
    tab: &mut dyn Tab,
    message: &Message,
    course: &mut Course,
) -> io::Result<Result<Draft, Why>> {
    if message.call.is_gone() {
        return Ok(Err(Why::Gone));
    }
    if let For::ClaudeKeys { enter } = message.whom {
        return keys(tab, message, enter, course);
    }
    if let For::AgentKeys { program, enter } = message.whom {
        let Some(agent) = tab.agents().iter().find(|agent| agent.program == program) else {
            return Ok(Err(Why::Ended));
        };
        return agent::keys(agent, tab, message, enter, course);
    }
    let mut now = tab.look()?;
    let mut missing = false;
    meet_any(tab, message, &now);
    if now.exit.is_some() {
        course.terminal_ended = true;
        return Ok(Err(Why::Ended));
    }
    // Check recipient compatibility on every attempt/retry before entering any
    // agent-specific path.
    if now.is_claude_code() && !message.whom.allows_claude() {
        return Ok(Err(Why::Ended));
    }
    if let Some(expected) = message.whom.agent() {
        if agent::of(tab.agents(), &now).is_some_and(|a| a.program != expected) {
            return Ok(Err(Why::Ended));
        }
    }
    if !matches!(message.whom, For::Anyone)
        && message.whom.agent().is_none()
        && agent::of(tab.agents(), &now).is_some()
    {
        return Ok(Err(Why::Ended));
    }
    let text = message.text.replace(['\x1b', '\x03'], "");
    if now.exit.is_none() && now.is_claude_code() {
        if text.trim().is_empty() {
            return Ok(Err(Why::NoText));
        }
        if !asks(&now) {
            if now.screen.scroll_offset > 0 {
                if message.guard.empty_only() {
                    return Ok(Err(Why::ScrolledUp));
                }
                tab.to_bottom();
            }
            match settled(tab, message)? {
                Ok(quiet) => (now, missing) = quiet,
                Err(why) => return Ok(Err(why)),
            }
        }
    }
    if now.exit.is_some() {
        course.terminal_ended = true;
        return Ok(Err(Why::Ended));
    }
    let first_proc = tab.recipient_proc();
    let claude_recipient = Recipient::Agent {
        program: Program::Claude,
        proc: first_proc,
    };
    // Before its report an agent can ask to trust a folder, and an Enter
    // allows. A report of another one can still be there. Keys alone go in as
    // told.
    let front = (!text.trim().is_empty()).then(|| tab.in_front()).flatten();
    if let Some(front) = front {
        // An earlier run can have left its report: of its reports, only a
        // result stays when it ends. An older `rustermd` does not say which job
        // sent one.
        let job = tab.front_job();
        let status = now.status.as_ref();
        // A `node` that reports itself is not the agent below it, such as
        // Claude Code with a `codex mcp-server`.
        let itself = status.is_some_and(|status| match status.job {
            Some(of) => job == Some(of) && !front.reports(&now),
            None => status.app.as_deref() == Some("claude-code"),
        });
        if !(itself && tab.wrapped()) {
            let other = status.and_then(|status| status.job);
            if !front.reports(&now) || other.is_some_and(|of| job.is_some_and(|job| job != of)) {
                return Ok(Err(Why::NotReported(front.program)));
            }
            // A worker that has just finished is the most common receiver, so
            // for `agy` such a result counts, as before.
            let result = status.is_some_and(|s| s.job.is_none() && s.state.is_a_result());
            if result && front.program == Program::Codex {
                return Ok(Err(Why::UnknownJob));
            }
        }
    }
    if now
        .status
        .as_ref()
        .is_none_or(|status| status.app.is_none())
    {
        return as_before(tab, message, &now, course);
    }
    if asks(&now) {
        return Ok(Err(question(tab, message)));
    }
    if !now.is_claude_code() {
        // At a prompt it is a shell, and the report an old one.
        if let Some(agent) = agent::of(tab.agents(), &now).filter(|_| !tab.at_prompt()) {
            return agent::attempt(agent, tab, message, &text, &now, course);
        }
        if tab.half_written() && !tab.at_prompt() {
            remember(message, &now);
            return Ok(Err(Why::HalfWritten));
        }
        return as_before(tab, message, &now, course);
    }
    if !message.whom.allows_claude() {
        return Ok(Err(Why::Ended));
    }
    let Some(found) = input_box::read(&now.screen).filter(|_| now.screen.bracketed_paste) else {
        if tab.at_prompt() {
            return as_before(tab, message, &now, course);
        }
        remember(message, &now);
        return Ok(Err(Why::NoBox));
    };
    let mut writes = now.typed;
    let blanks = blanks(&now, &found);
    match (&found.content, found.stashed) {
        (Content::Shell, _) => return Ok(Err(Why::ShellMode)),
        // The letters could be there by then, and a Backspace would take them.
        _ if missing && blanks.is_some_and(|n| n > 0) => return Ok(Err(Why::NotDrawn)),
        // Background handover waits on any draft, stashed draft, or open menu
        // instead of pressing Ctrl+S or typing beside a stash.
        (Content::Draft(_), true) if message.guard.empty_only() => {
            return Ok(Err(Why::TwoDrafts));
        }
        (Content::Empty, true) if message.guard.empty_only() => return Ok(Err(Why::HasDraft)),
        (Content::Draft(_), false) if message.guard.empty_only() && found.menu => {
            return Ok(Err(Why::Menu));
        }
        (Content::Draft(_), false) if message.guard.empty_only() => return Ok(Err(Why::HasDraft)),
        // `Ctrl+S` does nothing for them, or brings an older stash back.
        _ if blanks.is_some() => {}
        (Content::Draft(_), true) => return Ok(Err(Why::TwoDrafts)),
        (Content::Empty, _) => {}
        (Content::Draft(_), false) if found.menu => return Ok(Err(Why::Menu)),
        (Content::Draft(_), false) => {
            if let Err(why) = final_look(
                tab,
                message,
                &now,
                claude_recipient,
                LastLook::BeforeFirstByte {
                    expected_writes: writes,
                    from_queue: message.guard.has_check(),
                },
                course,
            ) {
                return Ok(Err(why));
            }
            if !message.call.begin() {
                return Ok(Err(Why::Gone));
            }
            course.stashed = true;
            tab.write(CTRL_S)?;
            writes += 1;
            let aside =
                |b: Option<&InputBox>| b.is_some_and(|b| b.stashed && b.content == Content::Empty);
            let (seen, after) = until_now(tab, SHOWS, |now, b, fresh| {
                fresh && takes_paste(now) && aside(b)
            })?;
            if !seen {
                let stashed = aside(input_box::read(&after.screen).as_ref());
                return Ok(Err(match stashed {
                    true if takes_paste(&after) => Why::Slow,
                    true => Why::TakesNothing,
                    false => Why::NoStash,
                }));
            }
            if after.typed != writes {
                return Ok(Err(Why::OtherInput));
            }
            now = after;
        }
    }

    // Unified last look before any blank or paste byte (and before call.begin()).
    if let Err(why) = final_look(
        tab,
        message,
        &now,
        claude_recipient,
        LastLook::BeforeFirstByte {
            expected_writes: writes,
            from_queue: message.guard.has_check(),
        },
        course,
    ) {
        return Ok(Err(why));
    }
    if !course.stashed && !message.call.begin() {
        return Ok(Err(Why::Gone));
    }
    // That it put a draft aside shows the same. Before blanks a `/command` is
    // not one.
    let sign = has_controls(&text);
    if let Some(blanks) = blanks.filter(|n| *n > 0 || sign) {
        match takes_input(tab, writes, blanks, sign, course)? {
            Ok(after_blank) => {
                writes = after_blank.typed;
                now = after_blank;
                if let Err(why) = final_look(
                    tab,
                    message,
                    &now,
                    claude_recipient,
                    LastLook::BeforeFirstByte {
                        expected_writes: writes,
                        from_queue: message.guard.has_check(),
                    },
                    course,
                ) {
                    return Ok(Err(why));
                }
            }
            Err(why) => return Ok(Err(why)),
        }
    }
    // Always as a paste: typed letters are commands in vim mode.
    course.typed = true;
    // An Enter right behind a backslash only makes a new line.
    let end = if text.ends_with('\\') { " " } else { "" };
    let pasted = tab.write(&input::paste(&format!("{text}{end}"), true));
    course.written = pasted.as_ref().map_or_else(may_arrive, |()| true);
    pasted?;
    writes += 1;
    let shown = |found: Option<&InputBox>| found.is_some_and(|b| holds(b, &text));
    let end = tab.now() + SHOWS;
    let (seen, mut now) = until(tab, SHOWS, shown)?;
    let mut ready = false;
    if seen {
        tab.pause(BEFORE_ENTER)?;
        let left = end.saturating_duration_since(tab.now());
        (ready, now) = until_now(tab, left, |_, _, fresh| fresh)?;
        ready &= takes_paste(&now);
    }
    let there = input_box::read(&now.screen);
    // First: an Enter of the others can have sent it. Behind this nobody else
    // has typed, so without the Enter below it is certain that it is not sent.
    if now.typed != writes {
        return Ok(Err(Why::TypedBehind));
    }
    if asks(&now) {
        return Ok(Err(Why::QuestionCame));
    }
    // Letters that never came can stand in front of what is in view.
    let whole = |b: &InputBox| holds(b, &text) && !(missing && b.cut);
    let Some(there) = there.filter(whole) else {
        let unread = !takes_paste(&now) || tab.at_prompt();
        return Ok(Err(if unread { Why::NotRead } else { Why::NotShown }));
    };
    if !ready {
        return Ok(Err(Why::NotReady));
    }
    if let Err(why) = final_look(
        tab,
        message,
        &now,
        claude_recipient,
        LastLook::BeforeEnter {
            expected_writes: writes,
        },
        course,
    ) {
        return Ok(Err(why));
    }
    note_work(message, &now);
    // Rule 3: stamp Enter immediately before handing it over.
    message.guard.note_before_enter();
    // A write that a closed tab refuses has not reached it, unless it was on
    // its way by then.
    if let Err(error) = tab.write(ENTER) {
        course.entered = error.kind() != io::ErrorKind::Interrupted || may_arrive(&error);
        return Err(error);
    }
    course.entered = true;
    // Another text is not enough: it can be a new line or a suggestion.
    let stash = found.stashed || course.stashed;
    let left = |now: Option<&InputBox>| match now {
        Some(b) if b.content == Content::Empty => true,
        Some(b) if !stash || b.stashed => false,
        Some(_) if there.stashed => true,
        // A menu for the message hid the stash. While one is open, only the
        // draft itself shows that the message is gone.
        Some(b) => b.content != there.content && (!b.menu || b.content == found.content),
        None => true,
    };
    if !until(tab, SHOWS, left)?.0 {
        return Ok(Err(Why::StillThere));
    }
    // It is sent. What goes wrong from here on is about the draft only.
    let draft = match course.stashed {
        true => give_back(tab, &found.content).unwrap_or(Draft::Unknown),
        false => Draft::None,
    };
    tab.keys_are_drawn();
    Ok(Ok(draft))
}

/// Line ends and other control characters.
fn has_controls(text: &str) -> bool {
    text.chars().any(char::is_control)
}

/// Whether keys that go in without Enter need a box that reacts. A single key
/// such as an arrow or Return does not.
fn is_several_lines(text: &str, writes: &Steps) -> bool {
    if is_pasted(writes) {
        return has_controls(text);
    }
    text.contains(['\r', '\n']) && text.chars().any(|c| !c.is_control())
}

fn is_pasted(writes: &Steps) -> bool {
    writes
        .first()
        .is_some_and(|w| w.1.starts_with(b"\x1b[200~"))
}

/// Whether a text without Enter goes to [`deliver`] although Claude Code runs
/// already: several lines for its empty box, or without bracketed paste.
pub(crate) fn needs_sign(text: &str, writes: &Steps, now: &Now) -> bool {
    let runs = now.exit.is_none() && now.is_claude_code() && !asks(now);
    let empty = || input_box::read(&now.screen).is_some_and(|b| blanks(now, &b).is_some());
    // The box can be below what the user looks at.
    let below = now.screen.scroll_offset > 0;
    let maybe = || below || !now.screen.bracketed_paste || empty();
    runs && is_several_lines(text, writes) && maybe()
}

/// Claude Code runs, and it takes a text as a paste.
fn takes_paste(now: &Now) -> bool {
    now.exit.is_none() && now.is_claude_code() && now.screen.bracketed_paste
}

/// How many blanks are before the cursor in a box with nothing else. `None`
/// when there is something else in it.
fn blanks(now: &Now, found: &InputBox) -> Option<usize> {
    match &found.content {
        Content::Empty => Some(0),
        Content::Draft(text) if text.is_empty() && !found.shell => {
            let (column, line) = now.screen.cursor_cell?;
            let first = now.screen.row(line).first()?.character == '❯';
            usize::from(column).checked_sub(2).filter(|_| first)
        }
        _ => None,
    }
}

/// Sees that the program takes what is typed. The `there` blanks that are alone
/// in its box are removed first. For a `sign` the empty box gets a blank, and
/// then two Backspaces. One is too many: the box of Claude Code leaves it out.
/// In the normal mode of vim the blanks stay, and the text comes to stand
/// before them. All looks have one end.
/// `writes` is the count before. Gives the last look.
fn takes_input(
    tab: &mut dyn Tab,
    mut writes: u64,
    there: usize,
    sign: bool,
    course: &mut Course,
) -> io::Result<Result<Now, Why>> {
    course.blanks = true;
    let end = tab.now() + SHOWS;
    let mut step = |bytes: &[u8], wanted: usize| -> io::Result<Result<Now, Why>> {
        tab.write(bytes)?;
        writes += 1;
        let left = end.saturating_duration_since(tab.now());
        let shows = |now: &Now, b: Option<&InputBox>| {
            takes_paste(now) && b.and_then(|b| blanks(now, b)) == Some(wanted)
        };
        let (seen, now) = until_now(tab, left, |now, b, fresh| fresh && shows(now, b))?;
        Ok(if asks(&now) {
            Err(Why::QuestionFirst)
        } else if now.typed != writes {
            Err(Why::OtherFirst)
        } else if seen {
            Ok(now)
        } else if shows(&now, input_box::read(&now.screen).as_ref()) {
            Err(Why::Slow)
        } else if wanted == 0 {
            Err(Why::KeepsBlank)
        } else {
            Err(Why::TakesNothing)
        })
    };
    let mut keys = Vec::new();
    if there > 0 {
        keys.push((vec![BACKSPACE; there], 0));
    }
    if sign {
        keys.push((input::paste(" ", true), 1));
        keys.push((vec![BACKSPACE; 2], 0));
    }
    let mut last = Err(Why::TakesNothing);
    for (bytes, wanted) in keys {
        last = step(&bytes, wanted)?;
        if let Err(why) = &last {
            // A slow program can show the blank later. A second Backspace
            // could take a letter that the user typed before it, and also this
            // one could behind somebody else's. In a question it is a key. In the
            // normal mode of vim it takes nothing, so a late blank stays there.
            if wanted > 0 && matches!(why, Why::TakesNothing | Why::Slow) {
                tab.write(&[BACKSPACE])?;
            }
            break;
        }
    }
    if last.is_ok() {
        // The tab counts these keys as keys of the user.
        tab.keys_are_drawn();
        course.blanks = false;
        course.cleaned = true;
    }
    Ok(last)
}

pub(crate) fn asks(now: &Now) -> bool {
    let status = now.status.as_ref();
    status.is_some_and(|status| status.app.is_some() && status.state == State::Blocked)
}

/// Looks until the last key is on the screen: a while without a key and
/// without another box, and the box shows what the user typed last. Also says
/// whether a text is missing there that may still come.
fn settled(tab: &mut dyn Tab, message: &Message) -> io::Result<Result<(Now, bool), Why>> {
    let end = tab.now() + SHOWS;
    // Later keys of this window stay behind the message.
    let keys = tab.last_keys();
    let mut before = tab.look()?;
    loop {
        meet_any(tab, message, &before);
        tab.pause(QUIET)?;
        let (now, fresh) = look(tab)?;
        let same = input_box::read(&now.screen) == input_box::read(&before.screen)
            && now.typed == before.typed;
        // Without a box there is nothing to compare.
        let text = input_box::before_cursor(&now.screen).filter(|_| !asks(&now));
        let drawn = text.map(|text| keys.drawn(&text));
        let done = drawn.is_none_or(|drawn| keys.are_old(drawn, message.came, tab.now()));
        let missing = drawn == Some(Drawn::Missing);
        // The keys behind the message go on until the next try.
        if missing && !done {
            return Ok(Err(Why::NotDrawn));
        }
        if same && done && fresh {
            if drawn.is_some() && !missing {
                tab.keys_are_drawn();
            }
            let hides = drawn.is_some_and(|drawn| keys.may_hide(drawn, tab.now()));
            return Ok(Ok((now, hides)));
        }
        if tab.now() >= end {
            let slow = same && done;
            return Ok(Err(if slow { Why::Slow } else { Why::Typing }));
        }
        before = now;
    }
}

/// Also says whether it is [`FRESH`].
fn look(tab: &mut dyn Tab) -> io::Result<(Now, bool)> {
    let asked = tab.now();
    let now = tab.look()?;
    Ok((now, tab.now() - asked <= FRESH))
}

/// Sees that the draft is back in the box, and helps once.
fn give_back(tab: &mut dyn Tab, draft: &Content) -> io::Result<Draft> {
    let back = |found: Option<&InputBox>| {
        found.is_some_and(|b| {
            // Its menu can be open again.
            let whole = matches!(b.content, Content::Draft(_)) && !b.menu;
            !b.stashed && (whole || b.content == *draft)
        })
    };
    let (seen, now) = until(tab, COMES_BACK, back)?;
    if seen {
        return Ok(Draft::Restored);
    }
    match input_box::read(&now.screen) {
        Some(b) if b.stashed && b.content == Content::Empty => {
            tab.write(CTRL_S)?;
            Ok(match until(tab, COMES_BACK, back)?.0 {
                true => Draft::Restored,
                false => Draft::Stashed,
            })
        }
        Some(b) if b.stashed => Ok(Draft::Stashed),
        _ => Ok(Draft::Unknown),
    }
}

/// Looks until the box is as `wanted`, but not longer than `limit`. Also gives
/// the last look.
fn until(
    tab: &mut dyn Tab,
    limit: Duration,
    wanted: impl Fn(Option<&InputBox>) -> bool,
) -> io::Result<(bool, Now)> {
    until_now(tab, limit, |_, found, _| wanted(found))
}

/// The same with all that a look gives, and whether it is [`FRESH`].
fn until_now(
    tab: &mut dyn Tab,
    limit: Duration,
    wanted: impl Fn(&Now, Option<&InputBox>, bool) -> bool,
) -> io::Result<(bool, Now)> {
    let end = tab.now() + limit;
    loop {
        let (now, fresh) = look(tab)?;
        let seen = wanted(&now, input_box::read(&now.screen).as_ref(), fresh);
        if seen || tab.now() >= end {
            return Ok((seen, now));
        }
        tab.pause(LOOK_AGAIN)?;
    }
}

/// Whether the box holds `text` and nothing else. Claude Code breaks the lines
/// and writes `[Pasted text #1 +4 lines]` for a long text.
fn holds(found: &InputBox, text: &str) -> bool {
    let Content::Draft(seen) = &found.content else {
        return false;
    };
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let command = text.strip_prefix('!');
    if found.shell != command.is_some() {
        return false;
    }
    let ((seen, symbols), (whole, mut own)) = (letters(seen), letters(command.unwrap_or(&text)));
    let added = symbols.iter().any(|symbol| {
        let at = own.iter().position(|c| c == symbol);
        at.map(|at| own.swap_remove(at)).is_none()
    });
    if added {
        return false;
    }
    if found.cut {
        // Only the end is in view.
        return !seen.is_empty() && whole.ends_with(&seen);
    }
    let new_lines = text.trim_end().matches('\n').count();
    seen == whole || (symbols.is_empty() && is_mark_of(&seen, new_lines, &text))
}

/// Whether `seen` is one mark in the place of a text with so many new lines.
fn is_mark_of(seen: &str, new_lines: usize, text: &str) -> bool {
    let Some(mark) = seen.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return false;
    };
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some(image) = mark.strip_prefix("Image#") {
        return number(image) && new_lines == 0;
    }
    let Some(mark) = mark.strip_prefix("Pastedtext#") else {
        return false;
    };
    match mark.split_once('+') {
        None => number(mark) && new_lines == 0,
        Some((n, lines)) => {
            let lines = lines.trim_end_matches(char::is_alphabetic).parse();
            // A new line at the end may count or not.
            let all = text.matches('\n').count();
            number(n) && lines.is_ok_and(|n: usize| (new_lines..=all).contains(&n))
        }
    }
}

/// `text` without blanks and without what has no width. Symbols such as emoji
/// come apart from the letters: the screen does not keep all parts of a joined
/// one. Letters are composed, as Claude Code does it.
pub(crate) fn letters(text: &str) -> (String, Vec<char>) {
    let no_width = |c| matches!(c, '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}');
    let symbol = |c: &char| matches!(c, '\u{2600}'..='\u{27bf}' | '\u{1f000}'..='\u{1faff}');
    let text = objc2_foundation::NSString::from_str(text).precomposedStringWithCanonicalMapping();
    let text = text.to_string();
    let kept = |c: &char| !c.is_whitespace() && !c.is_control() && !no_width(*c);
    (
        text.chars().filter(|c| kept(c) && !symbol(c)).collect(),
        text.chars().filter(symbol).collect(),
    )
}

/// The last report says that the program waits for an answer. The answer can
/// have ended it.
fn question(tab: &mut dyn Tab, message: &Message) -> Why {
    if message.whom != For::Anyone && tab.at_prompt() {
        return Why::Ended;
    }
    Why::Question
}

/// Keys that waited for Claude Code. Where it asks something they would be an
/// answer, so they need an input box.
fn keys(
    tab: &mut dyn Tab,
    message: &Message,
    enter: bool,
    course: &mut Course,
) -> io::Result<Result<Draft, Why>> {
    let writes = |now: &Now| match (message.text.is_empty(), enter) {
        (true, true) => vec![(Duration::ZERO, ENTER.to_vec())],
        (true, false) => Steps::new(),
        _ => steps(&message.text, message.paste, enter, now),
    };
    let (fresh, mut now) = until_now(tab, SHOWS, |_, _, fresh| fresh)?;
    let mut missing = false;
    if takes_paste(&now) && !asks(&now) && is_several_lines(&message.text, &writes(&now)) {
        if now.screen.scroll_offset > 0 {
            tab.to_bottom();
        }
        match settled(tab, message)? {
            Ok(quiet) => (now, missing) = quiet,
            Err(why) => return Ok(Err(why)),
        }
    }
    if now.exit.is_some() || !now.is_claude_code() {
        return Ok(Err(Why::Ended));
    }
    if asks(&now) {
        return Ok(Err(question(tab, message)));
    }
    let found = input_box::read(&now.screen).filter(|_| now.screen.bracketed_paste);
    let Some(found) = found else {
        let ended = tab.at_prompt();
        return Ok(Err(if ended { Why::Ended } else { Why::NoBox }));
    };
    let writes = writes(&now);
    let sign = is_several_lines(&message.text, &writes);
    let blanks = blanks(&now, &found);
    if sign && blanks.is_none() {
        return Ok(Err(match found.content {
            Content::Shell => Why::ShellMode,
            _ => Why::HasDraft,
        }));
    }
    // It can still come in front of the lines.
    if sign && missing {
        return Ok(Err(Why::NotDrawn));
    }
    if !fresh {
        return Ok(Err(Why::Slow));
    }
    if !message.call.begin() {
        return Ok(Err(Why::Gone));
    }
    if let Some(blanks) = blanks.filter(|_| sign) {
        match takes_input(tab, now.typed, blanks, sign, course)? {
            Ok(after) => now = after,
            Err(why) => return Ok(Err(why)),
        }
    }
    note_work(message, &now);
    course.typed = true;
    for (pause, bytes) in writes {
        tab.pause(pause)?;
        write_to_submit(tab, &bytes, course)?;
        course.written = true;
    }
    Ok(Ok(Draft::None))
}

/// For a program that is not Claude Code, such as a shell. A message that has
/// met another program is not for this one.
fn as_before(
    tab: &mut dyn Tab,
    message: &Message,
    now: &Now,
    course: &mut Course,
) -> io::Result<Result<Draft, Why>> {
    let app = now.status.as_ref().and_then(|status| status.app.as_ref());
    // For Claude Code the prompt was seen already. Another answer changes nothing.
    let another = message.met.get().is_some_and(|met| {
        let gone = now.is_claude_code() || tab.at_prompt();
        app != Some(met) || gone
    });
    if message.whom != For::Anyone || another {
        return Ok(Err(Why::Ended));
    }
    let shell_recipient = Recipient::Shell {
        shell: tab.shell_proc(),
        at_shell: tab.at_prompt() || matches!(tab.front(), agent::Front::Shell),
    };
    if let Err(why) = final_look(
        tab,
        message,
        now,
        shell_recipient,
        LastLook::BeforeFirstByte {
            expected_writes: now.typed,
            from_queue: message.guard.has_check(),
        },
        course,
    ) {
        return Ok(Err(why));
    }
    if !message.call.begin() {
        return Ok(Err(Why::Gone));
    }
    let all = steps(&message.text, message.paste, true, now);
    let last_idx = all.len().saturating_sub(1);
    let last_is_enter = all.len() > 1 && all.last().is_some_and(|(_, b)| b == ENTER);
    course.typed = true;
    for (idx, (pause, bytes)) in all.into_iter().enumerate() {
        tab.pause(pause)?;
        if last_is_enter && idx == last_idx {
            if let Err(error) = tab.write(&bytes) {
                course.entered = error.kind() != io::ErrorKind::Interrupted || may_arrive(&error);
                return Err(error);
            }
            course.entered = true;
        } else {
            write_to_submit(tab, &bytes, course)?;
            course.written = true;
        }
    }
    if now.screen.scroll_offset > 0 {
        tab.to_bottom();
    }
    Ok(Ok(Draft::None))
}

/// A tab that is reached without a queue. Each call waits.
pub(crate) struct Direct<'a> {
    pub(crate) to: &'a dyn SessionTransport,
    pub(crate) half_written: bool,
    pub(crate) last_keys: LastKeys,
    pub(crate) keys_are_drawn: Option<&'a dyn Fn()>,
    pub(crate) write: &'a dyn Fn(&[u8]) -> io::Result<()>,
}

impl Tab for Direct<'_> {
    fn look(&mut self) -> io::Result<Now> {
        self.to.sync_state()?;
        let screen = self.to.snapshot();
        let (exit, status) = self.to.program_status();
        Ok(Now {
            screen,
            exit,
            status,
            typed: self.to.user_input_seq(),
        })
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        (self.write)(bytes)
    }

    fn pause(&mut self, pause: Duration) -> io::Result<()> {
        std::thread::sleep(pause);
        Ok(())
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn half_written(&self) -> bool {
        self.half_written
    }

    fn last_keys(&self) -> LastKeys {
        self.last_keys.clone()
    }

    fn keys_are_drawn(&mut self) {
        if let Some(done) = self.keys_are_drawn {
            done();
        }
    }

    fn at_prompt(&mut self) -> bool {
        self.to.prompt() == Prompt::Ready
    }

    fn to_bottom(&mut self) {
        self.to.scroll_to_bottom();
    }

    fn in_front(&mut self) -> Option<&'static Agent> {
        agent::in_front(self.agents(), self.to.pid())
    }
    fn wrapped(&mut self) -> bool {
        agent::wrapped(self.agents(), self.to.pid())
    }
    fn front_job(&mut self) -> Option<u32> {
        agent::front_job(self.to.pid())
    }
    fn front(&mut self) -> agent::Front {
        agent::front(self.agents(), self.to.pid())
    }
    fn recipient_proc(&mut self) -> Option<ProcIdentity> {
        agent::front_proc(self.to.pid())
    }
    fn shell_proc(&mut self) -> Option<ProcIdentity> {
        self.to.pid().and_then(agent::proc_identity)
    }
    fn check_proc(&mut self, expected: ProcIdentity) -> ProcCheck {
        agent::check_front_proc(self.to.pid(), expected)
    }
    fn check_shell_proc(&mut self, expected: ProcIdentity) -> ProcCheck {
        agent::check_shell_proc(self.to.pid(), expected)
    }
}

/// A tab that is only looked at, each time in its turn of the queue. The screen
/// that the window has can be an old one when the tab is not shown.
pub(crate) struct Watched<'a> {
    pub(crate) to: &'a dyn SessionTransport,
    /// Gone when the tab is closed. Its shell can run on.
    pub(crate) call: &'a Call,
}

impl Watched<'_> {
    /// `None` when the turn did not come, or without an answer.
    fn ask(&self) -> io::Result<Option<Now>> {
        let (tell, seen) = std::sync::mpsc::channel();
        let make = Box::new(move |now: &Now| {
            let _ = tell.send(Now {
                screen: std::sync::Arc::clone(&now.screen),
                exit: now.exit,
                status: now.status.clone(),
                typed: now.typed,
            });
            Steps::new()
        });
        self.to.write_checked(0, make, Box::new(|_| {}))?;
        Ok(seen.recv().ok())
    }
}

impl Tab for Watched<'_> {
    fn look(&mut self) -> io::Result<Now> {
        // Once more without an answer: a shell that is gone says so then.
        let now = match self.ask()? {
            None => self.ask()?,
            now => now,
        };
        if self.call.is_gone() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        now.ok_or(io::ErrorKind::TimedOut.into())
    }

    fn write(&mut self, _: &[u8]) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn pause(&mut self, pause: Duration) -> io::Result<()> {
        std::thread::sleep(pause);
        Ok(())
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn half_written(&self) -> bool {
        false
    }

    fn at_prompt(&mut self) -> bool {
        self.to.prompt() == Prompt::Ready
    }

    fn to_bottom(&mut self) {
        self.to.scroll_to_bottom();
    }

    fn in_front(&mut self) -> Option<&'static Agent> {
        agent::in_front(self.agents(), self.to.pid())
    }
    fn wrapped(&mut self) -> bool {
        agent::wrapped(self.agents(), self.to.pid())
    }
    fn front_job(&mut self) -> Option<u32> {
        agent::front_job(self.to.pid())
    }
    fn front(&mut self) -> agent::Front {
        agent::front(self.agents(), self.to.pid())
    }
}

#[path = "deliver_agent.rs"]
pub(crate) mod agent;

#[path = "deliver_agy.rs"]
mod agy;

#[path = "deliver_codex.rs"]
mod codex;

#[cfg(test)]
#[path = "deliver_agy_tests.rs"]
mod agy_tests;

#[cfg(test)]
#[path = "deliver_agent_tests.rs"]
mod agent_tests;

#[cfg(test)]
#[path = "deliver_states_tests.rs"]
mod states_tests;

#[cfg(test)]
#[path = "../tests/support/fake_claude.rs"]
pub(crate) mod fake_claude;

#[cfg(test)]
#[path = "../tests/support/fake_agy.rs"]
pub(crate) mod fake_agy;
#[cfg(test)]
#[path = "../tests/support/fake_codex.rs"]
pub(crate) mod fake_codex;

#[cfg(test)]
mod tests {
    use super::fake_claude::FakeClaude;
    use super::*;
    use crate::terminal::{program_status_from_vt, snapshot_from_vt};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// A tab with the stand-in. Time passes only in the pauses.
    struct Model {
        claude: FakeClaude,
        typed: u64,
        half: bool,
        last_keys: LastKeys,
        time: Instant,
        writes: Vec<Vec<u8>>,
        /// The last look before each of them.
        looked: Vec<usize>,
        /// Whether there were keys before each of them that count as not drawn.
        undrawn: Vec<bool>,
        /// Somebody else types after this many writes.
        other_after: Option<usize>,
        /// Instead of the stand-in: a program that draws this.
        screen: Option<String>,
        /// No answer after this many writes.
        broken_after: Option<usize>,
        /// This write arrives, and its answer is lost.
        lost_write: Option<usize>,
        prompt: bool,
        /// The answers to the next questions about the prompt.
        prompts: Vec<bool>,
        /// The user has scrolled up, and sees older lines.
        scrolled: usize,
        /// How long the program needs to draw, and what it drew when.
        lag: Duration,
        drawn: Vec<(Instant, FakeClaude)>,
        /// It draws nothing before.
        hangs_until: Option<Instant>,
        /// The sender goes away in the first pause.
        leaves: Option<Arc<AtomicBool>>,
        /// The user closes the tab after so many writes.
        closed_after: Option<usize>,
        /// The same, right when the Enter is to be written.
        closed_at_enter: bool,
        /// The tab is closed while this write is on its way: it arrives, and
        /// nobody hears that it did.
        closed_during: Option<usize>,
        /// How often it was looked at, and in which look the program is at work
        /// for the first time. A question is answered by then.
        looks: usize,
        works_from: Option<usize>,
        /// How many writes there were before that look.
        worked_after: Option<usize>,
        /// The box does not react to a key after this many writes.
        deaf_after: Option<usize>,
        /// From then on the keys are only shown behind the cursor.
        mirror: Option<Mirror>,
        /// From this many writes on bracketed paste is off.
        no_paste_from: Option<usize>,
        /// From this look on another program is there. The second one says
        /// whether it marks its prompt.
        other_from: Option<(usize, bool)>,
        /// How long the answer to each of these looks takes.
        slow: (std::ops::Range<usize>, Duration),
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Mirror {
        /// `^[` for an Escape.
        Carets,
        /// Control characters as they are.
        Plain,
    }

    impl Mirror {
        /// What stands behind the cursor then. A Backspace takes back what is in
        /// the line, and nothing before it.
        fn shows(self, typed: &[Vec<u8>]) -> String {
            let (mut line, mut shown) = (Vec::new(), String::new());
            for key in typed.concat() {
                match key {
                    BACKSPACE => {
                        let width = match line.pop() {
                            None => 0,
                            Some(0x1b) if self == Self::Carets => 2,
                            Some(0x1b) => 0,
                            Some(_) => 1,
                        };
                        shown.push_str(&"\x08 \x08".repeat(width));
                        continue;
                    }
                    0x1b if self == Self::Carets => shown.push_str("^["),
                    key => shown.push(char::from(key)),
                }
                line.push(key);
            }
            shown
        }
    }

    impl Model {
        fn new(claude: FakeClaude) -> Self {
            let time = Instant::now();
            Self {
                drawn: vec![(time, claude.clone())],
                lag: Duration::from_millis(8),
                hangs_until: None,
                claude,
                typed: 7,
                half: false,
                last_keys: LastKeys::default(),
                time,
                writes: Vec::new(),
                looked: Vec::new(),
                undrawn: Vec::new(),
                other_after: None,
                screen: None,
                broken_after: None,
                lost_write: None,
                prompt: false,
                prompts: Vec::new(),
                scrolled: 0,
                leaves: None,
                closed_after: None,
                closed_at_enter: false,
                closed_during: None,
                looks: 0,
                works_from: None,
                worked_after: None,
                deaf_after: None,
                mirror: None,
                no_paste_from: None,
                other_from: None,
                slow: (0..0, Duration::ZERO),
            }
        }

        /// The user types this right now.
        fn user(&mut self, keys: &str) {
            self.last_keys.note(keys.as_bytes(), self.time);
            self.other(keys);
        }

        /// The same through another client, so nobody here knows the keys.
        fn other(&mut self, keys: &str) {
            self.typed += 1;
            self.claude.key(keys.as_bytes());
            self.drawn.push((self.time, self.claude.clone()));
        }

        fn send(&mut self, text: &str) -> Answer {
            self.try_since(text, self.time)
        }

        fn try_since(&mut self, text: &str, came: Instant) -> Answer {
            let message = Message {
                came,
                ..message(text)
            };
            try_now(self, &message)
        }

        /// With all tries, as [`deliver_until`] does it.
        fn deliver(&mut self, text: &str) -> Answer {
            let came = self.time;
            loop {
                let answer = self.try_since(text, came);
                let again = matches!(answer, Answer::Not { why, .. } if why.passes());
                if !again || self.time >= came + WAITS {
                    return answer;
                }
                self.time += NEXT_TRY;
            }
        }
    }

    fn message(text: &str) -> Message {
        Message {
            text: text.into(),
            paste: false,
            call: Call::default(),
            came: Instant::now(),
            whom: For::Anyone,
            met: Met::default(),
            guard: TurnGuard::default(),
        }
    }

    fn held(tab: &mut Model, text: &str, whom: For) -> Answer {
        let message = Message {
            whom,
            ..message(text)
        };
        try_now(tab, &message)
    }

    const KEYS: For = For::ClaudeKeys { enter: true };

    fn not(why: Why) -> Answer {
        Answer::Not {
            stage: default_test_stage(why, false),
            why,
            stashed: false,
        }
    }

    fn not_and_stashed(why: Why) -> Answer {
        Answer::Not {
            stage: default_test_stage(why, true),
            why,
            stashed: true,
        }
    }

    fn default_test_stage(why: Why, stashed: bool) -> Stage {
        if stashed
            && matches!(
                why,
                Why::NoAnswer
                    | Why::Ended
                    | Why::Slow
                    | Why::OtherInput
                    | Why::NoStash
                    | Why::TakesNothing
                    | Why::KeepsBlank
                    | Why::LostFirst
                    | Why::QuestionFirst
                    | Why::OtherFirst
                    | Why::EndedBlank
            )
        {
            return Stage::Prepared { clean: false };
        }
        match why {
            Why::NoStash
            | Why::TakesNothing
            | Why::KeepsBlank
            | Why::LostFirst
            | Why::QuestionFirst
            | Why::OtherFirst
            | Why::OtherInput
            | Why::EndedBlank => Stage::Prepared { clean: false },
            Why::NotShown
            | Why::NotRead
            | Why::NotReady
            | Why::QuestionCame
            | Why::QuestionBehind
            | Why::ShellBehind
            | Why::MenuBehind
            | Why::TypedBehind
            | Why::EndedTyped => Stage::InBox,
            Why::StillThere | Why::Unknown => Stage::Entered,
            _ => Stage::Untouched,
        }
    }

    impl Tab for Model {
        fn look(&mut self) -> io::Result<Now> {
            self.looks += 1;
            if self.works_from == Some(self.looks) {
                self.worked_after = Some(self.writes.len());
                let drawn = self.drawn.iter_mut().map(|(_, claude)| claude);
                for claude in drawn.chain([&mut self.claude]) {
                    (claude.question, claude.working) = (false, true);
                }
            }
            if self.broken_after.is_some_and(|n| self.writes.len() >= n) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if self.closed_after.is_some_and(|n| self.writes.len() >= n) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            // The first one was there before.
            let mut seen = self.drawn.iter().skip(1);
            let hangs = self.hangs_until.is_some_and(|until| self.time < until);
            let seen = seen.rfind(|(at, _)| !hangs && *at + self.lag <= self.time);
            let claude = &seen.unwrap_or(&self.drawn[0]).1;
            let mut screen = self.screen.clone().unwrap_or_else(|| claude.screen());
            if let (Some(mirror), Some(n)) = (self.mirror, self.deaf_after) {
                screen.push_str(&mirror.shows(self.writes.get(n..).unwrap_or_default()));
            }
            if self.no_paste_from.is_some_and(|n| self.writes.len() >= n) {
                screen.push_str("\x1b[?2004l");
            }
            if let Some((_, marks)) = self.other_from.filter(|(n, _)| self.looks >= *n) {
                (screen, self.prompt) = ("> ".into(), marks);
            }
            if self.slow.0.contains(&self.looks) {
                self.time += self.slow.1;
            }
            let (columns, rows) = (self.claude.columns as u16, self.claude.rows as u16);
            let mut seen = snapshot_from_vt(columns, rows, screen.as_bytes());
            if self.scrolled > 0 {
                seen = snapshot_from_vt(columns, rows, b"\x1b[?2004holder lines");
                seen.scroll_offset = self.scrolled;
            }
            Ok(Now {
                screen: Arc::new(seen),
                exit: None,
                status: program_status_from_vt(screen.as_bytes()),
                typed: self.typed,
            })
        }

        fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
            if self.closed_at_enter && bytes == ENTER {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if self.closed_after.is_some_and(|n| self.writes.len() >= n) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.writes.push(bytes.to_vec());
            let old = self.last_keys.are_old(Drawn::NoProof, self.time, self.time);
            self.undrawn.push(!old);
            self.last_keys.note(bytes, self.time);
            self.looked.push(self.looks);
            self.typed += 1;
            if self.deaf_after.is_none_or(|n| self.writes.len() <= n) {
                self.claude.key(bytes);
            }
            self.drawn.push((self.time, self.claude.clone()));
            if self.other_after == Some(self.writes.len()) {
                self.typed += 1;
            }
            if self.lost_write == Some(self.writes.len()) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if self.closed_during == Some(self.writes.len()) {
                return Err(on_its_way());
            }
            Ok(())
        }

        fn pause(&mut self, pause: Duration) -> io::Result<()> {
            if let Some(gone) = self.leaves.take() {
                gone.store(true, Ordering::SeqCst);
            }
            if self.closed_after.is_some_and(|n| self.writes.len() >= n) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.time += pause;
            Ok(())
        }

        fn now(&self) -> Instant {
            self.time
        }

        fn half_written(&self) -> bool {
            self.half
        }

        fn last_keys(&self) -> LastKeys {
            self.last_keys.clone()
        }

        fn keys_are_drawn(&mut self) {
            self.last_keys.are_drawn();
        }

        fn at_prompt(&mut self) -> bool {
            match self.prompts.is_empty() {
                true => self.prompt,
                false => self.prompts.remove(0),
            }
        }

        fn to_bottom(&mut self) {
            self.scrolled = 0;
        }
    }

    const CLOSED_TAB: &str = "the program has ended, or the tab was closed";

    /// The reason for a tab that was closed after `writes` writes. Nothing
    /// behind them is typed, and it counts as not carried out.
    fn closed(writes: usize, claude: FakeClaude, text: &str, whom: For) -> (String, Model) {
        let mut tab = Model::new(claude);
        tab.closed_after = Some(writes);
        let answer = held(&mut tab, text, whom);
        assert_eq!(tab.writes.len(), writes);
        assert!(tab.claude.sent.is_empty(), "{:?}", tab.claude.sent);
        let (reason, outcome) = answer.not_sent().expect("not sent");
        assert_eq!(outcome, Outcome::NotDone, "{reason}");
        (reason, tab)
    }

    /// #379: the text stands in the box of a tab that can be brought back.
    #[test]
    fn a_tab_closed_before_the_enter_says_that_the_text_can_stand_there() {
        // After the paste, and after keys that waited for Claude Code.
        for whom in [For::Anyone, KEYS] {
            let (reason, tab) = closed(1, FakeClaude::default(), "hi", whom);
            assert_eq!(tab.claude.text, "hi");
            assert!(reason.starts_with(CLOSED_TAB), "{reason}");
            assert!(reason.contains("Enter was not pressed"), "{reason}");
            assert!(reason.contains("still be in the input box"), "{reason}");
        }
        // Behind a draft, which is stashed then: `Ctrl+S` and the paste.
        let (reason, _) = closed(2, FakeClaude::with_draft("mine"), "hi", For::Anyone);
        assert!(reason.contains("still be in the input box"), "{reason}");
        assert!(
            reason.contains("The draft of the user is stashed"),
            "{reason}"
        );
    }

    #[test]
    fn a_tab_closed_at_the_enter_has_not_sent_it() {
        let mut tab = Model::new(FakeClaude::default());
        tab.closed_at_enter = true;
        let (reason, outcome) = tab.send("hi").not_sent().expect("not sent");
        assert_eq!(outcome, Outcome::NotDone, "{reason}");
        assert!(reason.contains("Enter was not pressed"), "{reason}");
        assert!(tab.claude.sent.is_empty());
    }

    /// What the sender reads when the tab is closed while the write of this
    /// number is on its way, after all went well up to there.
    fn closed_during(write: usize, claude: FakeClaude, whom: For) -> (String, Outcome, Model) {
        let mut tab = Model::new(claude);
        tab.closed_during = Some(write);
        let answer = held(&mut tab, "hi", whom);
        assert_eq!(tab.writes.len(), write);
        let (reason, outcome) = answer.not_sent().expect("not sent");
        (reason, outcome, tab)
    }

    /// The Enter arrives: "not sent" would make the sender send it twice.
    #[test]
    fn an_enter_that_is_on_its_way_may_have_been_sent() {
        for (write, claude, whom) in [
            (2, FakeClaude::default(), For::Anyone),
            (3, FakeClaude::with_draft("mine"), For::Anyone),
            (2, FakeClaude::default(), KEYS),
        ] {
            let (reason, outcome, tab) = closed_during(write, claude, whom);
            assert_eq!(tab.claude.sent, ["hi"]);
            assert_eq!(outcome, Outcome::Unknown, "{reason}");
            assert!(reason.contains("may have been sent"), "{reason}");
            assert!(!reason.contains("Enter was not pressed"), "{reason}");
        }
    }

    /// No Enter follows it, so that much is certain.
    #[test]
    fn a_paste_that_is_on_its_way_can_stand_in_the_box() {
        let (reason, outcome, tab) = closed_during(1, FakeClaude::default(), For::Anyone);
        assert_eq!(tab.claude.text, "hi");
        assert_eq!(outcome, Outcome::NotDone, "{reason}");
        assert!(reason.contains("Enter was not pressed"), "{reason}");
        assert!(reason.contains("still be in the input box"), "{reason}");
    }

    /// A shell gets the text and the Enter as two writes.
    #[test]
    fn a_tab_of_a_shell_closed_before_the_enter_says_that_the_text_can_stand_there() {
        let mut tab = Model::new(FakeClaude::default());
        tab.screen = Some("$ ".into());
        tab.closed_after = Some(1);
        let (reason, outcome) = tab.send("hi").not_sent().expect("not sent");
        assert_eq!(tab.writes.len(), 1);
        assert_eq!(outcome, Outcome::NotDone, "{reason}");
        assert!(reason.contains("Enter was not pressed"), "{reason}");
    }

    /// Several lines get a blank and two Backspaces first.
    #[test]
    fn a_tab_closed_at_the_blank_says_that_a_blank_can_stand_there() {
        let (reason, _) = closed(1, FakeClaude::default(), "a\nb", For::Anyone);
        assert!(reason.starts_with(CLOSED_TAB), "{reason}");
        assert!(
            reason.contains("a blank may be in the input box"),
            "{reason}"
        );
        assert!(!reason.contains("Enter was not pressed"), "{reason}");
    }

    #[test]
    fn a_tab_closed_before_anything_was_typed_has_the_reason_of_before() {
        for whom in [For::Anyone, KEYS] {
            let (reason, _) = closed(0, FakeClaude::default(), "hi", whom);
            assert_eq!(reason, CLOSED_TAB);
        }
        // `Ctrl+S` alone types no text.
        let (reason, _) = closed(1, FakeClaude::with_draft("mine"), "hi", For::Anyone);
        assert!(
            reason.starts_with(&format!("{CLOSED_TAB}. The draft")),
            "{reason}"
        );
    }

    #[test]
    fn an_empty_box_gets_the_message_without_ctrl_s() {
        for text in ["hi", "[Message from x] line one\nline two", "標題 ⚠️ é ok"] {
            let mut tab = Model::new(FakeClaude::default());
            assert_eq!(tab.send(text), Answer::Sent(Draft::None));
            assert_eq!(tab.claude.sent, [text]);
            assert_eq!(tab.claude.stash_keys, 0);
        }
    }

    /// A tab whose screen does not say where the cursor is after `writes`
    /// writes and `looks` more looks.
    struct NoCursor {
        tab: Model,
        writes: usize,
        looks: usize,
    }

    impl Tab for NoCursor {
        fn look(&mut self) -> io::Result<Now> {
            let mut now = self.tab.look()?;
            if self.tab.writes.len() < self.writes {
                return Ok(now);
            }
            if self.looks == 0 {
                Arc::make_mut(&mut now.screen).cursor_cell = None;
            } else if input_box::read(&now.screen).is_some_and(|b| holds(&b, "hi")) {
                // Only the looks that show the message count.
                self.looks -= 1;
            }
            Ok(now)
        }
        fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.tab.write(bytes)
        }
        fn pause(&mut self, pause: Duration) -> io::Result<()> {
            self.tab.pause(pause)
        }
        fn now(&self) -> Instant {
            self.tab.now()
        }
        fn half_written(&self) -> bool {
            self.tab.half_written()
        }
        fn at_prompt(&mut self) -> bool {
            self.tab.at_prompt()
        }
        fn to_bottom(&mut self) {
            self.tab.to_bottom();
        }
    }

    #[test]
    fn enter_is_not_pressed_when_the_screen_does_not_say_where_the_cursor_is() {
        // The paste is the first write, or the second behind a stash. The Enter
        // comes after two looks that show the message.
        for (draft, writes, looks, reason) in [
            ("", 0, 0, Why::NoBox),
            ("", 1, 0, Why::NotShown),
            ("", 1, 1, Why::NotShown),
            ("my draft", 0, 0, Why::NoBox),
            ("my draft", 1, 0, Why::NoStash),
            ("my draft", 2, 0, Why::NotShown),
            ("my draft", 2, 1, Why::NotShown),
        ] {
            let claude = match draft {
                "" => FakeClaude::default(),
                draft => FakeClaude::with_draft(draft),
            };
            let tab = Model::new(claude);
            let mut tab = NoCursor { tab, writes, looks };
            let answer = try_now(&mut tab, &message("hi"));
            let what = format!("{draft:?}, {writes}, {looks}: {answer:?}");
            assert!(
                matches!(answer, Answer::Not { why, .. } if why == reason),
                "{what}"
            );
            assert_eq!(tab.looks, 0, "{what}");
            assert!(tab.tab.claude.sent.is_empty(), "{what}");
            assert!(!tab.tab.writes.iter().any(|w| w == ENTER), "{what}");
        }
    }

    /// What the user typed right before is not on the screen yet.
    #[test]
    fn the_last_keys_of_the_user_are_not_sent_with_the_message() {
        let long = "a\nb\nc\nd\ne\nf";
        for lag in [8, 60, 400] {
            for keys in ["ok", "!", "\x1b[200~1\n2\n3\n4\n5\n6\x1b[201~"] {
                for text in ["ok then", long] {
                    let mut tab = Model::new(FakeClaude::default());
                    tab.lag = Duration::from_millis(lag);
                    tab.user(keys);
                    let answer = tab.send(text);
                    let sent = &tab.claude.sent;
                    let what = format!("{lag} ms, {keys:?}, {text:?}: {answer:?} {sent:?}");
                    match answer {
                        Answer::Sent(_) => assert_eq!(sent, &[text], "{what}"),
                        Answer::Not { .. } => assert!(sent.is_empty(), "{what}"),
                    }
                    // In shell mode nothing is typed at all.
                    if lag < 100 && keys != "!" {
                        assert_eq!(answer, Answer::Sent(Draft::Restored), "{what}");
                    } else if lag < 100 {
                        assert_eq!(answer, not(Why::ShellMode), "{what}");
                    }
                }
            }
        }
    }

    /// All of them are clearly later than two looks at the box are apart.
    const LATE: [u64; 4] = [200, 400, 900, 1300];

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn letters_that_are_drawn_late_are_a_draft() {
        let long = "a\nb\nc\nd\ne\nf";
        for lag in LATE {
            for keys in [
                &["o", "k"][..],
                &["!", "l", "s"],
                &["標題", "一"],
                &["cafe", "\u{301}"],
                &["o", "k", " "],
                &["\x1b[200~see this\x1b[201~"],
                &["\x1b[200~1\n2\n3\n4\n5\n6\x1b[201~"],
                &["\x1b[200~1\n2\n3\n4\n5\n6\x1b[201~", "x", "y"],
            ] {
                for text in ["ok then", long] {
                    let mut tab = Model::new(FakeClaude::default());
                    tab.lag = ms(lag);
                    keys.iter().for_each(|key| tab.user(key));
                    let draft = tab.claude.draft();
                    let answer = tab.deliver(text);
                    let what = format!("{lag} ms, {keys:?}, {text:?}");
                    assert_eq!(answer, Answer::Sent(Draft::Restored), "{what}");
                    assert_eq!(tab.claude.sent, [text], "{what}");
                    assert_eq!(tab.claude.draft(), draft, "{what}");
                }
            }
        }
    }

    /// The box does not tell them from what was there before.
    #[test]
    fn a_blank_or_an_emoji_that_is_drawn_late_is_waited_for() {
        for lag in [200, 400, 900] {
            // A box with only a blank counts as an empty one.
            for (key, draft, left) in [(" ", Draft::None, ""), ("👍", Draft::Restored, "👍")] {
                let mut tab = Model::new(FakeClaude::default());
                tab.lag = ms(lag);
                tab.user(key);
                let answer = tab.deliver("hi");
                assert_eq!(answer, Answer::Sent(draft), "{lag} {key:?}");
                assert_eq!(tab.claude.sent, ["hi"], "{lag} {key:?}");
                assert_eq!(tab.claude.draft(), left);
            }
        }
    }

    /// Rusterm types the blank and the Backspaces itself. The text behind them
    /// does not count them as keys that are still to be drawn.
    #[test]
    fn the_blank_is_no_key_of_the_user() {
        for whom in [For::Anyone, For::ClaudeKeys { enter: false }] {
            let mut tab = Model::new(FakeClaude::default());
            assert_eq!(held(&mut tab, "one\ntwo", whom), Answer::Sent(Draft::None));
            assert_eq!(tab.undrawn[..3], [false, true, false], "{whom:?}");
        }
    }

    /// Nothing tells a command of vim from letters that come late, so several
    /// lines do not go behind them for a while.
    #[test]
    fn held_keys_of_several_lines_wait_for_letters_that_are_not_there() {
        for (seconds, want) in [
            (5, not(Why::NotDrawn)),
            (20, not(Why::NotDrawn)),
            (70, Answer::Sent(Draft::None)),
        ] {
            let mut claude = FakeClaude::default();
            claude.normal_mode = true;
            let mut tab = Model::new(claude);
            tab.user("dw");
            tab.time += Duration::from_secs(seconds);
            let message = Message {
                whom: For::ClaudeKeys { enter: false },
                came: tab.time,
                ..message("one\ntwo")
            };
            assert_eq!(try_now(&mut tab, &message), want, "{seconds}");
            assert_eq!(tab.writes.is_empty(), seconds < 60, "{seconds}");
        }
    }

    /// Only a text that is in the box can have been carried out.
    #[test]
    fn each_reason_before_the_text_says_that_nothing_was_carried_out() {
        for why in [
            Why::TakesNothing,
            Why::KeepsBlank,
            Why::Slow,
            Why::QuestionFirst,
            Why::OtherFirst,
            Why::LostFirst,
            Why::HasDraft,
        ] {
            let (text, outcome) = not(why).not_sent().unwrap();
            assert_eq!(outcome, Outcome::NotDone, "{text}");
            assert!(text.contains("not typed"), "{text}");
        }
        let (text, outcome) = not(Why::NotReady).not_sent().unwrap();
        assert_eq!(outcome, Outcome::Unknown);
        assert!(text.contains("Enter was not pressed"), "{text}");
    }

    #[test]
    fn letters_that_are_not_drawn_at_all_stop_the_message() {
        for keys in ["ok", "o", "標題", "\x1b[200~1\n2\n3\n4\n5\n6\x1b[201~"] {
            let mut tab = Model::new(FakeClaude::default());
            tab.lag = Duration::from_secs(3600);
            tab.user(keys);
            let start = tab.time;
            let answer = tab.send("hi");
            assert!(tab.writes.is_empty(), "{keys:?}: {:?}", tab.writes);
            let Answer::Not { why, stashed, .. } = answer else {
                panic!("sent");
            };
            assert!(why.passes() && !stashed, "{keys:?}: {why:?}");
            let reason = answer.reason().unwrap();
            assert!(
                reason.contains("not to be seen in the input box"),
                "{reason}"
            );
            assert!(reason.contains("wait 10 s and send it again"), "{reason}");
            assert!(reason.contains("60 s"), "{reason}");
            // The keys behind it wait for so long.
            assert!(tab.time - start <= QUIET, "{:?}", tab.time - start);
            assert_eq!(tab.deliver("hi"), answer);
            assert!(tab.writes.is_empty(), "{keys:?}: {:?}", tab.writes);
        }
    }

    /// The box ends with the second `abc` before it is drawn.
    #[test]
    fn a_text_that_was_typed_before_is_no_proof() {
        for lag in [200, 400, 900] {
            let mut tab = Model::new(FakeClaude::default());
            tab.lag = ms(lag);
            tab.user("my abc");
            tab.time += Duration::from_secs(5);
            tab.user("\x13");
            tab.user("abc");
            assert_eq!(tab.deliver("hi"), not(Why::TwoDrafts), "{lag}");
            assert_eq!(tab.claude.stash, Some(("my abc".into(), false)));
            assert_eq!(tab.claude.draft(), "abc");
            assert!(tab.writes.is_empty(), "{:?}", tab.writes);
        }
    }

    #[test]
    fn a_letter_that_switches_the_box_is_waited_for() {
        for lag in LATE {
            for (key, why) in [("!", Why::ShellMode), ("/", Why::Menu), ("@src", Why::Menu)] {
                let mut tab = Model::new(FakeClaude::default());
                tab.lag = ms(lag);
                tab.user(key);
                assert_eq!(tab.deliver("ls"), not(why), "{lag} {key}");
                assert!(tab.writes.is_empty(), "{:?}", tab.writes);
            }
        }
    }

    #[test]
    fn a_text_that_is_broken_into_rows_is_found() {
        for (columns, keys) in [
            (24, "one two three four five six seven eight"),
            (24, "標題一二三四五六七八九十甲乙丙丁"),
            (25, "a標題一二三四五六七八九十甲乙丙丁"),
        ] {
            let mut claude = FakeClaude::default();
            claude.columns = columns;
            let mut tab = Model::new(claude);
            tab.lag = ms(400);
            keys.chars().for_each(|key| tab.user(&key.to_string()));
            assert_eq!(tab.deliver("hi"), Answer::Sent(Draft::Restored), "{keys}");
            assert_eq!(tab.claude.sent, ["hi"], "{keys}");
            assert_eq!(tab.claude.draft(), keys);
        }
    }

    /// Only its end is in view, so nobody sees the letters in front of it, or
    /// that the box is in shell mode.
    #[test]
    fn a_tall_message_behind_letters_of_a_claude_that_hangs_gets_no_enter() {
        let tall = format!("{}\nb\nc\nd", "word ".repeat(150));
        for key in ["!", "ok"] {
            let mut tab = Model::new(FakeClaude::default());
            tab.hangs_until = Some(tab.time + ms(11_500));
            tab.user(key);
            tab.time += Duration::from_secs(11);
            assert!(matches!(tab.deliver(&tall), Answer::Not { .. }), "{key}");
            assert!(tab.claude.sent.is_empty(), "{key}: {:?}", tab.claude.sent);
        }
    }

    /// It moves the cursor, and all of the text is in view.
    #[test]
    fn a_click_into_a_draft_does_not_stop_a_message() {
        let click = ["\x1b[<0;9;20M", "\x1b[<0;9;20m"];
        for (later, text) in [(2, "hi"), (3600, "hi"), (3600, &tall())] {
            let mut tab = Model::new(FakeClaude::default());
            tab.user("hello world");
            click.iter().for_each(|report| tab.user(report));
            tab.claude.back = 6;
            tab.other("");
            tab.time += Duration::from_secs(later);
            let answer = tab.send(text);
            assert_eq!(answer, Answer::Sent(Draft::Restored), "{later} s");
            assert_eq!(tab.claude.sent, [text]);
            assert_eq!(tab.claude.draft(), "hello world");
        }
    }

    /// Longer than the box is high, so that only its end is in view.
    fn tall() -> String {
        format!("{}\nb\nc\nd", "word ".repeat(150))
    }

    #[test]
    fn a_command_of_vim_does_not_stop_a_tall_message_for_ever() {
        for (later, sent) in [(30, false), (61, true)] {
            let mut claude = FakeClaude::default();
            claude.normal_mode = true;
            let mut tab = Model::new(claude);
            tab.user("j");
            tab.time += Duration::from_secs(later);
            let answer = tab.send(&tall());
            assert_eq!(matches!(answer, Answer::Sent(_)), sent, "{later} s");
            assert_eq!(tab.claude.sent.len(), usize::from(sent));
        }
    }

    /// Of a tall message nobody sees that the box is in shell mode.
    #[test]
    fn a_sign_of_the_shell_mode_that_is_drawn_late_is_not_hidden_by_a_later_key() {
        for keys in [
            &["!\x1b[200~ls\x1b[201~"][..],
            &["!", "\t"],
            &["!", "\x1b[C"],
            &["!", " "],
            &["!", "l", "s", "\x7f"],
        ] {
            for stall in [1100, 1700, 2400] {
                let mut tab = Model::new(FakeClaude::default());
                tab.hangs_until = Some(tab.time + ms(stall));
                keys.iter().for_each(|key| tab.user(key));
                let draft = tab.claude.draft();
                let answer = tab.deliver(&tall());
                let what = format!("{keys:?}, {stall} ms: {answer:?}");
                // Alone, or not at all.
                let alone = tab.claude.sent.iter().all(|sent| *sent == tall());
                assert!(alone, "{what}: {:?}", tab.claude.sent);
                assert_eq!(tab.claude.draft(), draft, "{what}");
            }
        }
    }

    #[test]
    fn a_shell_command_of_the_user_that_was_sent_does_not_stop_a_message() {
        let mut tab = Model::new(FakeClaude::default());
        ["!", "l", "s", "\r"].iter().for_each(|key| tab.user(key));
        assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
        assert_eq!(tab.claude.sent, ["!ls", "hi"]);
    }

    /// The `i` is a command and not in the box.
    #[test]
    fn a_text_behind_a_command_of_vim_is_found() {
        let mut claude = FakeClaude::default();
        claude.normal_mode = true;
        let mut tab = Model::new(claude);
        "ihello".chars().for_each(|key| tab.user(&key.to_string()));
        assert_eq!(tab.send("hi"), Answer::Sent(Draft::Restored));
        assert_eq!(tab.claude.sent, ["hi"]);
        assert_eq!(tab.claude.draft(), "hello");
    }

    /// In the normal mode of vim they are commands.
    #[test]
    fn letters_that_draw_nothing_stop_a_message_only_for_some_seconds() {
        for (normal_mode, key) in [(true, "j"), (false, "?")] {
            let mut claude = FakeClaude::default();
            claude.normal_mode = normal_mode;
            let mut tab = Model::new(claude);
            tab.user(key);
            assert!(matches!(tab.send("hi"), Answer::Not { .. }), "{key}");
            assert!(tab.writes.is_empty(), "{:?}", tab.writes);
            tab.time += Duration::from_secs(11);
            assert_eq!(tab.send("hi"), Answer::Sent(Draft::None), "{key}");
            assert_eq!(tab.claude.sent, ["hi"]);
        }
    }

    /// `Ctrl+S` in a box that is empty by then would bring back a stash.
    #[test]
    fn a_deletion_that_is_drawn_late_is_waited_for() {
        for lag in [200, 400, 900] {
            let mut tab = Model::new(FakeClaude::with_draft("x"));
            tab.lag = ms(lag);
            tab.user("\x7f");
            assert_eq!(tab.deliver("hi"), Answer::Sent(Draft::None), "{lag}");
            assert_eq!(tab.claude.sent, ["hi"]);
            assert_eq!(tab.claude.stash_keys, 0);
        }
    }

    #[test]
    fn an_enter_or_a_stash_of_the_user_that_is_drawn_late_is_waited_for() {
        for lag in [200, 400, 900] {
            let mut tab = Model::new(FakeClaude::with_draft("my draft"));
            tab.lag = ms(lag);
            tab.user("\r");
            assert_eq!(tab.deliver("hi"), Answer::Sent(Draft::None), "{lag}");
            assert_eq!(tab.claude.sent, ["my draft", "hi"]);
            assert_eq!(tab.claude.stash_keys, 0);

            let mut tab = Model::new(FakeClaude::with_draft("my draft"));
            tab.lag = ms(lag);
            tab.user("\x13");
            tab.user("x");
            assert_eq!(tab.deliver("hi"), not(Why::TwoDrafts), "{lag}");
            assert_eq!(tab.claude.stash, Some(("my draft".into(), false)));
            assert_eq!(tab.claude.draft(), "x");
        }
    }

    /// How long it takes to send `hi`.
    fn takes(tab: &mut Model) -> Duration {
        let start = tab.time;
        assert!(matches!(tab.send("hi"), Answer::Sent(_)));
        tab.time - start
    }

    #[test]
    fn a_key_that_draws_nothing_delays_a_message_by_a_second_at_most() {
        let usual = takes(&mut Model::new(FakeClaude::default()));
        for key in ["\x1b[A", "\x1b[C"] {
            let mut tab = Model::new(FakeClaude::default());
            tab.user(key);
            let time = takes(&mut tab);
            assert!(time > ms(1000) && time <= usual + ms(1000), "{time:?}");
            // It is not waited for again.
            assert_eq!(takes(&mut tab), usual);
        }
        // Reports of the focus and the mouse are no keys.
        for report in ["\x1b[I", ""] {
            let mut tab = Model::new(FakeClaude::default());
            tab.user(report);
            assert_eq!(takes(&mut tab), usual, "{report:?}");
        }
    }

    #[test]
    fn letters_that_are_in_the_box_do_not_delay_a_message() {
        let usual = takes(&mut Model::new(FakeClaude::with_draft("my draft")));
        // In the middle of the text too.
        for (before, draft) in [("", "my draft ok"), ("\x1b[D\x1b[D", "my dra okft")] {
            let mut tab = Model::new(FakeClaude::with_draft("my draft"));
            tab.user(before);
            tab.user(" ok");
            let time = takes(&mut tab);
            assert!(time <= usual + ms(150), "{time:?}, not {usual:?}");
            assert_eq!(tab.claude.draft(), draft);
        }
    }

    #[test]
    fn a_stash_that_the_user_makes_right_before_is_not_lost() {
        let mut tab = Model::new(FakeClaude::with_draft("my draft"));
        tab.lag = Duration::from_millis(60);
        tab.user("\x13");
        tab.user("x");
        assert_eq!(tab.send("hi"), not(Why::TwoDrafts));
        assert_eq!(tab.claude.stash, Some(("my draft".into(), false)));
        assert_eq!(tab.claude.draft(), "x");
    }

    #[test]
    fn an_enter_of_the_user_right_before_is_waited_for() {
        let mut tab = Model::new(FakeClaude::with_draft("my draft"));
        tab.lag = Duration::from_millis(60);
        tab.user("\r");
        assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
        assert_eq!(tab.claude.sent, ["my draft", "hi"]);
        assert_eq!(tab.claude.stash_keys, 0);
    }

    /// Without the blank the Enter makes a new line.
    #[test]
    fn a_message_that_ends_with_a_backslash_is_sent() {
        let mut tab = Model::new(FakeClaude::with_draft("my draft"));
        assert_eq!(tab.send("C:\\"), Answer::Sent(Draft::Restored));
        assert_eq!(tab.claude.sent, ["C:\\ "]);
    }

    #[test]
    fn an_enter_that_takes_a_suggestion_is_not_taken_for_sent() {
        for (draft, stashed) in [("", false), ("my draft", true)] {
            let mut claude = FakeClaude::with_draft(draft);
            claude.enter_completes = true;
            let mut tab = Model::new(claude);
            let why = Why::StillThere;
            assert_eq!(
                tab.send("hi"),
                Answer::Not {
                    stage: Stage::Entered,
                    why,
                    stashed
                }
            );
            assert!(tab.claude.sent.is_empty());
        }
    }

    /// The menu that is still open hides the stash.
    #[test]
    fn a_suggestion_with_an_open_menu_is_not_taken_for_sent() {
        for inline in [false, true] {
            let mut claude = FakeClaude::with_draft("my draft");
            (claude.enter_completes, claude.inline) = (true, inline);
            let mut tab = Model::new(claude);
            let answer = tab.send("look at @src/del");
            assert_eq!(answer, not_and_stashed(Why::StillThere));
            assert!(tab.claude.sent.is_empty());
        }
    }

    /// Symbols are not compared in their order, but none may be added.
    #[test]
    fn a_symbol_of_the_user_is_not_sent_with_the_message() {
        let long = "👍\nb\nc\nd\ne\nf";
        for (typed, text) in [
            ("👍", "ok"),
            ("✔ ", "ok"),
            ("👍", "ok 👍"),
            ("👍", long),
            ("👍", "a\nb\nc\nd\ne\nf"),
        ] {
            let mut tab = Model::new(FakeClaude::default());
            tab.lag = Duration::from_millis(400);
            tab.other(typed);
            let answer = tab.send(text);
            if text.contains('\n') {
                not_typed(answer, &tab, text);
            } else {
                assert_eq!(answer, not(Why::NotShown), "{typed:?} {text:?}");
            }
            assert!(tab.claude.sent.is_empty());
        }
    }

    #[test]
    fn a_message_with_the_words_of_the_draft_is_sent() {
        let mut tab = Model::new(FakeClaude::with_draft("go on"));
        assert_eq!(tab.send("go on"), Answer::Sent(Draft::Restored));
        assert_eq!(tab.claude.sent, ["go on"]);
        assert_eq!(tab.claude.draft(), "go on");
    }

    #[test]
    fn a_message_without_text_is_refused_before_the_first_key() {
        for text in ["\x1b", "\x03", " \n", "\x1b \x1b"] {
            let mut tab = Model::new(FakeClaude::with_draft("my draft"));
            assert_eq!(tab.send(text), not(Why::NoText), "{text:?}");
            assert!(tab.writes.is_empty());
        }
        let why = not(Why::NoText).reason().unwrap();
        assert!(why.contains("--no-enter") && !Why::NoText.passes(), "{why}");
    }

    #[test]
    fn a_shell_command_is_sent_as_one() {
        let mut tab = Model::new(FakeClaude::with_draft("my draft"));
        assert_eq!(tab.send("!ls"), Answer::Sent(Draft::Restored));
        assert_eq!(tab.claude.sent, ["!ls"]);
    }

    #[test]
    fn a_mark_that_is_broken_into_two_rows_is_one() {
        let mut claude = FakeClaude::default();
        claude.columns = 24;
        let mut tab = Model::new(claude);
        let text = (0..120).map(|n| format!("{n}\n")).collect::<String>() + "end";
        assert_eq!(tab.send(&text), Answer::Sent(Draft::None));
        assert_eq!(tab.claude.sent, [text]);
    }

    /// The question and the draft are on the screen together.
    #[test]
    fn a_question_above_a_draft_is_a_question() {
        let mut claude = FakeClaude::with_draft("my draft");
        (claude.question, claude.inline) = (true, true);
        let mut tab = Model::new(claude);
        assert_eq!(tab.send("hi"), not(Why::Question));
        assert!(tab.writes.is_empty());
    }

    #[test]
    fn a_draft_is_there_again_and_the_message_was_sent_alone() {
        for draft in [
            "my draft",
            "one\ntwo\n",
            "!ls -la",
            "look at /tmp/x now",
            "a\nb\nc\nd\ne\nf",
            "a draft\n1\n2\n3",
        ] {
            for (working, inline) in [(false, false), (true, false), (false, true), (true, true)] {
                let mut claude = FakeClaude::with_draft(draft);
                (claude.working, claude.inline) = (working, inline);
                let mut tab = Model::new(claude);
                assert_eq!(tab.send("the message"), Answer::Sent(Draft::Restored));
                assert_eq!(tab.claude.sent, ["the message"], "{draft:?}");
                assert_eq!(tab.claude.draft(), draft);
                assert_eq!(tab.claude.stash, None);
                assert_eq!(tab.claude.stash_keys, 1);
            }
        }
    }

    #[test]
    fn a_tall_draft_and_a_named_narrow_window_work_too() {
        let mut claude = FakeClaude::default();
        claude.columns = 24;
        claude.name = "rusterm:context-usage".into();
        claude.text = (0..14).map(|n| format!("row {n}\n")).collect();
        let draft = claude.text.clone();
        let mut tab = Model::new(claude);
        let text = "a message that is longer than this narrow window is wide";
        assert_eq!(tab.send(text), Answer::Sent(Draft::Restored));
        assert_eq!(tab.claude.sent, [text]);
        assert_eq!(tab.claude.text, draft);
    }

    /// Claude Code shows them as `[Pasted text #1 +5 lines]`, or cuts them.
    #[test]
    fn a_long_message_is_recognised() {
        let tall = format!("{}\nb\nc\nd", "word ".repeat(150));
        for text in ["a\nb\nc\nd\ne\nf", &"word ".repeat(300), &tall] {
            for draft in ["", "a\nb\nc\nd\ne\nf"] {
                let mut tab = Model::new(FakeClaude::with_draft(draft));
                assert!(matches!(tab.send(text), Answer::Sent(_)), "{text}");
                assert_eq!(tab.claude.sent, [text]);
                assert_eq!(tab.claude.draft(), draft);
            }
        }
    }

    /// Typed letters are commands there, and the mode cannot be seen.
    #[test]
    fn in_normal_mode_of_vim_a_short_message_arrives_as_text() {
        let mut claude = FakeClaude::with_draft("my draft");
        claude.normal_mode = true;
        let mut tab = Model::new(claude);
        assert_eq!(tab.send("dd"), Answer::Sent(Draft::Restored));
        assert_eq!(tab.claude.sent, ["dd"]);
        assert_eq!(tab.claude.draft(), "my draft");
    }

    fn blank() -> Vec<u8> {
        input::paste(" ", true)
    }

    /// The second one is for an empty box. Claude Code leaves it out.
    const TWO_BACK: &[u8] = b"\x7f\x7f";

    #[test]
    fn several_lines_are_typed_when_a_blank_was_taken_and_removed() {
        let long = "a\nb\nc\nd\ne\nf";
        for text in ["one\ntwo", "/x\ny", "!a\nb", "a\tb", "one\rtwo", long] {
            for (inline, stash) in [(false, false), (true, false), (false, true), (true, true)] {
                let mut claude = FakeClaude::default();
                claude.inline = inline;
                claude.stash = stash.then(|| ("older".into(), false));
                let mut tab = Model::new(claude);
                assert_eq!(tab.send(text), Answer::Sent(Draft::None), "{text:?}");
                assert_eq!(tab.claude.sent, [text.replace('\r', "\n")]);
                let whole = input::paste(text, true);
                let want = [blank(), TWO_BACK.into(), whole, ENTER.into()];
                assert_eq!(tab.writes, want, "{text:?} {inline} {stash}");
            }
        }
    }

    #[test]
    fn one_line_is_typed_without_a_blank_before_it() {
        for normal_mode in [false, true] {
            for text in ["hi", "!ls", "/help"] {
                let mut claude = FakeClaude::default();
                claude.normal_mode = normal_mode;
                let mut tab = Model::new(claude);
                assert_eq!(tab.send(text), Answer::Sent(Draft::None));
                assert_eq!(tab.writes, [input::paste(text, true), ENTER.into()]);
            }
        }
    }

    /// The blank stays there, behind the text. The comparison leaves it out.
    #[test]
    fn in_normal_mode_of_vim_several_lines_arrive_before_the_blank() {
        for text in ["/x\ny", "a\nb\nc\nd\ne\nf"] {
            let mut claude = FakeClaude::default();
            claude.normal_mode = true;
            let mut tab = Model::new(claude);
            assert_eq!(tab.send(text), Answer::Sent(Draft::None));
            assert_eq!(tab.claude.sent, [format!("{text} ")]);
        }
    }

    /// Blanks that are there already, for example because the program took one
    /// late, are removed first. `Ctrl+S` does nothing for them, or brings an
    /// older stash back.
    #[test]
    fn a_box_with_only_blanks_is_an_empty_one() {
        for blanks in ["", " ", "   "] {
            for stash in [false, true] {
                for text in ["/help", "one\ntwo"] {
                    let mut claude = FakeClaude::with_draft(blanks);
                    claude.stash = stash.then(|| ("older".into(), false));
                    let mut tab = Model::new(claude);
                    let what = format!("{blanks:?} {stash} {text:?}");
                    assert_eq!(tab.send(text), Answer::Sent(Draft::None), "{what}");
                    assert_eq!(tab.claude.sent, [text], "{what}");
                    assert_eq!(tab.claude.stash_keys, 0, "{what}");
                }
            }
        }
    }

    /// Keys that are only shown are no reaction of the box.
    #[test]
    fn a_box_that_does_not_react_gets_no_lines() {
        for mirror in [None, Some(Mirror::Carets), Some(Mirror::Plain)] {
            for deaf_after in [0, 1] {
                for blanks in (0..13).map(|n| " ".repeat(n)) {
                    for whom in [For::Anyone, For::Claude, KEYS] {
                        let mut tab = Model::new(FakeClaude::with_draft(&blanks));
                        (tab.deaf_after, tab.mirror) = (Some(deaf_after), mirror);
                        let what = format!("{mirror:?} {deaf_after} {blanks:?} {whom:?}");
                        not_typed(held(&mut tab, "one\ntwo", whom), &tab, &what);
                    }
                }
            }
        }
    }

    /// Nothing of the text went in, and the sender hears that.
    #[track_caller]
    fn not_typed(answer: Answer, tab: &Model, what: &str) {
        let typed = String::from_utf8(tab.writes.concat()).unwrap();
        let sign = typed.replace("\x1b[200~ \x1b[201~", "").replace('\x7f', "");
        assert_eq!(sign, "", "{what}");
        let Answer::Not { why, stashed, .. } = answer else {
            panic!("{what}: {answer:?}");
        };
        // A new try would only add another blank.
        assert!(!stashed && !why.passes(), "{what}: {why:?}");
        let why = answer.reason().unwrap();
        assert!(why.contains("the message was not typed"), "{what}: {why}");
    }

    /// Claude Code has it on while its box waits for a text.
    #[test]
    fn several_lines_need_bracketed_paste_at_each_look() {
        for from in [1, 2] {
            let mut tab = Model::new(FakeClaude::default());
            tab.no_paste_from = Some(from);
            let answer = tab.send("one\ntwo");
            not_typed(answer, &tab, &from.to_string());
            // After the second look nobody knows whether the blank is gone.
            let why = [Why::TakesNothing, Why::KeepsBlank][from - 1];
            assert_eq!(answer, not(why));
            let back: &[u8] = if from == 1 { &[BACKSPACE] } else { TWO_BACK };
            assert_eq!(tab.writes, [blank(), back.into()]);
        }
    }

    #[test]
    fn a_key_of_someone_else_at_the_blank_stops_the_lines() {
        for after in [1, 2] {
            let mut tab = Model::new(FakeClaude::default());
            tab.other_after = Some(after);
            not_typed(tab.send("one\ntwo"), &tab, &after.to_string());
            assert_eq!(tab.writes.len(), after);
        }
    }

    #[test]
    fn a_question_or_a_lost_connection_at_the_blank_stops_the_lines() {
        let mut claude = FakeClaude::default();
        claude.asks_after_paste = true;
        let mut tab = Model::new(claude);
        not_typed(tab.send("one\ntwo"), &tab, "a question");
        assert_eq!(tab.writes, [blank()]);
        let mut tab = Model::new(FakeClaude::default());
        tab.broken_after = Some(1);
        let answer = tab.send("one\ntwo");
        not_typed(answer, &tab, "no answer");
        assert_eq!(answer, not(Why::LostFirst));
        assert_eq!(tab.writes, [blank()]);
    }

    /// That it put the draft aside shows the same.
    #[test]
    fn several_lines_behind_a_draft_need_no_blank() {
        let mut tab = Model::new(FakeClaude::with_draft("my draft"));
        assert_eq!(tab.send("one\ntwo"), Answer::Sent(Draft::Restored));
        let whole = input::paste("one\ntwo", true);
        assert_eq!(tab.writes, [CTRL_S.into(), whole, ENTER.into()]);
    }

    /// Return between letters is several lines too, but it stays a key.
    #[test]
    fn held_keys_of_several_lines_need_an_empty_box_and_a_sign() {
        let whom = For::ClaudeKeys { enter: false };
        for text in ["one\ntwo", "o\rb"] {
            let mut tab = Model::new(FakeClaude::default());
            assert_eq!(held(&mut tab, text, whom), Answer::Sent(Draft::None));
            assert_eq!(tab.writes[..2], [blank(), TWO_BACK.into()]);
            let as_keys = tab.writes[2..] == [b"o\rb".to_vec()];
            assert_eq!(as_keys, text == "o\rb", "{:?}", tab.writes);

            let mut tab = Model::new(FakeClaude::with_draft("my draft"));
            let answer = held(&mut tab, text, whom);
            assert!(tab.writes.is_empty(), "{text:?} {:?}", tab.writes);
            let why = answer.reason().unwrap();
            assert!(why.contains("draft") && why.contains("not typed"), "{why}");
            // The user can finish the draft.
            assert!(matches!(answer, Answer::Not { why, .. } if why.passes()));
        }
        // A key alone goes into any box.
        for text in ["\r", "\x1b[A", "one"] {
            let mut tab = Model::new(FakeClaude::with_draft("my draft"));
            assert_eq!(held(&mut tab, text, whom), Answer::Sent(Draft::None));
            assert_eq!(tab.writes, [text.as_bytes().to_vec()]);
        }
    }

    /// What the user typed right before is not on the screen yet.
    #[test]
    fn held_keys_of_several_lines_wait_for_the_last_keys_of_the_user() {
        let mut tab = Model::new(FakeClaude::default());
        tab.lag = Duration::from_millis(60);
        tab.user("ok");
        let whom = For::ClaudeKeys { enter: false };
        assert_eq!(held(&mut tab, "one\ntwo", whom), not(Why::HasDraft));
        assert!(tab.writes.is_empty());
        assert_eq!(tab.claude.draft(), "ok");
    }

    #[test]
    fn held_keys_of_several_lines_go_to_the_box_below_and_not_into_shell_mode() {
        let whom = For::ClaudeKeys { enter: false };
        let mut tab = Model::new(FakeClaude::default());
        tab.scrolled = 3;
        assert_eq!(held(&mut tab, "one\ntwo", whom), Answer::Sent(Draft::None));
        assert_eq!(tab.claude.draft(), "one\ntwo");
        let mut claude = FakeClaude::default();
        claude.shell = true;
        let mut tab = Model::new(claude);
        assert_eq!(held(&mut tab, "one\ntwo", whom), not(Why::ShellMode));
        assert!(tab.writes.is_empty());
    }

    /// In the first look the box is there, and in a later one another program.
    #[test]
    fn a_message_is_for_the_program_of_its_first_look() {
        for text in ["hi", "one\ntwo"] {
            for draft in ["", "my draft", "  "] {
                for look in 4..24 {
                    let (look, marks) = (look / 2, look % 2 == 0);
                    let mut tab = Model::new(FakeClaude::with_draft(draft));
                    tab.other_from = Some((look, marks));
                    let answer = tab.send(text);
                    let what = format!("{text:?} {draft:?} {look}: {answer:?} {:?}", tab.writes);
                    let typed = |keys: &[u8]| tab.writes.iter().any(|w| w == keys);
                    // The last look before the first key is the third one.
                    if look < 4 {
                        assert_eq!(answer, not(Why::Ended), "{what}");
                        assert!(tab.writes.is_empty(), "{what}");
                    }
                    assert!(!typed(text.as_bytes()), "typed as keys: {what}");
                    if typed(ENTER) {
                        assert!(tab.looks > 5, "{what}");
                    } else {
                        assert!(matches!(answer, Answer::Not { .. }), "{what}");
                    }
                }
            }
        }
    }

    /// Each look counts, also one between the first and the last.
    #[test]
    fn a_box_that_was_there_in_one_look_only_is_remembered() {
        let mut page = FakeClaude::default();
        page.page = true;
        let mut tab = Model::new(page);
        // At first only the report of an older one is there.
        tab.prompt = true;
        let shown = tab.time + QUIET / 2;
        tab.drawn.push((shown, FakeClaude::default()));
        // It is there in the third look.
        tab.other_from = Some((4, false));
        assert_eq!(tab.send("hi"), not(Why::Ended));
        assert!(tab.writes.is_empty(), "{:?}", tab.writes);
    }

    /// Also when it waits for the user meanwhile.
    #[test]
    fn a_message_is_for_the_same_program_in_all_tries() {
        let mut asks = FakeClaude::default();
        asks.question = true;
        let mut two = FakeClaude::with_draft("newer");
        two.stash = Some(("older".into(), false));
        let screen = |screen: &str| {
            let mut tab = Model::new(FakeClaude::default());
            tab.screen = Some(screen.into());
            tab
        };
        let no_paste = {
            let mut tab = Model::new(FakeClaude::default());
            tab.no_paste_from = Some(0);
            tab
        };
        let half = {
            let mut tab = screen("\x1b]7501;app=other-agent:state=idle\x07> ");
            tab.half = true;
            tab
        };
        let codex_asks = screen("\x1b]7501;app=codex:state=blocked\x07> ");
        let all = [
            Model::new(asks),
            Model::new(two),
            no_paste,
            codex_asks,
            half,
        ];
        for (n, mut tab) in all.into_iter().enumerate() {
            let message = message("one\ntwo");
            let first = try_now(&mut tab, &message);
            assert!(
                matches!(first, Answer::Not { why, .. } if why.passes()),
                "{n}"
            );
            // With and without the last report, and with a marked prompt.
            let report = "\x1b]7501;app=codex:state=done\x07> ";
            for (screen, prompt) in [("> ", false), ("> ", true), (report, true)] {
                (tab.screen, tab.prompt) = (Some(screen.into()), prompt);
                assert_eq!(try_now(&mut tab, &message), not(Why::Ended), "{n}");
            }
            assert!(tab.writes.is_empty(), "{n}: {:?}", tab.writes);
            // The next message is for the program that is there now.
            assert_eq!(tab.send("hi"), Answer::Sent(Draft::None), "{n}");
            assert_eq!(tab.writes, [&b"hi"[..], b"\r"]);
        }
    }

    /// A page covers its box, or only its report is there.
    #[test]
    fn a_program_without_a_box_is_remembered_too() {
        let page = || {
            let mut claude = FakeClaude::default();
            claude.page = true;
            Model::new(claude)
        };
        // Between two looks. Without a box one try has three.
        for look in 2..4 {
            for marks in [true, false] {
                let mut tab = page();
                tab.other_from = Some((look, marks));
                assert_eq!(tab.send("hi"), not(Why::Ended), "{look} {marks}");
                assert!(tab.writes.is_empty(), "{look}: {:?}", tab.writes);
            }
        }
        // Between two tries.
        let report = "\x1b]7501;app=claude-code:state=done\x07> ";
        let mut gone = page();
        gone.screen = Some(report.into());
        for mut tab in [page(), gone] {
            let message = message("hi");
            assert_eq!(try_now(&mut tab, &message), not(Why::NoBox));
            for (screen, prompt) in [("> ", false), ("> ", true), (report, true)] {
                (tab.screen, tab.prompt) = (Some(screen.into()), prompt);
                assert_eq!(try_now(&mut tab, &message), not(Why::Ended));
            }
            assert!(tab.writes.is_empty(), "{:?}", tab.writes);
            // The next message is for the program that is there now.
            assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
            assert_eq!(tab.writes, [&b"hi"[..], b"\r"]);
        }
    }

    /// The second answer can be another one, or none.
    #[test]
    fn one_answer_about_the_prompt_is_enough() {
        let mut page = FakeClaude::default();
        page.page = true;
        let mut tab = Model::new(page);
        let message = message("hi");
        assert_eq!(try_now(&mut tab, &message), not(Why::NoBox));
        tab.screen = Some("\x1b]7501;app=claude-code:state=done\x07> ".into());
        tab.prompts = vec![true, false];
        assert_eq!(try_now(&mut tab, &message), not(Why::Ended));
        assert!(tab.writes.is_empty(), "{:?}", tab.writes);
        // A message that has met nothing is for the program that is there.
        (tab.prompts, tab.prompt) = (Vec::new(), true);
        assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
    }

    /// Nobody can see then what became of the text.
    #[test]
    fn a_box_that_cannot_be_read_behind_the_text_leaves_it_open() {
        let unread = |mut tab: Model, what: &str| {
            let answer = tab.send("hi");
            assert_eq!(tab.writes, [input::paste("hi", true)], "{what}");
            let (why, outcome) = answer.not_sent().unwrap();
            assert_eq!(outcome, Outcome::Unknown, "{what}: {why}");
            assert!(why.contains("Enter was not pressed"), "{what}: {why}");
            assert!(!why.contains("is in the input box"), "{what}: {why}");
        };
        let open = || Model::new(FakeClaude::default());
        // The text is written after the third look.
        for marks in [true, false] {
            let mut tab = open();
            tab.other_from = Some((4, marks));
            unread(tab, "another program");
        }
        let mut tab = open();
        (tab.deaf_after, tab.no_paste_from) = (Some(0), Some(1));
        unread(tab, "without bracketed paste");
        // The box is still in view, and so is a prompt.
        let mut tab = open();
        tab.deaf_after = Some(0);
        tab.prompt = true;
        unread(tab, "at a prompt");
        // A box that shows something else is another matter.
        let mut tab = open();
        tab.deaf_after = Some(0);
        let answer = tab.send("hi");
        assert_eq!(answer, not(Why::NotShown));
        assert_eq!(answer.not_sent().unwrap().1, Outcome::NotDone);
    }

    /// The letters could be there by then, and a Backspace would take them.
    #[test]
    fn blanks_stay_while_letters_of_the_user_are_not_there() {
        for (seconds, want) in [
            (5, not(Why::NotDrawn)),
            (20, not(Why::NotDrawn)),
            (70, Answer::Sent(Draft::None)),
        ] {
            let mut claude = FakeClaude::with_draft("  ");
            claude.normal_mode = true;
            let mut tab = Model::new(claude);
            tab.user("dw");
            tab.time += Duration::from_secs(seconds);
            assert_eq!(tab.send("hi"), want, "{seconds}");
            assert_eq!(tab.writes.is_empty(), seconds < 60, "{seconds}");
        }
    }

    #[test]
    fn a_program_that_got_its_answer_gets_the_message_later() {
        let message = message("hi");
        let mut tab = Model::new(FakeClaude::default());
        tab.screen = Some("\x1b]7501;app=other-agent:state=blocked\x07> ".into());
        let answer = try_now(&mut tab, &message);
        assert!(matches!(answer, Answer::Not { why, .. } if why.passes()));
        tab.screen = Some("\x1b]7501;app=other-agent:state=idle\x07> ".into());
        assert_eq!(try_now(&mut tab, &message), Answer::Sent(Draft::None));
        assert_eq!(tab.writes, [&b"hi"[..], b"\r"]);
    }

    const SLOW: Duration = Duration::from_millis(300);

    /// What a look says is old when the answer took long.
    #[test]
    fn after_a_late_look_nothing_is_typed() {
        let without = For::ClaudeKeys { enter: false };
        for (text, draft, whom) in [
            ("hi", "", For::Anyone),
            ("hi", "my draft", For::Anyone),
            ("one\ntwo", "", For::Anyone),
            ("one\ntwo", "", without),
            ("ab", "", without),
        ] {
            let what = format!("{text:?} {draft:?} {whom:?}");
            let open = || Model::new(FakeClaude::with_draft(draft));
            let mut tab = open();
            tab.slow = (1..999, SLOW);
            let answer = held(&mut tab, text, whom);
            assert!(tab.writes.is_empty(), "{what}: {:?}", tab.writes);
            let why = answer.reason().unwrap();
            assert!(why.contains("the message was not typed"), "{what}: {why}");
            assert!(answer.passes(), "{what}");
            // One is made good by the next.
            for look in 1..12 {
                let mut tab = open();
                tab.slow = (look..look + 1, SLOW);
                let answer = held(&mut tab, text, whom);
                assert!(
                    matches!(answer, Answer::Sent(_)),
                    "{what} {look}: {answer:?}"
                );
            }
            // From the first key on: the text needs a new look, and so does Enter.
            let mut tab = open();
            held(&mut tab, text, whom);
            for look in 2..tab.looks {
                let mut tab = open();
                tab.slow = (look..999, SLOW);
                let answer = held(&mut tab, text, whom);
                for (keys, last) in tab.writes.iter().zip(&tab.looked) {
                    let shown = String::from_utf8_lossy(keys);
                    let ours = shown.contains(&text[..2]) || keys == ENTER;
                    assert!(!ours || *last < look, "{what} {look}: {shown:?}");
                }
                let entered = tab.writes.iter().any(|w| w == ENTER);
                let sent = matches!(answer, Answer::Sent(_));
                let first = tab.writes.first().is_some_and(|w| w == CTRL_S);
                assert!(!first || !answer.passes(), "{what} {look}: {answer:?}");
                assert_eq!(
                    entered || whom == without && tab.claude.text == text,
                    sent,
                    "{what} {look}: {answer:?}"
                );
            }
        }
    }

    #[test]
    fn a_text_gets_no_enter_when_the_program_has_turned_bracketed_paste_off() {
        for (draft, from) in [("", 1), ("my draft", 2)] {
            let mut tab = Model::new(FakeClaude::with_draft(draft));
            tab.no_paste_from = Some(from);
            let answer = tab.send("hi");
            assert!(tab.claude.sent.is_empty(), "{answer:?}");
            let why = answer.reason().unwrap();
            assert!(why.contains("Enter was not pressed"), "{why}");
        }
    }

    #[test]
    fn behind_a_draft_nothing_is_typed_when_bracketed_paste_is_off() {
        for text in ["hi", "one\ntwo"] {
            let mut tab = Model::new(FakeClaude::with_draft("my draft"));
            tab.no_paste_from = Some(1);
            let answer = tab.send(text);
            assert_eq!(tab.writes, [CTRL_S]);
            let why = answer.reason().unwrap();
            assert!(why.contains("the message was not typed"), "{why}");
            assert!(why.contains("Ctrl+S brings it back"), "{why}");
        }
    }

    /// Otherwise it stands before what the user types next.
    #[test]
    fn a_blank_that_is_shown_too_late_is_removed() {
        let mut tab = Model::new(FakeClaude::default());
        tab.lag = Duration::from_secs(9);
        not_typed(tab.send("one\ntwo"), &tab, "late");
        assert_eq!(tab.writes, [blank(), vec![BACKSPACE]]);
        assert_eq!(tab.claude.text, "");
        // Not when it could be a letter of someone else, or an answer. Nobody
        // knows when there is no answer, or when the Backspaces do nothing.
        for why in [
            Why::OtherFirst,
            Why::QuestionFirst,
            Why::LostFirst,
            Why::KeepsBlank,
        ] {
            assert!(why.text().contains("a blank"), "{}", why.text());
        }
    }

    /// They came through another client, and the program was slow to draw that.
    #[test]
    fn a_draft_that_is_shown_too_late_keeps_all_its_letters() {
        for draft in ["ok", "a\nb\nc\nd\ne\nf"] {
            for whom in [For::Anyone, For::ClaudeKeys { enter: false }] {
                let mut tab = Model::new(FakeClaude::default());
                tab.lag = Duration::from_millis(400);
                tab.other(&format!("\x1b[200~{draft}\x1b[201~"));
                let what = format!("{draft:?} {whom:?}");
                not_typed(held(&mut tab, "one\ntwo", whom), &tab, &what);
                assert_eq!(tab.claude.draft(), draft, "{what}");
            }
        }
    }

    /// Which texts without Enter get a look when Claude Code runs already.
    #[test]
    fn only_several_lines_for_an_empty_box_need_a_sign() {
        let asks = {
            let mut claude = FakeClaude::default();
            claude.question = true;
            claude
        };
        let shell = {
            let mut claude = FakeClaude::default();
            claude.shell = true;
            claude
        };
        let other = {
            let mut claude = FakeClaude::default();
            claude.app = "codex";
            claude
        };
        for (claude, scrolled, text, want) in [
            (FakeClaude::default(), 0, "one\ntwo", true),
            (FakeClaude::with_draft("  "), 0, "one\ntwo", true),
            (FakeClaude::default(), 0, "2\r", true),
            // The box is below what the user looks at.
            (FakeClaude::default(), 3, "one\ntwo", true),
            (FakeClaude::default(), 0, "one", false),
            (FakeClaude::default(), 0, "\r", false),
            (FakeClaude::default(), 0, "\x1b[A", false),
            (FakeClaude::with_draft("my draft"), 0, "one\ntwo", false),
            (FakeClaude::with_draft("\n"), 0, "one\ntwo", false),
            (asks, 0, "2\r", false),
            (shell, 0, "one\ntwo", false),
            (other, 0, "one\ntwo", false),
        ] {
            let what = format!("{} {:?} {scrolled} {text:?}", claude.app, claude.draft());
            let mut tab = Model::new(claude);
            tab.scrolled = scrolled;
            let now = tab.look().unwrap();
            let writes = steps(text, false, false, &now);
            assert_eq!(needs_sign(text, &writes, &now), want, "{what}");
        }
        // A page over the box, or an older report.
        for paste in [true, false] {
            let mut page = FakeClaude::default();
            page.page = true;
            let mut older = Model::new(FakeClaude::default());
            let report = "\x1b]7501;app=claude-code:state=done\x07\x1b[?2004h> ";
            older.screen = Some(report.into());
            for mut tab in [Model::new(page), older] {
                tab.no_paste_from = (!paste).then_some(0);
                let now = tab.look().unwrap();
                let writes = steps("one\ntwo", false, false, &now);
                assert_eq!(needs_sign("one\ntwo", &writes, &now), !paste);
                let writes = steps("one", false, false, &now);
                assert!(!needs_sign("one", &writes, &now));
                let answer = held(&mut tab, "one\ntwo", For::ClaudeKeys { enter: false });
                assert_eq!(answer, not(Why::NoBox));
                assert!(tab.writes.is_empty());
            }
        }
        // Without bracketed paste the box counts as not readable.
        for draft in ["", " ", "my draft"] {
            for (text, paste, want) in [
                ("one\ntwo", false, true),
                ("one\ntwo", true, true),
                ("one\rtwo", false, true),
                ("one", false, false),
                ("\r", false, false),
            ] {
                let mut tab = Model::new(FakeClaude::with_draft(draft));
                tab.no_paste_from = Some(0);
                let now = tab.look().unwrap();
                let writes = steps(text, paste, false, &now);
                let what = format!("{draft:?} {text:?} {paste}");
                assert_eq!(needs_sign(text, &writes, &now), want, "{what}");
                let answer = held(&mut tab, text, For::ClaudeKeys { enter: false });
                assert_eq!(answer, not(Why::NoBox), "{what}");
                assert!(tab.writes.is_empty(), "{what}");
            }
        }
    }

    /// Next to a mark a symbol is all that tells the two apart.
    #[test]
    fn a_mark_with_a_symbol_beside_it_is_not_the_message() {
        let mark = "[Pasted text #1 +5 lines]";
        for (seen, text, want) in [
            (mark.to_owned(), "a\nb\nc\nd\ne\nf", true),
            (format!("👍{mark}"), "a\nb\nc\nd\ne\nf", false),
            // The mark stands for the whole message, also for its symbol.
            (mark.to_owned(), "👍\nb\nc\nd\ne\nf", true),
            (format!("👍{mark}"), "👍\nb\nc\nd\ne\nf", false),
        ] {
            let mut claude = FakeClaude::default();
            claude.text = seen;
            let mut tab = Model::new(claude);
            let found = input_box::read(&tab.look().unwrap().screen).unwrap();
            assert_eq!(holds(&found, text), want, "{found:?}");
        }
    }

    #[test]
    fn a_stash_of_the_user_is_not_lost_when_the_box_is_empty() {
        let mut claude = FakeClaude::default();
        claude.stash = Some(("older".into(), false));
        let mut tab = Model::new(claude);
        assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
        assert_eq!(tab.claude.sent, ["hi"]);
        assert_eq!(tab.claude.draft(), "older");
        assert_eq!(tab.claude.stash_keys, 0);
    }

    #[test]
    fn when_it_is_not_safe_no_key_is_pressed() {
        let mut two = FakeClaude::with_draft("newer");
        two.stash = Some(("older".into(), false));
        let mut question = FakeClaude::with_draft("abc");
        question.question = true;
        let mut shell = FakeClaude::default();
        shell.shell = true;
        let mut below = two.clone();
        below.inline = true;
        for (claude, why) in [
            (two, Why::TwoDrafts),
            (below, Why::TwoDrafts),
            (question, Why::Question),
            (shell, Why::ShellMode),
        ] {
            let mut tab = Model::new(claude);
            assert_eq!(tab.send("hi"), not(why));
            assert!(tab.writes.is_empty(), "{why:?}: {:?}", tab.writes);
            assert!(why.passes(), "{why:?}");
        }
        let mut tab = Model::new(FakeClaude::default());
        tab.screen = Some("\x1b]7501;app=claude-code:state=idle\x07 1. Yes".into());
        assert_eq!(tab.send("hi"), not(Why::NoBox));
        assert!(tab.writes.is_empty() && Why::NoBox.passes());
    }

    /// It covers the row that says "draft stashed".
    #[test]
    fn a_draft_with_an_open_menu_is_left_alone() {
        for inline in [false, true] {
            let mut claude = FakeClaude::with_draft("/co");
            claude.inline = inline;
            claude.stash = Some(("older".into(), false));
            let mut tab = Model::new(claude);
            assert_eq!(tab.send("hi"), not(Why::Menu));
            assert!(tab.writes.is_empty() && Why::Menu.passes());
            // Closed, and nothing is stashed.
            tab.claude.menu_closed = true;
            tab.claude.stash = None;
            tab.user("");
            assert_eq!(tab.send("hi"), Answer::Sent(Draft::Restored));
            assert_eq!(tab.claude.draft(), "/co");
        }
    }

    #[test]
    fn a_message_that_opens_a_menu_is_sent() {
        for text in ["/help", "look at @src/del"] {
            for inline in [false, true] {
                for draft in ["", "my draft"] {
                    let mut claude = FakeClaude::with_draft(draft);
                    claude.inline = inline;
                    let mut tab = Model::new(claude);
                    assert!(matches!(tab.send(text), Answer::Sent(_)), "{text}, {draft}");
                    assert_eq!(tab.claude.sent, [text]);
                    assert_eq!(tab.claude.draft(), draft);
                }
            }
        }
    }

    /// The screen keeps only a part of it.
    #[test]
    fn an_emoji_of_several_parts_is_recognised() {
        let mut claude = FakeClaude::with_draft("my draft");
        claude.drops_joined = true;
        let mut tab = Model::new(claude);
        let text = "ok 👩\u{200d}💻 ⚠\u{fe0f} 🇹🇼 end";
        assert_eq!(tab.send(text), Answer::Sent(Draft::Restored));
        assert_eq!(tab.claude.sent, [text]);
    }

    /// Claude Code composes them. File names of macOS come in parts.
    #[test]
    fn a_letter_that_comes_in_parts_is_recognised() {
        let mut claude = FakeClaude::with_draft("my draft");
        claude.composes = true;
        let mut tab = Model::new(claude);
        assert_eq!(tab.send("cafe\u{301}"), Answer::Sent(Draft::Restored));
        assert_eq!(tab.claude.sent, ["caf\u{e9}"]);
    }

    #[test]
    fn when_ctrl_s_means_something_else_nothing_more_is_typed() {
        let mut claude = FakeClaude::with_draft("my draft");
        claude.other_ctrl_s = true;
        let mut tab = Model::new(claude);
        assert_eq!(tab.send("hi"), not_and_stashed(Why::NoStash));
        assert_eq!(tab.writes, [b"\x13"]);
        assert_eq!(tab.claude.draft(), "my draft");
        assert!(!Why::NoStash.passes());
    }

    /// A late message must not be stashed over the draft.
    #[test]
    fn a_message_that_does_not_appear_gets_no_enter_and_no_second_ctrl_s() {
        let mut claude = FakeClaude::with_draft("my draft");
        claude.ignores_paste = true;
        let mut tab = Model::new(claude);
        assert_eq!(tab.send("hi"), not_and_stashed(Why::NotShown));
        assert_eq!(tab.writes.len(), 2, "{:?}", tab.writes);
        assert!(tab.claude.stash.is_some());
        assert!(tab.claude.sent.is_empty());
    }

    #[test]
    fn a_question_that_comes_up_meanwhile_gets_no_enter() {
        let mut claude = FakeClaude::with_draft("my draft");
        claude.asks_after_paste = true;
        let mut tab = Model::new(claude);
        assert_eq!(tab.send("hi"), not_and_stashed(Why::QuestionCame));
        assert!(tab.claude.question);
        assert!(tab.claude.sent.is_empty());
        assert!(!Why::QuestionCame.passes());
        // Nobody else typed, so there was no Enter.
        assert_eq!(outcome(Why::QuestionCame), Outcome::NotDone);
        assert_eq!(outcome(Why::NotShown), Outcome::NotDone);
    }

    fn outcome(why: Why) -> Outcome {
        not(why).not_sent().expect("a reason").1
    }

    /// It can be about the message, when the other keys had an Enter.
    #[test]
    fn a_question_behind_keys_of_another_client_leaves_it_open() {
        let mut claude = FakeClaude::default();
        claude.asks_after_paste = true;
        let mut tab = Model::new(claude);
        tab.other_after = Some(1);
        assert_eq!(tab.send("hi"), not(Why::TypedBehind));
    }

    #[test]
    fn keys_of_another_client_stop_it_before_the_enter() {
        for (draft, writes, reason, known) in [
            ("", 1, Why::TypedBehind, Outcome::Unknown),
            ("my draft", 2, Why::TypedBehind, Outcome::Unknown),
            // Before the message was typed.
            ("my draft", 1, Why::OtherInput, Outcome::NotDone),
        ] {
            let mut tab = Model::new(FakeClaude::with_draft(draft));
            tab.other_after = Some(writes);
            let Answer::Not { why, stashed, .. } = tab.send("hi") else {
                panic!("sent");
            };
            assert_eq!((why, stashed), (reason, !draft.is_empty()));
            assert_eq!(outcome(why), known);
            assert!(tab.claude.sent.is_empty());
        }
    }

    #[test]
    fn a_draft_that_does_not_come_back_gets_one_more_ctrl_s() {
        let mut claude = FakeClaude::with_draft("my draft");
        claude.keeps_stash = true;
        let mut tab = Model::new(claude);
        assert_eq!(tab.send("hi"), Answer::Sent(Draft::Restored));
        assert_eq!(tab.claude.sent, ["hi"]);
        assert_eq!(tab.claude.draft(), "my draft");
        assert_eq!(tab.claude.stash_keys, 2);
    }

    #[test]
    fn an_enter_that_is_not_taken_is_said_and_not_repeated() {
        for (draft, stashed) in [("", false), ("my draft", true)] {
            let mut claude = FakeClaude::with_draft(draft);
            claude.ignores_enter = true;
            let mut tab = Model::new(claude);
            let why = Why::StillThere;
            let answer = tab.send("hi");
            assert_eq!(
                answer,
                Answer::Not {
                    stage: Stage::Entered,
                    why,
                    stashed
                }
            );
            // Claude Code can still take it.
            let (_, outcome) = answer.not_sent().expect("a reason");
            assert_eq!(outcome, Outcome::Unknown);
            assert_eq!(tab.claude.draft(), "hi");
            assert_eq!(tab.writes.last().map(Vec::as_slice), Some(&b"\r"[..]));
            assert!(tab.writes.len() <= 3, "{:?}", tab.writes);
        }
    }

    #[test]
    fn a_sender_that_is_gone_takes_its_message_with_it() {
        let mut tab = Model::new(FakeClaude::with_draft("my draft"));
        let message = message("hi");
        message.call.gone.store(true, Ordering::SeqCst);
        assert_eq!(try_now(&mut tab, &message), not(Why::Gone));
        assert!(tab.writes.is_empty());
    }

    #[test]
    fn a_sender_that_leaves_before_the_first_key_takes_its_message_with_it() {
        for draft in ["", "my draft"] {
            let mut tab = Model::new(FakeClaude::with_draft(draft));
            let message = message("hi");
            tab.leaves = Some(Arc::clone(&message.call.gone));
            assert_eq!(try_now(&mut tab, &message), not(Why::Gone));
            assert!(tab.writes.is_empty(), "{:?}", tab.writes);
        }
    }

    #[test]
    fn without_an_answer_nothing_is_typed() {
        let mut tab = Model::new(FakeClaude::default());
        tab.broken_after = Some(0);
        assert_eq!(tab.send("hi"), not(Why::NoAnswer));
        assert!(tab.writes.is_empty());
        // After Ctrl+S the message is still not typed, after paste it is InBox,
        // and after Enter nobody knows.
        for (writes, stage, why) in [
            (1, Stage::Prepared { clean: false }, Why::NoAnswer),
            (2, Stage::InBox, Why::Unknown),
            (3, Stage::Entered, Why::Unknown),
        ] {
            let mut tab = Model::new(FakeClaude::with_draft("my draft"));
            tab.broken_after = Some(writes);
            assert_eq!(
                tab.send("hi"),
                Answer::Not {
                    stage,
                    why,
                    stashed: true,
                },
                "{writes}"
            );
        }
    }

    #[test]
    fn another_agent_gets_text_only_behind_an_enter() {
        let other = |state: &str| {
            let mut tab = Model::new(FakeClaude::default());
            tab.screen = Some(format!("\x1b]7501;app=other-agent:state={state}\x07> "));
            tab
        };
        let mut tab = other("idle");
        assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
        assert_eq!(tab.writes, [&b"hi"[..], b"\r"]);

        // The text (InBox), or its Enter (Entered), can have arrived.
        for (write, stage) in [(1, Stage::InBox), (2, Stage::Entered)] {
            let mut tab = other("idle");
            tab.lost_write = Some(write);
            assert_eq!(
                tab.send("hi"),
                Answer::Not {
                    stage,
                    why: Why::Unknown,
                    stashed: false,
                },
                "{write}"
            );
            assert_eq!(tab.writes.len(), write);
        }

        let mut tab = other("idle");
        tab.half = true;
        assert_eq!(tab.send("hi"), not(Why::HalfWritten));
        assert!(tab.writes.is_empty() && Why::HalfWritten.passes());

        let mut tab = other("blocked");
        assert_eq!(tab.send("hi"), not(Why::Question));
        assert!(tab.writes.is_empty());
    }

    #[test]
    fn a_shell_gets_its_text_as_before() {
        let mut tab = Model::new(FakeClaude::default());
        tab.screen = Some("$ ec".into());
        tab.half = true;
        assert_eq!(tab.send("ho hi"), Answer::Sent(Draft::None));
        assert_eq!(tab.writes, [&b"ho hi"[..], b"\r"]);
    }

    /// Its last report can still be there.
    #[test]
    fn a_shell_after_an_agent_has_ended_gets_its_text() {
        for app in ["claude-code", "codex"] {
            let mut tab = Model::new(FakeClaude::default());
            tab.screen = Some(format!("\x1b]7501;app={app}:state=done\x07$ "));
            (tab.prompt, tab.half) = (true, true);
            assert_eq!(tab.send("ls"), Answer::Sent(Draft::None));
            assert_eq!(tab.writes, [&b"ls"[..], b"\r"]);
        }
    }

    #[test]
    fn a_text_for_claude_alone_never_goes_into_a_shell_or_another_agent() {
        let report = |app: &str| format!("\x1b]7501;app={app}:state=done\x07$ ");
        let asked = "\x1b]7501;app=claude-code:state=blocked\x07$ ".to_owned();
        for (screen, prompt) in [
            ("$ ".to_owned(), true),
            ("$ ".to_owned(), false),
            (report("claude-code"), true),
            (asked, true),
            (report("codex"), true),
            (report("codex"), false),
        ] {
            for whom in [For::Claude, KEYS] {
                let mut tab = Model::new(FakeClaude::default());
                (tab.screen, tab.prompt) = (Some(screen.clone()), prompt);
                let answer = held(&mut tab, "ls", whom);
                assert_eq!(answer, not(Why::Ended), "{screen:?} {prompt} {whom:?}");
                assert!(tab.writes.is_empty() && !Why::Ended.passes());
            }
        }
        let mut tab = Model::new(FakeClaude::with_draft("my draft"));
        let answer = held(&mut tab, "hi", For::Claude);
        assert_eq!(answer, Answer::Sent(Draft::Restored));
        assert_eq!(tab.claude.sent, ["hi"]);
    }

    #[test]
    fn keys_that_waited_need_an_input_box() {
        let mut asks = FakeClaude::default();
        asks.question = true;
        let mut page = FakeClaude::default();
        page.page = true;
        for (claude, why) in [(asks, Why::Question), (page, Why::NoBox)] {
            for text in ["", "1", "\x1b"] {
                let mut tab = Model::new(claude.clone());
                assert_eq!(held(&mut tab, text, KEYS), not(why));
                assert!(tab.writes.is_empty() && why.passes());
            }
        }
        let mut tab = Model::new(FakeClaude::default());
        let without = For::ClaudeKeys { enter: false };
        assert_eq!(held(&mut tab, "ab", without), Answer::Sent(Draft::None));
        assert_eq!(held(&mut tab, "", KEYS), Answer::Sent(Draft::None));
        assert_eq!(tab.writes, [&b"ab"[..], b"\r"]);
        assert_eq!(tab.claude.sent, ["ab"]);
    }

    /// How long it was looked at, and what came of it.
    fn outlives(tab: &mut Model, worked: bool) -> (Duration, Result<(), Why>) {
        let start = tab.time;
        let answer = outlived(tab, For::Claude, worked, start + Duration::from_secs(10));
        assert!(tab.writes.is_empty());
        (tab.time - start, answer)
    }

    #[test]
    fn a_claude_that_begins_to_work_has_outlived_the_text_before() {
        let mut claude = FakeClaude::default();
        claude.working = true;
        let mut tab = Model::new(claude);
        assert_eq!(outlives(&mut tab, false), (Duration::ZERO, Ok(())));
        // It did so before, which says nothing.
        assert_eq!(outlives(&mut tab, true), (STAYS, Ok(())));
        let mut tab = Model::new(FakeClaude::with_draft("my draft"));
        assert_eq!(outlives(&mut tab, false), (STAYS, Ok(())));
    }

    /// Tries until it is over, and says what the text knows of the work before.
    fn note_of(tab: &mut Model, text: &str, whom: For) -> (Answer, bool) {
        let message = Message {
            whom,
            ..message(text)
        };
        for _ in 0..20 {
            let answer = try_now(tab, &message);
            if !matches!(answer, Answer::Not { why, .. } if why.passes()) {
                return (answer, worked(&message.call));
            }
            tab.time += NEXT_TRY;
        }
        panic!("{text:?} is tried again and again");
    }

    /// Claude Code begins to work in each look in turn (#326). Before the Enter
    /// it is no sign that it has outlived the text, and after it, it is one.
    #[test]
    fn only_work_that_begins_after_the_enter_is_a_sign_of_life() {
        let keys = For::ClaudeKeys { enter: false };
        for (text, whom) in [("exit", For::Claude), ("", KEYS), ("\x04", keys)] {
            for asks in [false, true] {
                let (mut before, mut after) = (0, 0);
                // While it asks, no text goes in, so it has to answer soon.
                for look in 1..=if asks { 3 } else { 9 } {
                    let what = format!("{text:?}, asks: {asks}, look {look}");
                    let mut claude = FakeClaude::default();
                    claude.question = asks;
                    if whom == KEYS {
                        claude.text = "exit".into();
                    }
                    let mut tab = Model::new(claude);
                    tab.works_from = Some(look);
                    let (answer, worked) = note_of(&mut tab, text, whom);
                    assert_eq!(answer, Answer::Sent(Draft::None), "{what}");
                    let last = tab.writes.len();
                    let early = tab.worked_after.is_some_and(|writes| writes < last);
                    assert_eq!(worked, early, "{what}");
                    *if early { &mut before } else { &mut after } += 1;
                    // Now it works in any case.
                    tab.works_from = Some(tab.looks + 1);
                    tab.writes.clear();
                    let waits = if early { STAYS } else { Duration::ZERO };
                    assert_eq!(outlives(&mut tab, worked), (waits, Ok(())), "{what}");
                }
                assert!(
                    before > 0 && (asks || after > 0),
                    "{text:?} {before} {after}"
                );
            }
        }
    }

    #[test]
    fn a_text_that_got_no_enter_says_nothing_about_the_work() {
        let mut ignores = FakeClaude::default();
        ignores.ignores_paste = true;
        let mut asks = FakeClaude::default();
        asks.asks_after_paste = true;
        for (claude, why) in [(ignores, Why::NotShown), (asks, Why::QuestionCame)] {
            let mut tab = Model::new(claude);
            assert_eq!(note_of(&mut tab, "hi", For::Claude), (not(why), true));
        }
        let mut tab = Model::new(FakeClaude::default());
        assert_eq!(
            note_of(&mut tab, "\x1b", For::Claude),
            (not(Why::NoText), true)
        );
        tab.broken_after = Some(0);
        assert_eq!(
            note_of(&mut tab, "hi", For::Claude),
            (not(Why::NoAnswer), true)
        );
    }

    /// A Claude Code that was at work before the text, and asks again and again:
    /// it is alive, and the next text waits until it has worked for a while.
    #[test]
    fn a_question_that_comes_back_delays_the_next_text_and_does_not_refuse_it() {
        let mut works = FakeClaude::default();
        works.working = true;
        let mut asks = works.clone();
        asks.question = true;
        let mut tab = Model::new(works.clone());
        let start = tab.time;
        let after = Duration::from_millis;
        for (at, claude) in [(500, &asks), (1500, &works), (3000, &asks), (4000, &works)] {
            tab.drawn.push((start + after(at), claude.clone()));
        }
        let (time, answer) = outlives(&mut tab, true);
        assert_eq!(answer, Ok(()));
        assert!(
            time >= after(4000) + STAYS && time <= after(4000) + STAYS + 2 * NEXT_TRY,
            "{time:?}"
        );
    }

    #[test]
    fn a_view_that_is_scrolled_up_goes_down_for_the_next_text() {
        let mut tab = Model::new(FakeClaude::default());
        tab.scrolled = 9;
        let (time, answer) = outlives(&mut tab, false);
        assert_eq!((answer, tab.scrolled), (Ok(()), 0));
        assert!(time <= STAYS + NEXT_TRY, "{time:?}");
        // A question is left as the user sees it.
        let mut asks = FakeClaude::default();
        asks.question = true;
        let mut tab = Model::new(asks);
        tab.scrolled = 9;
        assert_eq!(outlives(&mut tab, false).1, Err(Why::Question));
        assert_eq!(tab.scrolled, 9);
    }

    #[test]
    fn a_box_that_goes_has_to_stay_again() {
        let mut tab = Model::new(FakeClaude::default());
        let mut page = FakeClaude::default();
        page.page = true;
        let after = |ms| tab.time + Duration::from_millis(ms);
        let drawn = [(after(1000), page), (after(3000), FakeClaude::default())];
        tab.drawn.extend(drawn);
        let (time, answer) = outlives(&mut tab, false);
        assert_eq!(answer, Ok(()));
        assert!(time >= Duration::from_secs(5), "{time:?}");
    }

    #[test]
    fn a_claude_that_has_ended_or_shows_no_box_gets_no_other_text() {
        let gone = |screen: &str, prompt| {
            let mut tab = Model::new(FakeClaude::default());
            (tab.screen, tab.prompt) = (Some(screen.to_owned()), prompt);
            outlives(&mut tab, false)
        };
        let ended = (Duration::ZERO, Err(Why::Ended));
        assert_eq!(gone("$ ", false), ended);
        // The report of its last answer stays.
        assert_eq!(
            gone("\x1b]7501;app=claude-code:state=done\x07$ ", true),
            ended
        );
        let mut asks = FakeClaude::default();
        asks.question = true;
        let mut page = FakeClaude::default();
        page.page = true;
        for (claude, why) in [(asks, Why::Question), (page, Why::NoBox)] {
            let (time, answer) = outlives(&mut Model::new(claude), false);
            assert_eq!((time, answer), (Duration::from_secs(10), Err(why)));
        }
    }

    /// A pasted `/help` opens a page in the place of the box.
    #[test]
    fn a_box_that_is_gone_after_the_enter_is_said() {
        let mut claude = FakeClaude::with_draft("my draft");
        claude.opens_page = true;
        let mut tab = Model::new(claude);
        assert_eq!(tab.send("/help"), Answer::Sent(Draft::Unknown));
        assert_eq!(tab.claude.sent, ["/help"]);
        assert_eq!(tab.claude.stash_keys, 1);
    }

    /// The rest of a command has to fit into 15 s with the wait.
    #[test]
    fn the_longest_try_ends_in_time() {
        let mut claude = FakeClaude::with_draft("my draft");
        (claude.keeps_stash, claude.ignores_enter) = (true, true);
        let mut tab = Model::new(claude);
        let start = tab.time;
        tab.send("hi");
        assert!(tab.time - start < Duration::from_secs(6));
    }

    /// The sender has 15 s. After that it hears nothing of the message.
    #[test]
    fn a_try_that_starts_last_ends_before_the_sender_gives_up() {
        let mut claude = FakeClaude::with_draft("my draft");
        claude.keeps_stash = true;
        let mut tab = Model::new(claude);
        tab.lag = Duration::from_millis(1400);
        let start = tab.time;
        let answer = tab.send("hi");
        assert!(matches!(answer, Answer::Sent(_)), "{answer:?}");
        // The most that each look may take, and not only here.
        let looks = QUIET + SHOWS * 4 + BEFORE_ENTER + COMES_BACK * 2;
        assert!(tab.time - start <= looks);
        let all = WAITS + NEXT_TRY + looks;
        assert!(all < Duration::from_secs(14), "{all:?}");
    }

    /// The looks at blanks and at the sign have one end together.
    #[test]
    fn a_slow_box_with_blanks_ends_in_time_too() {
        for lag in [100, 450, 700, 1400, 9000] {
            for whom in [For::Anyone, For::ClaudeKeys { enter: false }] {
                let mut tab = Model::new(FakeClaude::with_draft("  "));
                tab.lag = Duration::from_millis(lag);
                let start = tab.time;
                let answer = held(&mut tab, "one\ntwo", whom);
                let most = QUIET * 2 + SHOWS * 3 + BEFORE_ENTER;
                assert!(tab.time - start <= most, "{lag} {whom:?} {answer:?}");
                assert_eq!(
                    matches!(answer, Answer::Sent(_)),
                    lag < 500,
                    "{lag} {answer:?}"
                );
            }
        }
    }

    #[test]
    fn keys_that_end_with_enter_are_not_half_written() {
        let after = |keys: &[&[u8]]| {
            keys.iter()
                .fold(false, |half, key| half_written_after(half, key))
        };
        assert!(!after(&[]));
        assert!(after(&[b"a"]));
        assert!(!after(&[b"a", b"\r"]));
        assert!(!after(&[b"a", b"\x1b[13u"]));
        assert!(after(&[b"a", b"\x1b\r"]), "a new line in the text");
        assert!(after(&[b"\x1b[200~a\r\x1b[201~"]));
        // ⌘V with a picture (#301): Codex and Antigravity get no letter.
        assert!(!after(&[b"\x1b[200~\x1b[201~"]));
        assert!(after(&[b"a", b"\x1b[200~\x1b[201~"]));
        assert!(!after(&[b"a", b"\x03"]), "Ctrl+C clears the line");
        assert!(!after(&[b"a", b"\x1b[99;5u"]));
        // They bring back what was typed before.
        for key in [
            &b"\x1b[A"[..],
            b"\x1bOA",
            b"\x1b[B",
            b"\x1bOB",
            b"\x10",
            b"\x0e",
            b"\x1b[112;5u",
            b"\x1b[110;5u",
        ] {
            assert!(after(&[key]), "{key:?}");
            assert!(!after(&[key, b"\r"]));
        }
        let why = not(Why::HalfWritten).reason().unwrap();
        assert!(why.contains("Enter or Ctrl+C"), "{why}");
        // Mouse and focus reports, Escape, page keys, Ctrl+L.
        for report in [
            &b"\x1b[<0;3;4M"[..],
            b"\x1b[M #$",
            b"\x1b[I",
            b"\x1b[O",
            b"\x1b",
            b"\x1b[C",
            b"\x1b[5~",
            b"\x0c",
        ] {
            assert!(after(&[b"a", report]));
            assert!(!after(&[b"a", b"\r", report]));
        }
    }

    #[test]
    fn background_handover_waits_for_scrolled_up_draft_and_stashed_draft() {
        let bg = |text: &str| Message {
            guard: TurnGuard {
                empty_only: true,
                before_send: None,
                handover: None,
            },
            ..message(text)
        };

        // 1. Scrolled up: waits with Why::ScrolledUp and never scrolls to bottom.
        let mut tab = Model::new(FakeClaude::default());
        tab.scrolled = 5;
        assert_eq!(try_now(&mut tab, &bg("hello")), not(Why::ScrolledUp));
        assert_eq!(tab.scrolled, 5, "background handover must not scroll");
        assert!(tab.writes.is_empty());

        // 2. Draft in box: waits with Why::HasDraft and never presses Ctrl+S.
        let mut c = FakeClaude::default();
        c.text = "wip".into();
        let mut tab = Model::new(c);
        assert_eq!(try_now(&mut tab, &bg("hello")), not(Why::HasDraft));
        assert!(
            tab.writes.is_empty(),
            "background handover must not press Ctrl+S: {:?}",
            tab.writes
        );

        // 3. Empty box beside a stashed draft: waits with Why::HasDraft and writes nothing.
        let mut c = FakeClaude::default();
        c.stash = Some(("old".into(), false));
        let mut tab = Model::new(c);
        assert_eq!(try_now(&mut tab, &bg("hello")), not(Why::HasDraft));
        assert!(tab.writes.is_empty());

        // 4. Empty box, no stash, not scrolled: delivers normally.
        let mut tab = Model::new(FakeClaude::default());
        assert_eq!(try_now(&mut tab, &bg("hello")), Answer::Sent(Draft::None));
        assert_eq!(tab.claude.sent, ["hello"]);

        // 5. Normal delivery stays unchanged: scrolls, stashes, and types beside a stash.
        let mut normal = Model::new(FakeClaude::default());
        normal.scrolled = 5;
        assert_eq!(normal.send("hello"), Answer::Sent(Draft::None));
        assert_eq!(normal.scrolled, 0);

        let mut c = FakeClaude::default();
        c.text = "wip".into();
        let mut normal_draft = Model::new(c);
        assert_eq!(normal_draft.send("hello"), Answer::Sent(Draft::Restored));
        assert_eq!(normal_draft.writes[0], CTRL_S);

        let mut c = FakeClaude::default();
        c.stash = Some(("old".into(), false));
        let mut normal_stashed = Model::new(c);
        assert_eq!(normal_stashed.send("hello"), Answer::Sent(Draft::None));
    }

    #[test]
    fn background_guard_rechecks_after_settling_before_first_byte() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_in = Arc::clone(&calls);
        let msg = Message {
            guard: TurnGuard {
                empty_only: true,
                before_send: Some(Arc::new(move |_| {
                    calls_in.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    Some(Why::Working)
                })),
                handover: None,
            },
            ..message("hello")
        };
        let mut tab = Model::new(FakeClaude::default());
        assert_eq!(try_now(&mut tab, &msg), not(Why::Working));
        assert!(
            calls.load(std::sync::atomic::Ordering::Acquire) >= 1,
            "before_send must run after settled() and before the first byte"
        );
        assert!(
            tab.writes.is_empty(),
            "must write nothing when guard refuses"
        );
        assert!(tab.claude.sent.is_empty());
    }

    #[test]
    fn handover_stamps_enter_before_write_returns_and_before_later_stop() {
        struct StopDuringEnter {
            inner: Model,
            marks: crate::turn_over::TurnMarks,
            stop_ns: u64,
            enter_seen_ns: u64,
        }
        impl Tab for StopDuringEnter {
            fn look(&mut self) -> io::Result<Now> {
                self.inner.look()
            }
            fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
                if bytes == ENTER {
                    // Simulate a Stop hook arriving while Enter's reply is still delayed.
                    std::thread::sleep(Duration::from_millis(2));
                    let t_stop = crate::turn_over::now_ns();
                    self.stop_ns = t_stop;
                    self.enter_seen_ns = self.marks.last_enter_ns();
                }
                self.inner.write(bytes)
            }
            fn pause(&mut self, pause: Duration) -> io::Result<()> {
                self.inner.pause(pause)
            }
            fn now(&self) -> Instant {
                self.inner.now()
            }
            fn half_written(&self) -> bool {
                self.inner.half_written()
            }
            fn last_keys(&self) -> LastKeys {
                self.inner.last_keys()
            }
            fn keys_are_drawn(&mut self) {
                self.inner.keys_are_drawn();
            }
            fn at_prompt(&mut self) -> bool {
                self.inner.at_prompt()
            }
            fn to_bottom(&mut self) {
                self.inner.to_bottom();
            }
        }

        let marks = crate::turn_over::TurnMarks::new();
        let handover = Handover::new_normal(marks.clone());
        let msg = Message {
            whom: For::Claude,
            guard: TurnGuard::from_handover(Arc::clone(&handover)),
            ..message("hello")
        };
        let mut tab = StopDuringEnter {
            inner: Model::new(FakeClaude::default()),
            marks: marks.clone(),
            stop_ns: 0,
            enter_seen_ns: 0,
        };
        assert_eq!(try_now(&mut tab, &msg), Answer::Sent(Draft::None));
        let enter_ns = handover.enter_sent_ns();
        assert!(enter_ns > 0, "Handover must stamp Enter before write");
        assert!(tab.stop_ns > 0, "Stop hook simulation must have run");
        assert!(
            enter_ns < tab.stop_ns,
            "Enter timestamp ({enter_ns}) must be strictly before Stop ({})",
            tab.stop_ns
        );
        assert_eq!(
            tab.enter_seen_ns, enter_ns,
            "TurnMarks must already carry Enter timestamp while Enter write is in flight"
        );
        assert_eq!(marks.last_enter_ns(), enter_ns);

        // Second message after the Stop (which followed Enter) goes through.
        let handover2 = Handover::new_normal(marks);
        let msg2 = Message {
            whom: For::Claude,
            guard: TurnGuard::from_handover(handover2),
            ..message("second")
        };
        assert_eq!(try_now(&mut tab, &msg2), Answer::Sent(Draft::None));
        assert_eq!(tab.inner.claude.sent, ["hello", "second"]);
    }

    #[test]
    fn replaced_claude_process_with_new_pid_or_start_time_gets_zero_bytes() {
        struct StubProc {
            start_ns: Option<u64>,
            pgid: Option<u32>,
            front_job: Option<u32>,
        }
        impl crate::turn_over::ProcEnv for StubProc {
            fn shell_pid(&self) -> Option<u32> {
                Some(10)
            }
            fn is_descendant(&self, _: u32, _: u32) -> bool {
                true
            }
            fn process_start_ns(&self, _: u32) -> Option<u64> {
                self.start_ns
            }
            fn process_pgid(&self, pid: u32) -> Option<u32> {
                if pid == 10 {
                    Some(10)
                } else {
                    self.pgid
                }
            }
            fn front_job(&self, _: u32) -> Option<u32> {
                self.front_job
            }
            fn is_inner(&self, _: u32, _: u32) -> Option<bool> {
                Some(false)
            }
            fn claude_session_status(&self, _: u32) -> Option<String> {
                Some("shell".to_owned())
            }
        }

        let confirmed = crate::turn_over::Confirmed {
            over: crate::turn_over::OverSign {
                t: 1,
                pid: 100,
                agent: "claude".to_owned(),
                kinds: vec!["shell".to_owned()],
            },
            start_ns: 1_000,
            second: crate::turn_over::SecondSign::ClaudeShell,
        };
        for (label, stub) in [
            (
                "unreadable start_ns",
                StubProc {
                    start_ns: None,
                    pgid: Some(100),
                    front_job: Some(100),
                },
            ),
            (
                "different foreground job",
                StubProc {
                    start_ns: Some(1_000),
                    pgid: Some(100),
                    front_job: Some(200),
                },
            ),
            (
                "reused pid with new start time",
                StubProc {
                    start_ns: Some(2_000),
                    pgid: Some(100),
                    front_job: Some(100),
                },
            ),
        ] {
            let env = Arc::new(stub);
            for state_tag in ["idle", "done", "working"] {
                let mut tab = Model::new(FakeClaude::default());
                let base = tab.claude.screen();
                tab.screen = Some(match state_tag {
                    "working" => base.replace("state=idle", "state=working"),
                    "done" => base.replace("state=idle", "state=done"),
                    _ => base,
                });
                let h = Handover::new_background(
                    1,
                    Program::Claude,
                    confirmed.clone(),
                    None,
                    None,
                    Some(10),
                    crate::turn_over::TurnMarks::new(),
                );
                let handover = Arc::new(Arc::try_unwrap(h).ok().unwrap().with_proc_env(
                    Arc::clone(&env) as Arc<dyn crate::turn_over::ProcEnv + Send + Sync>,
                ));
                let msg = Message {
                    whom: For::Claude,
                    guard: TurnGuard::from_handover(handover),
                    ..message("for claude A only")
                };
                assert_eq!(
                    try_now(&mut tab, &msg),
                    not(Why::Working),
                    "{label} ({state_tag}): must wait with Why::Working"
                );
                assert!(
                    tab.writes.is_empty(),
                    "{label} ({state_tag}): zero bytes written"
                );
            }
        }
    }

    #[test]
    fn background_handover_row1_retries_every_pre_write_refusal() {
        let confirmed = crate::turn_over::Confirmed {
            over: crate::turn_over::OverSign {
                t: 1,
                pid: 100,
                agent: "claude".to_owned(),
                kinds: vec!["shell".to_owned()],
            },
            start_ns: 1_000,
            second: crate::turn_over::SecondSign::ClaudeShell,
        };
        let bg_guard = || {
            let h = Handover::new_background(
                1,
                Program::Claude,
                confirmed.clone(),
                None,
                None,
                Some(10),
                crate::turn_over::TurnMarks::new(),
            );
            TurnGuard::from_handover(h)
        };

        // `Ended` while the terminal has NOT exited (wrong recipient / disappeared report)
        // maps to retryable Why::Working, never unclear Ended.
        let mut tab = Model::new(FakeClaude::default());
        tab.screen = Some("$ ".to_owned());
        tab.prompt = true;
        let msg = Message {
            whom: For::Claude,
            guard: bg_guard(),
            ..message("hi")
        };
        let answer = try_now(&mut tab, &msg);
        assert_eq!(answer, not(Why::Working));
        assert!(tab.writes.is_empty());
        assert!(!crate::msg_queue::is_unclear_delivery(answer));

        // Terminal actually exited -> stays Why::Ended.
        struct ExitedModel(Model);
        impl Tab for ExitedModel {
            fn look(&mut self) -> io::Result<Now> {
                let mut now = self.0.look()?;
                now.exit = Some(crate::terminal::ExitStatus::Code(0));
                Ok(now)
            }
            fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
                self.0.write(bytes)
            }
            fn pause(&mut self, pause: Duration) -> io::Result<()> {
                self.0.pause(pause)
            }
            fn now(&self) -> Instant {
                self.0.now()
            }
            fn half_written(&self) -> bool {
                self.0.half_written()
            }
            fn at_prompt(&mut self) -> bool {
                self.0.at_prompt()
            }
            fn to_bottom(&mut self) {
                self.0.to_bottom();
            }
        }
        let mut exited = ExitedModel(Model::new(FakeClaude::default()));
        let msg = Message {
            whom: For::Claude,
            guard: bg_guard(),
            ..message("hi")
        };
        assert_eq!(try_now(&mut exited, &msg), not(Why::Ended));

        // Empty text -> stays Why::NoText.
        let mut tab = Model::new(FakeClaude::default());
        let msg = Message {
            whom: For::Claude,
            guard: bg_guard(),
            ..message("   ")
        };
        assert_eq!(try_now(&mut tab, &msg), not(Why::NoText));

        // Withdrawn message -> stays Why::Gone.
        let mut tab = Model::new(FakeClaude::default());
        let msg = Message {
            whom: For::Claude,
            guard: bg_guard(),
            ..message("hi")
        };
        msg.call.gone.store(true, Ordering::SeqCst);
        assert_eq!(try_now(&mut tab, &msg), not(Why::Gone));
    }

    #[test]
    fn message_for_agent_never_falls_back_to_shell_when_app_report_is_gone() {
        for whom in [
            For::Claude,
            For::Agent(Program::Agy),
            For::Agent(Program::Codex),
        ] {
            let mut tab = Model::new(FakeClaude::default());
            tab.screen = Some("$ ".to_owned());
            tab.prompt = true;
            let msg = Message {
                whom,
                ..message("echo PWNED")
            };
            assert_eq!(
                try_now(&mut tab, &msg),
                not(Why::Ended),
                "message for {whom:?} must not fall back to shell"
            );
            assert!(
                tab.writes.is_empty(),
                "shell must receive zero bytes for {whom:?}: {:?}",
                tab.writes
            );
        }
    }
}
