//! The way of typing into an agent whose input box can only be read. It has no
//! stash, so a text in the box stops the message. Each such agent is one entry
//! of [`AGENTS`]. The rules are in `docs/message-and-draft.md`.
//!
//! Claude Code has a way of its own: a draft is put aside there.

use super::{
    agy, asks, codex, final_look, is_several_lines, letters, look, may_arrive, note_work, question,
    remember, steps, until_now, write_to_submit, Course, Draft, For, LastLook, Message, ProcCheck,
    ProcIdentity, Recipient, Tab, Why, BEFORE_ENTER, ENTER, QUIET, SHOWS,
};
use crate::input;
use crate::input_box::Content;
use crate::last_keys::{Drawn, LastKeys};
use crate::terminal::Snapshot;
use crate::transport::{Now, Steps};
use crate::Program;
use std::ffi::{c_char, c_int};
use std::io;
use std::time::{Duration, Instant};

/// What the shared way has to know of an agent.
pub(crate) struct Agent {
    /// The one its report names.
    pub(crate) program: Program,
    /// The names that its process can have, to know it before its first report.
    pub(crate) names: &'static [&'static [u8]],
    /// The programs that can start it and stay in front, as `node` for an
    /// install with npm.
    pub(crate) wrappers: &'static [&'static [u8]],
    /// What is in the box. `None` when nobody can tell.
    pub(crate) read: fn(&Snapshot) -> Option<Content>,
    /// Whether the box holds this pasted text and nothing else, also when the
    /// agent shows a mark for a long paste.
    pub(crate) holds: fn(&Snapshot, &str) -> bool,
    /// Why a message cannot be typed as it is.
    pub(crate) refuses: fn(&str) -> Option<Why>,
    /// What is pasted for a message.
    pub(crate) pasted: fn(&str) -> String,
    /// What else on the screen stops the Enter.
    pub(crate) hindrance: fn(&Snapshot) -> Option<Why>,
}

pub(crate) const AGENTS: &[Agent] = &[agy::AGY, codex::CODEX];

impl Agent {
    /// Whether the report of this look is its own.
    pub(crate) fn reports(&self, now: &Now) -> bool {
        let status = now.status.as_ref();
        let app = status.and_then(|status| status.app.as_deref());
        Program::from_app(app) == self.program
    }
}

/// The one of `agents` whose report this look has.
pub(crate) fn of(agents: &'static [Agent], now: &Now) -> Option<&'static Agent> {
    agents.iter().find(|agent| agent.reports(now))
}

/// What runs in front of the terminal of a shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Front {
    /// The foreground process is a shell (not an agent).
    Shell,
    /// The foreground process is a recognized reporting agent (directly or
    /// under a recognized wrapper for that agent).
    Agent(Program),
    /// A non-shell foreground process runs whose name is not recognized
    /// (for example a wrapper, renamed binary, or test stand-in).
    Other,
    /// The foreground job cannot be determined or the process has ended.
    Unknown,
}

/// Whether a foreground process name is an interactive shell, reusing
/// `rush_bridge::SHIM_NAMES` plus common POSIX/login shells.
pub(crate) fn is_shell_name(name: &[u8]) -> bool {
    let Ok(name) = std::str::from_utf8(name) else {
        return false;
    };
    let name = name.strip_prefix('-').unwrap_or(name);
    crate::rush_bridge::SHIM_NAMES.contains(&name)
        || matches!(
            name,
            "fish" | "dash" | "csh" | "tcsh" | "ksh" | "nu" | "login"
        )
}

