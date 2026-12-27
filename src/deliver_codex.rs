//! What is Codex CLI's own in the shared way of typing (`deliver_agent.rs`).
//! Measured with `codex` 0.180.0 (`docs/codex.md`).

use super::agent::{ends_text, same_text, Agent};
use super::Why;
use crate::input_box::{self, Content};
use crate::terminal::Snapshot;
use crate::Program;

pub(crate) const CODEX: Agent = Agent {
    program: Program::Codex,
    names: &[b"codex"],
    // Its script for npm starts the binary as a child.
    wrappers: &[b"node"],
    read,
    holds,
    refuses,
    pasted,
    hindrance,
    // It draws its box before its first report.
};

fn read(screen: &Snapshot) -> Option<Content> {
    input_box::read_codex(screen).map(|found| found.content)
}

fn hindrance(screen: &Snapshot) -> Option<Why> {
    let found = input_box::read_codex(screen)?;
    if found.shell {
        Some(Why::ShellBehind)
    } else {
        found.menu.then_some(Why::MenuBehind)
    }
}

/// A `/` at the start is a command, as when the user types it. `codex` drops the
/// lines behind it.
fn refuses(text: &str) -> Option<Why> {
    let lines = text.starts_with('/') && text.trim_end().contains(['\n', '\r']);
    lines.then_some(Why::CommandLines)
}

/// `codex` removes the blanks at both ends of what it sends. The one behind
/// closes the menu of a last word with `@` or `$`, which would take the Enter.
/// The one in front keeps a `!` from starting the shell mode, which runs a
/// command without asking.
fn pasted(text: &str) -> String {
    let unseen = |c: char| {
        c.is_control()
            || c.is_whitespace()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}')
    };
    let command = text.trim_start_matches(unseen).starts_with('!');
    let start = if command { " " } else { "" };
    format!("{start}{text} ")
}

/// Whether the box holds `text` and nothing else. A long text is shown as
/// `[Pasted Content 1001 chars]`, and of a tall one only the end.
fn holds(screen: &Snapshot, text: &str) -> bool {
    let Some(found) = input_box::read_codex(screen).filter(|found| !found.shell) else {
        return false;
    };
    let Content::Draft(seen) = &found.content else {
        return false;
    };
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    // A narrow box breaks the mark.
    let mark: String = seen.split_whitespace().collect();
    let letters = mark
        .strip_prefix("[PastedContent")
        .and_then(|mark| mark.strip_suffix("chars]"))
        .and_then(|letters| letters.parse::<usize>().ok());
    letters == Some(text.chars().count())
        || same_text(seen, &text)
        || (found.cut && ends_text(seen, &text))
}
