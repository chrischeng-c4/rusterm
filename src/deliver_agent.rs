//! The way of typing into an agent whose input box can only be read. It has no
//! stash, so a text in the box stops the message. Each such agent is one entry
//! of [`AGENTS`]. The rules are in `docs/message-and-draft.md`.
//!
//! Claude Code has a way of its own: a draft is put aside there.

use super::{
    agy, asks, letters, look, may_arrive, note_work, remember, until_now, Course, Draft, For,
    Message, Tab, Why, BEFORE_ENTER, ENTER, QUIET, SHOWS,
};
use crate::input;
use crate::input_box::Content;
use crate::terminal::Snapshot;
use crate::transport::Now;
use crate::Program;
use std::ffi::{c_char, c_int};
use std::io;

/// What the shared way has to know of an agent.
pub(crate) struct Agent {
    /// The one its report names.
    pub(crate) program: Program,
    /// The names that its process can have, to know it before its first report.
    pub(crate) names: &'static [&'static [u8]],
    /// What is in the box. `None` when nobody can tell.
    pub(crate) read: fn(&Snapshot) -> Option<Content>,
    /// Whether the box holds this message and nothing else, also when the agent
    /// shows a mark for a long paste.
    pub(crate) holds: fn(&Content, &str) -> bool,
    /// An Enter right behind a backslash only makes a new line.
    pub(crate) blank_after_backslash: bool,
}

pub(crate) const AGENTS: &[Agent] = &[agy::AGY];

/// The one of `agents` whose report this look has.
pub(crate) fn of(agents: &'static [Agent], now: &Now) -> Option<&'static Agent> {
    let status = now.status.as_ref();
    let app = status.and_then(|status| status.app.as_deref());
    let program = Program::from_app(app);
    agents.iter().find(|agent| agent.program == program)
}

/// The one of `agents` that runs in front of the terminal of this shell. It
/// tells before the first report, where a question can be on the screen.
pub(crate) fn in_front(agents: &'static [Agent], shell: Option<u32>) -> Option<&'static Agent> {
    let front = shell.and_then(process).map(|shell| shell.e_tpgid);
    let front = front.and_then(process)?;
    let letters = front.pbi_name.iter().take_while(|&&c| c != 0);
    let name: Vec<u8> = letters.map(|&c: &c_char| c as u8).collect();
    agents
        .iter()
        .find(|agent| agent.names.contains(&name.as_slice()))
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

/// Also without bracketed paste nobody can tell: the message is never typed as
/// letters.
fn read(agent: &Agent, now: &Now) -> Option<Content> {
    now.screen.bracketed_paste.then_some(())?;
    (agent.read)(&now.screen)
}

/// Its report is the same.
fn is(agent: &Agent, now: &Now) -> bool {
    let status = now.status.as_ref();
    let app = status.and_then(|status| status.app.as_deref());
    Program::from_app(app) == agent.program
}

/// The agent still runs, and it takes a text as a paste.
fn takes_paste(agent: &Agent, now: &Now) -> bool {
    now.exit.is_none() && is(agent, now) && now.screen.bracketed_paste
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
    if message.whom != For::Anyone || another {
        return Ok(Err(Why::Ended));
    }
    remember(message, first);
    if text.trim().is_empty() {
        return Ok(Err(Why::NoText));
    }
    if first.screen.scroll_offset > 0 {
        tab.to_bottom();
    }
    let (now, found) = match rests(agent, tab)? {
        Ok(rests) => rests,
        Err(why) => return Ok(Err(why)),
    };
    match found {
        None => return Ok(Err(Why::NoBox)),
        Some(Content::Shell) => return Ok(Err(Why::ShellMode)),
        Some(Content::Draft(_)) => return Ok(Err(Why::DraftThere)),
        Some(Content::Empty) => {}
    }
    if !message.call.begin() {
        return Ok(Err(Why::Gone));
    }
    course.typed = true;
    let blank = agent.blank_after_backslash && text.ends_with('\\');
    let end = if blank { " " } else { "" };
    let text = &format!("{text}{end}");
    let pasted = tab.write(&input::paste(text, true));
    course.written = pasted.as_ref().map_or_else(may_arrive, |()| true);
    pasted?;
    let writes = now.typed + 1;
    let shown = |now: &Now| read(agent, now).is_some_and(|found| (agent.holds)(&found, text));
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
    if !shown(&now) {
        let unread = !takes_paste(agent, &now) || tab.at_prompt();
        return Ok(Err(if unread { Why::NotRead } else { Why::NotShown }));
    }
    if !ready {
        return Ok(Err(Why::NotReady));
    }
    note_work(message, &now);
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

/// Looks until nothing was typed and the box did not change for a while.
#[allow(clippy::type_complexity)]
fn rests(agent: &Agent, tab: &mut dyn Tab) -> io::Result<Result<(Now, Option<Content>), Why>> {
    let end = tab.now() + SHOWS;
    let mut before = tab.look()?;
    loop {
        tab.pause(QUIET)?;
        let (now, fresh) = look(tab)?;
        if now.exit.is_some() || !is(agent, &now) {
            return Ok(Err(Why::Ended));
        }
        if asks(&now) {
            return Ok(Err(Why::Question));
        }
        let found = read(agent, &now);
        let same = found == read(agent, &before) && now.typed == before.typed;
        if same && fresh {
            return Ok(Ok((now, found)));
        }
        if tab.now() >= end {
            return Ok(Err(if same { Why::Slow } else { Why::Typing }));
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