/// Matches `leader_name` (and its group `members` if it is a wrapper) against
/// `agents`.
fn match_agent(agents: &'static [Agent], group: u32, leader_name: &[u8]) -> Option<&'static Agent> {
    let is = |agent: &&Agent, name: &[u8]| agent.names.contains(&name);
    agents
        .iter()
        .find(|agent| is(agent, leader_name))
        .or_else(|| {
            let below = |agent: &&Agent| {
                let wraps = agent.wrappers.contains(&leader_name);
                let mut names = wraps.then(|| members(group)).into_iter().flatten();
                names.any(|member| name(member).is_some_and(|name| is(agent, &name)))
            };
            agents.iter().find(below)
        })
}

/// Classifies the foreground process of `shell`.
pub(crate) fn front(agents: &'static [Agent], shell: Option<u32>) -> Front {
    let Some(shell_info) = shell.and_then(process) else {
        return Front::Unknown;
    };
    let group = shell_info.e_tpgid;
    if group == 0 {
        return Front::Unknown;
    }
    let Some(leader_name) = name(group) else {
        return Front::Unknown;
    };
    if is_shell_name(&leader_name) {
        return Front::Shell;
    }
    match match_agent(agents, group, &leader_name) {
        Some(found) => Front::Agent(found.program),
        None => Front::Other,
    }
}

/// The one of `agents` that runs in front of the terminal of this shell. It
/// tells before the first report, where a question can be on the screen.
pub(crate) fn in_front(agents: &'static [Agent], shell: Option<u32>) -> Option<&'static Agent> {
    let group = shell.and_then(process)?.e_tpgid;
    if group == 0 {
        return None;
    }
    let leader_name = name(group)?;
    match_agent(agents, group, &leader_name)
}

/// Whether the one of [`in_front`] is known only as a program below a wrapper.
pub(crate) fn wrapped(agents: &'static [Agent], shell: Option<u32>) -> bool {
    let front = shell.and_then(process).map(|shell| shell.e_tpgid);
    let leader = front.and_then(name);
    in_front(agents, shell).is_some_and(|agent| {
        let named = |leader: &Vec<u8>| agent.names.contains(&leader.as_slice());
        !leader.as_ref().is_some_and(named)
    })
}

/// The job that has the terminal of this shell, as a report names its sender:
/// 0 for the shell itself.
pub(crate) fn front_job(shell: Option<u32>) -> Option<u32> {
    let shell = shell.and_then(process)?;
    let group = shell.e_tpgid;
    (group != 0).then_some(if group == shell.pbi_pgid { 0 } else { group })
}

fn name(pid: u32) -> Option<Vec<u8>> {
    let process = process(pid)?;
    let letters = process.pbi_name.iter().take_while(|&&c| c != 0);
    Some(letters.map(|&c: &c_char| c as u8).collect())
}

/// The processes of a group.
fn members(group: u32) -> Vec<u32> {
    let mut members = [0 as libc::pid_t; 256];
    let size = size_of_val(&members) as c_int;
    // SAFETY: the size given is that of the buffer.
    let count =
        unsafe { libc::proc_listpgrppids(group as libc::pid_t, members.as_mut_ptr().cast(), size) };
    let count = usize::try_from(count).unwrap_or(0).min(members.len());
    let members = members[..count].iter();
    members.filter_map(|&pid| u32::try_from(pid).ok()).collect()
}

fn process(pid: u32) -> Option<libc::proc_bsdinfo> {
    let pid = c_int::try_from(pid).ok()?;
    let size = size_of::<libc::proc_bsdinfo>() as c_int;
    // SAFETY: an all-zero `proc_bsdinfo` is valid, and its size is passed.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let at = (&raw mut info).cast();
        let read = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, at, size);
        (read == size).then_some(info)
    }
}

/// Identity `(pid, start_ns)` of `pid` from `proc_pidinfo`.
pub(crate) fn proc_identity(pid: u32) -> Option<ProcIdentity> {
    let info = process(pid)?;
    let start_ns = info
        .pbi_start_tvsec
        .checked_mul(1_000_000_000)?
        .checked_add(info.pbi_start_tvusec.checked_mul(1_000)?)?;
    Some(ProcIdentity { pid, start_ns })
}

/// Identity `(pid, start_ns)` of the foreground process group leader of `shell`.
pub(crate) fn front_proc(shell: Option<u32>) -> Option<ProcIdentity> {
    let shell_info = process(shell?)?;
    let group = shell_info.e_tpgid;
    if group == 0 {
        return None;
    }
    proc_identity(group)
}

