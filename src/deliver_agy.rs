//! What is Antigravity CLI's own in the shared way of typing
//! (`deliver_agent.rs`). Measured with `agy` 1.6.4 (`docs/agy.md`).

use super::agent::{same_text, Agent};
use crate::input_box::{self, Content};
use crate::terminal::Snapshot;
use crate::Program;

pub(crate) const AGY: Agent = Agent {
    program: Program::Agy,
    // The second is what the `agy` of Homebrew starts.
    names: &[b"agy", b"antigravity"],
    wrappers: &[],
    read,
    holds,
    pasted,
    hindrance: |_| None,
    reports_by_job: false,
};

/// An Enter right behind a backslash only makes a new line. As for Claude Code;
/// not measured with `agy`.
fn pasted(text: &str) -> String {
    let blank = if text.ends_with('\\') { " " } else { "" };
    format!("{text}{blank}")
}

fn read(screen: &Snapshot) -> Option<Content> {
    input_box::read_agy(screen).map(|found| found.content)
}

/// Whether the box holds `text` and nothing else. A long text is shown as
/// `[Pasted text #1 +40 lines]`, or as `[Pasted text #1 3000 chars]`.
fn holds(screen: &Snapshot, text: &str) -> bool {
    let Some(Content::Draft(seen)) = &read(screen) else {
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
    same_text(seen, &text)
}
