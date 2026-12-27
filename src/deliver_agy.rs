//! A message into the box of Antigravity CLI. It has no stash, so a text in the
//! box stops the message. The rules are in `docs/message-and-draft.md`.

use super::{
    asks, is_agy, letters, look, may_arrive, note_work, remember, until_now, Course, Draft, For,
    Message, Tab, Why, BEFORE_ENTER, ENTER, QUIET, SHOWS,
};
use crate::input;
use crate::input_box::{self, Content};
use crate::transport::Now;
use std::ffi::{c_char, c_int};
use std::io;

/// Whether `agy` is what runs in front of the terminal of this shell. It tells
/// before the first report, where a question of `agy` can be on the screen.
pub(crate) fn in_front(shell: Option<u32>) -> bool {
    let front = shell.and_then(process).map(|shell| shell.e_tpgid);
    let Some(front) = front.and_then(process) else {
        return false;
    };
    let letters = front.pbi_name.iter().take_while(|&&c| c != 0);
    let name: Vec<u8> = letters.map(|&c: &c_char| c as u8).collect();
    // The second is what the `agy` of Homebrew starts.
    matches!(name.as_slice(), b"agy" | b"antigravity")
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

/// What is in the box. `None` when nobody can tell, also without bracketed
/// paste: the message is never typed as letters.
fn read(now: &Now) -> Option<Content> {
    let screen = &now.screen;
    screen.bracketed_paste.then_some(())?;
    input_box::read_agy(screen).map(|found| found.content)
}

/// `agy` still runs, and it takes a text as a paste.
fn takes_paste(now: &Now) -> bool {
    now.exit.is_none() && is_agy(now) && now.screen.bracketed_paste
}

pub(super) fn attempt(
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
    let (now, found) = match rests(tab)? {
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
    // As for Claude Code: an Enter right behind a backslash can only make a new
    // line. Not measured with `agy`.
    let end = if text.ends_with('\\') { " " } else { "" };
    let text = &format!("{text}{end}");
    let pasted = tab.write(&input::paste(text, true));
    course.written = pasted.as_ref().map_or_else(may_arrive, |()| true);
    pasted?;
    let writes = now.typed + 1;
    let shown = |now: &Now| read(now).is_some_and(|found| holds(&found, text));
    let end = tab.now() + SHOWS;
    let (seen, mut now) = until_now(tab, SHOWS, |now, _, _| shown(now))?;
    let mut ready = false;
    if seen {
        // A question can come up behind the text, and its Enter would allow.
        tab.pause(BEFORE_ENTER)?;
        let left = end.saturating_duration_since(tab.now());
        (ready, now) = until_now(tab, left, |_, _, fresh| fresh)?;
        ready &= takes_paste(&now);
    }
    if now.typed != writes {
        return Ok(Err(Why::TypedBehind));
    }
    if asks(&now) {
        return Ok(Err(Why::QuestionBehind));
    }
    if !shown(&now) {
        let unread = !takes_paste(&now) || tab.at_prompt();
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
    let empty = |now: &Now| read(now) == Some(Content::Empty);
    if !until_now(tab, SHOWS, |now, _, _| empty(now))?.0 {
        return Ok(Err(Why::StillThere));
    }
    tab.keys_are_drawn();
    Ok(Ok(Draft::None))
}

/// Looks until nothing was typed and the box did not change for a while.
#[allow(clippy::type_complexity)]
fn rests(tab: &mut dyn Tab) -> io::Result<Result<(Now, Option<Content>), Why>> {
    let end = tab.now() + SHOWS;
    let mut before = tab.look()?;
    loop {
        tab.pause(QUIET)?;
        let (now, fresh) = look(tab)?;
        if now.exit.is_some() || !is_agy(&now) {
            return Ok(Err(Why::Ended));
        }
        if asks(&now) {
            return Ok(Err(Why::Question));
        }
        let found = read(&now);
        let same = found == read(&before) && now.typed == before.typed;
        if same && fresh {
            return Ok(Ok((now, found)));
        }
        if tab.now() >= end {
            return Ok(Err(if same { Why::Slow } else { Why::Typing }));
        }
        before = now;
    }
}

/// Whether the box holds `text` and nothing else. A long text is shown as
/// `[Pasted text #1 +40 lines]`, or as `[Pasted text #1 3000 chars]`.
fn holds(found: &Content, text: &str) -> bool {
    let Content::Draft(seen) = found else {
        return false;
    };
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mark = seen
        .strip_prefix("[Pasted text #")
        .and_then(|mark| mark.strip_suffix(']'))
        .and_then(|mark| mark.split_once(' '));
    if let Some((_, size)) = mark {
        let lines = text.trim_end().matches('\n').count() + 1;
        let all = text.matches('\n').count() + 1;
        let shown_lines = size
            .strip_prefix('+')
            .and_then(|size| size.strip_suffix(" lines"))
            .and_then(|size| size.parse::<usize>().ok());
        let shown_chars = size
            .strip_suffix(" chars")
            .and_then(|size| size.parse::<usize>().ok());
        return shown_lines.is_some_and(|n| (lines..=all).contains(&n))
            || shown_chars == Some(text.chars().count());
    }
    let ((seen, symbols), (whole, mut own)) = (letters(seen), letters(&text));
    let added = symbols.iter().any(|symbol| {
        let at = own.iter().position(|c| c == symbol);
        at.map(|at| own.swap_remove(at)).is_none()
    });
    !added && seen == whole
}