fn proc_state(pid: u32) -> Result<libc::proc_bsdinfo, ProcCheck> {
    let Ok(pid_i) = c_int::try_from(pid) else {
        return Err(ProcCheck::Ended);
    };
    let size = size_of::<libc::proc_bsdinfo>() as c_int;
    // SAFETY: an all-zero `proc_bsdinfo` is valid, and its size is passed.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let at = (&raw mut info).cast();
        let read = libc::proc_pidinfo(pid_i, libc::PROC_PIDTBSDINFO, 0, at, size);
        if read == size {
            return Ok(info);
        }
        let err = io::Error::last_os_error().raw_os_error();
        if err == Some(libc::ESRCH) {
            Err(ProcCheck::Ended)
        } else {
            Err(ProcCheck::Wait)
        }
    }
}

fn start_ns_of(info: &libc::proc_bsdinfo) -> Option<u64> {
    info.pbi_start_tvsec
        .checked_mul(1_000_000_000)?
        .checked_add(info.pbi_start_tvusec.checked_mul(1_000)?)
}

/// Verifies that `expected` is still alive with the same start time and owns
/// the foreground of `shell`. Unreadable processes and other foreground jobs
/// while `expected` lives return `Wait`, never `Ended`.
pub(crate) fn check_front_proc(shell: Option<u32>, expected: ProcIdentity) -> ProcCheck {
    let Some(shell) = shell else {
        return ProcCheck::Wait;
    };
    let shell_info = match proc_state(shell) {
        Ok(info) => info,
        Err(check) => return check,
    };
    let info = match proc_state(expected.pid) {
        Ok(info) => info,
        Err(check) => return check,
    };
    if start_ns_of(&info) != Some(expected.start_ns) {
        return ProcCheck::Ended;
    }
    if shell_info.e_tpgid == 0 {
        return ProcCheck::Wait;
    }
    if info.pbi_pgid == shell_info.e_tpgid {
        ProcCheck::Same
    } else {
        ProcCheck::Wait
    }
}

/// Verifies that the tab's shell process `expected` is still alive and owns
/// the foreground of its own terminal.
pub(crate) fn check_shell_proc(shell: Option<u32>, expected: ProcIdentity) -> ProcCheck {
    let Some(shell) = shell else {
        return ProcCheck::Wait;
    };
    if shell != expected.pid {
        return ProcCheck::Ended;
    }
    let info = match proc_state(shell) {
        Ok(info) => info,
        Err(check) => return check,
    };
    if start_ns_of(&info) != Some(expected.start_ns) {
        return ProcCheck::Ended;
    }
    if info.e_tpgid == 0 {
        return ProcCheck::Wait;
    }
    if info.e_tpgid == info.pbi_pgid {
        ProcCheck::Same
    } else {
        ProcCheck::Wait
    }
}

/// Also without bracketed paste nobody can tell: the message is never typed as
/// letters.
pub(crate) fn read_screen(agent: &Agent, screen: &Snapshot) -> Option<Content> {
    screen.bracketed_paste.then_some(())?;
    (agent.read)(screen)
}

fn read(agent: &Agent, now: &Now) -> Option<Content> {
    read_screen(agent, &now.screen)
}

/// Checks whether `agent`'s input box on `screen` can accept a message right
/// now, using the same rules as delivery (bracketed paste, open menu, and
/// `last_keys`). Returns `Ok(())` when the box is empty and the last keys are
/// drawn or old.
pub(crate) fn check_box(
    agent: &Agent,
    screen: &Snapshot,
    keys: &LastKeys,
    came: Instant,
    now: Instant,
) -> Result<(), Why> {
    let Some(found) = read_screen(agent, screen) else {
        return Err(Why::NoBox);
    };
    match found {
        Content::Shell => return Err(Why::ShellMode),
        Content::Draft(_) => return Err(Why::DraftThere),
        Content::Empty => {}
    }
    if matches!((agent.hindrance)(screen), Some(Why::MenuBehind)) {
        return Err(Why::Menu);
    }
    let drawn = keys.drawn("");
    if !keys.are_old(drawn, came, now) {
        return Err(Why::NotDrawn);
    }
    Ok(())
}

/// Whether the agent's input box is readable in `now`.
pub(super) fn has_box(agent: &Agent, now: &Now) -> bool {
    read(agent, now).is_some()
}

/// Whether `agent` is still in front of `tab`, rather than a shell or ended
/// process that kept an earlier report and screen:
/// 1. Foreground is a shell -> `false`.
/// 2. Foreground is unknown or process exited -> `false`.
/// 3. Reported job and foreground job both exist and differ -> `false`.
/// 4. Foreground is a recognized agent -> `true` iff it matches `agent`.
/// 5. Foreground is a non-shell unrecognized process (`Front::Other`):
///    - when `strict` (held texts: `For::Agent` / `For::AgentKeys`), require
///      `status.job` to exist and equal `front_job`;
///    - when not `strict` (normal `For::Anyone`), keep `main`'s behavior and
///      allow it as long as report and box are valid.
///
/// Distinguishes definitely ended / mismatched foreground processes (`Why::Ended`)
/// from temporarily unreadable ones (`Why::Slow`, rule 1 / review 4 point 5).
pub(super) fn check_front_agent(
    agent: &Agent,
    tab: &mut dyn Tab,
    now: &Now,
    strict: bool,
) -> Result<(), Why> {
    if now.exit.is_some() || !agent.reports(now) || tab.at_prompt() {
        return Err(Why::Ended);
    }
    let job = tab.front_job();
    let other = now.status.as_ref().and_then(|status| status.job);
    if other.is_some_and(|of| job.is_some_and(|job| job != of)) {
        return Err(Why::Ended);
    }
    match tab.front() {
        Front::Shell => Err(Why::Ended),
        Front::Unknown => Err(Why::Slow),
        Front::Agent(program) if program == agent.program => Ok(()),
        Front::Agent(_) => Err(Why::Ended),
        Front::Other => {
            if !strict {
                return Ok(());
            }
            match (other, job) {
                (Some(of), Some(front)) if of == front => Ok(()),
                (Some(_), None) => Err(Why::Slow),
                _ => Err(Why::Ended),
            }
        }
    }
}

pub(super) fn same_front_agent(agent: &Agent, tab: &mut dyn Tab, now: &Now, strict: bool) -> bool {
    check_front_agent(agent, tab, now, strict).is_ok()
}

/// The agent still runs, and it takes a text as a paste.
fn takes_paste(agent: &Agent, now: &Now) -> bool {
    now.exit.is_none() && agent.reports(now) && now.screen.bracketed_paste
}

pub(super) fn attempt(
    agent: &Agent,
    tab: &mut dyn Tab,
    message: &Message,
    text: &str,
    first: &Now,
    course: &mut Course,
) -> io::Result<Result<Draft, Why>> {
    let app = |now: &Now| now.status.as_ref().and_then(|status| status.app.clone());
    let another = message
        .met
        .get()
        .is_some_and(|met| app(first).as_ref() != Some(met));
    if !message.whom.allows_agent(agent.program) || another {
        return Ok(Err(Why::Ended));
    }
    remember(message, first);
    if text.trim().is_empty() {
        return Ok(Err(Why::NoText));
    }
    if let Some(why) = (agent.refuses)(text) {
        return Ok(Err(why));
    }
    if first.screen.scroll_offset > 0 {
        if message.guard.empty_only() {
            return Ok(Err(Why::ScrolledUp));
        }
        tab.to_bottom();
    }
    let strict = message.whom != For::Anyone;
    let recipient = Recipient::Agent {
        program: agent.program,
        proc: tab.recipient_proc(),
    };
    let (now, found) = match rests(agent, tab, message, strict, course)? {
        Ok(rests) => rests,
        Err(why) => return Ok(Err(why)),
    };
    match found {
        None => return Ok(Err(Why::NoBox)),
        Some(Content::Shell) => return Ok(Err(Why::ShellMode)),
        Some(Content::Draft(_)) => return Ok(Err(Why::DraftThere)),
        Some(Content::Empty) => {}
    }
    if matches!((agent.hindrance)(&now.screen), Some(Why::MenuBehind)) {
        return Ok(Err(Why::Menu));
    }
    if let Err(why) = check_front_agent(agent, tab, &now, strict) {
        if now.exit.is_some() {
            course.terminal_ended = true;
        }
        return Ok(Err(why));
    }
    // Unified last look before the first byte (and before call.begin()).
    if let Err(why) = final_look(
        tab,
        message,
        &now,
        recipient,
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
    course.typed = true;
    let text = &(agent.pasted)(text);
    let pasted = tab.write(&input::paste(text, true));
    course.written = pasted.as_ref().map_or_else(may_arrive, |()| true);
    pasted?;
    let writes = now.typed + 1;
    let shown = |now: &Now| read(agent, now).is_some() && (agent.holds)(&now.screen, text);
    let end = tab.now() + SHOWS;
    let (seen, mut now) = until_now(tab, SHOWS, |now, _, _| shown(now))?;
    let mut ready = false;
    if seen {
        // A question can come up behind the text, and its Enter would allow.
        tab.pause(BEFORE_ENTER)?;
        let left = end.saturating_duration_since(tab.now());
        (ready, now) = until_now(tab, left, |_, _, fresh| fresh)?;
        ready &= takes_paste(agent, &now);
    }
    if now.typed != writes {
        return Ok(Err(Why::TypedBehind));
    }
    if asks(&now) {
        return Ok(Err(Why::QuestionBehind));
    }
    if let Some(why) = (agent.hindrance)(&now.screen) {
        return Ok(Err(why));
    }
    if !shown(&now) {
        let unread = !takes_paste(agent, &now) || tab.at_prompt();
        return Ok(Err(if unread { Why::NotRead } else { Why::NotShown }));
    }
    if !ready {
        return Ok(Err(Why::NotReady));
    }
    if let Err(why) = final_look(
        tab,
        message,
        &now,
        recipient,
        LastLook::BeforeEnter {
            expected_writes: writes,
        },
        course,
    ) {
        return Ok(Err(why));
    }
    if let Err(why) = check_front_agent(agent, tab, &now, strict) {
        if now.exit.is_some() {
            course.terminal_ended = true;
            return Ok(Err(Why::EndedTyped));
        }
        return Ok(Err(match why {
            Why::Slow => Why::NotReady,
            Why::Ended => Why::EndedTyped,
            other => other,
        }));
    }
    note_work(message, &now);
    // Rule 3: stamp Enter immediately before handing it over.
    message.guard.note_before_enter();
    if let Err(error) = tab.write(ENTER) {
        course.entered = error.kind() != io::ErrorKind::Interrupted || may_arrive(&error);
        return Err(error);
    }
    course.entered = true;
    let empty = |now: &Now| read(agent, now) == Some(Content::Empty);
    if !until_now(tab, SHOWS, |now, _, _| empty(now))?.0 {
        return Ok(Err(Why::StillThere));
    }
    tab.keys_are_drawn();
    Ok(Ok(Draft::None))
}

/// Keys that waited for a reporting agent (`deliver_agent`). Never typed into
/// a shell or while a question waits on the user.
pub(super) fn keys(
    agent: &Agent,
    tab: &mut dyn Tab,
    message: &Message,
    enter: bool,
    course: &mut Course,
) -> io::Result<Result<Draft, Why>> {
    let writes = |now: &Now| match (message.text.is_empty(), enter) {
        (true, true) => vec![(Duration::ZERO, ENTER.to_vec())],
        (true, false) => Steps::new(),
        _ => {
            let long = message.text.contains('\n') || message.text.len() > 32;
            let paste = message.paste || (agent.reports(now) && now.screen.bracketed_paste && long);
            steps(&message.text, paste, enter, now)
        }
    };
    let (fresh, now) = until_now(tab, SHOWS, |_, _, fresh| fresh)?;
    if now.exit.is_some() || !agent.reports(&now) || tab.at_prompt() {
        return Ok(Err(Why::Ended));
    }
    let job = tab.front_job();
    let other = now.status.as_ref().and_then(|status| status.job);
    if other.is_some_and(|of| job.is_some_and(|job| job != of)) {
        return Ok(Err(Why::NotReported(agent.program)));
    }
    if asks(&now) {
        return Ok(Err(question(tab, message)));
    }
    let Some(found) = read(agent, &now) else {
        return Ok(Err(if tab.at_prompt() {
            Why::Ended
        } else {
            Why::NoBox
        }));
    };
    let writes = writes(&now);
    if is_several_lines(&message.text, &writes) {
        match found {
            Content::Shell => return Ok(Err(Why::ShellMode)),
            Content::Draft(_) => return Ok(Err(Why::DraftThere)),
            Content::Empty => {}
        }
    }
    if !fresh {
        return Ok(Err(Why::Slow));
    }
    if !message.call.begin() {
        return Ok(Err(Why::Gone));
    }
    if !same_front_agent(agent, tab, &now, true) {
        return Ok(Err(Why::Ended));
    }
    note_work(message, &now);
    course.typed = true;
    for (index, (pause, bytes)) in writes.into_iter().enumerate() {
        tab.pause(pause)?;
        if index > 0 {
            let now = tab.look()?;
            if !same_front_agent(agent, tab, &now, true) {
                return Ok(Err(Why::Ended));
            }
            if asks(&now) {
                return Ok(Err(Why::QuestionBehind));
            }
        }
        write_to_submit(tab, &bytes, course)?;
        course.written = true;
    }
    Ok(Ok(Draft::None))
}

/// Looks until nothing was typed, the box did not change for a while, and (for
/// an empty box without an open menu) the last keys of this window are drawn or
/// old.
#[allow(clippy::type_complexity)]
fn rests(
    agent: &Agent,
    tab: &mut dyn Tab,
    message: &Message,
    strict: bool,
    course: &mut Course,
) -> io::Result<Result<(Now, Option<Content>), Why>> {
    let end = tab.now() + SHOWS;
    let keys = tab.last_keys();
    let mut before = tab.look()?;
    loop {
        tab.pause(QUIET)?;
        let (now, fresh) = look(tab)?;
        if let Err(why) = check_front_agent(agent, tab, &now, strict) {
            if now.exit.is_some() {
                course.terminal_ended = true;
            }
            return Ok(Err(why));
        }
        if asks(&now) {
            return Ok(Err(Why::Question));
        }
        let found = read(agent, &now);
        let same = found == read(agent, &before) && now.typed == before.typed;
        let check_keys = found == Some(Content::Empty)
            && !matches!((agent.hindrance)(&now.screen), Some(Why::MenuBehind));
        let drawn = check_keys.then(|| keys.drawn(""));
        let done = drawn.is_none_or(|drawn| keys.are_old(drawn, message.came, tab.now()));
        if drawn == Some(Drawn::Missing) && !done {
            return Ok(Err(Why::NotDrawn));
        }
        if same && done && fresh {
            if let Some(drawn) = drawn.filter(|&d| d != Drawn::Missing) {
                let _ = drawn;
                tab.keys_are_drawn();
            }
            return Ok(Ok((now, found)));
        }
        if tab.now() >= end {
            return Ok(Err(if same && done { Why::Slow } else { Why::Typing }));
        }
        before = now;
    }
}

/// Whether `seen` has the letters and the symbols of `text`. Blanks do not
/// count, and a symbol may be missing on the screen.
pub(crate) fn same_text(seen: &str, text: &str) -> bool {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let ((seen, symbols), (whole, mut own)) = (letters(seen), letters(&text));
    let added = symbols.iter().any(|symbol| {
        let at = own.iter().position(|c| c == symbol);
        at.map(|at| own.swap_remove(at)).is_none()
    });
    !added && seen == whole
}

/// Whether the end of `text` is what `seen` shows, of a box that shows no more.
pub(crate) fn ends_text(seen: &str, text: &str) -> bool {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let ((seen, symbols), (whole, mut own)) = (letters(seen), letters(&text));
    let added = symbols.iter().any(|symbol| {
        let at = own.iter().position(|c| c == symbol);
        at.map(|at| own.swap_remove(at)).is_none()
    });
    !added && !seen.is_empty() && whole.ends_with(&seen)
}
