//! What is Antigravity CLI's own in the shared way of typing
//! (`deliver_agent.rs`). Measured with `agy` 1.6.4 and 1.6.5 (`docs/agy.md`).

use super::agent::{same_text, Agent};
use crate::input_box::{self, Content};
use crate::terminal::Snapshot;
use crate::Program;
use unicode_width::UnicodeWidthChar;

pub(crate) const AGY: Agent = Agent {
    program: Program::Agy,
    names: crate::agy_scan::NAMES,
    wrappers: &[],
    read,
    holds,
    refuses: |_| None,
    pasted,
    hindrance: |_| None,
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
/// `[Pasted text #1 +40 lines]`, as `[Pasted text #1 3000 chars]`, or (when
/// taller than the box, #512) with the first row replaced by `↑ N more lines`.
fn holds(screen: &Snapshot, text: &str) -> bool {
    let Some(found) = input_box::read_agy(screen) else {
        return false;
    };
    let Content::Draft(seen) = &found.content else {
        return false;
    };
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    if let Some(hidden) = found.hidden_lines {
        return holds_cut(screen, &text, seen, hidden);
    }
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

#[derive(Clone, Copy)]
enum Wrap {
    /// Breaks strictly on character boundaries at display width `<= width`.
    Char,
    /// Breaks at ASCII spaces when a word would exceed `width`; splits words
    /// wider than `width` on character boundaries.
    Word,
}

fn char_width(c: char) -> usize {
    UnicodeWidthChar::width(c).unwrap_or(0)
}

/// Checks that the visible rows below `↑ N more lines` match the tail of the
/// wrapped message line by line AND that the hidden line count matches `N`.
fn holds_cut(screen: &Snapshot, text: &str, seen: &str, hidden: usize) -> bool {
    let cols = usize::from(screen.size.columns);
    if hidden == 0 || cols < 6 {
        return false;
    }
    let visible: Vec<&str> = seen.split('\n').map(str::trim_end).collect();
    if visible.is_empty() || visible.iter().all(|line| line.is_empty()) {
        return false;
    }
    for width in (cols.saturating_sub(4)..=cols.saturating_sub(2)).rev() {
        for mode in [Wrap::Char, Wrap::Word] {
            let wrapped = wrap_lines(text, width, mode);
            if wrapped.len() == hidden + visible.len()
                && wrapped[hidden..]
                    .iter()
                    .zip(visible.iter())
                    .all(|(expected, actual)| expected.trim_end() == *actual)
            {
                return true;
            }
        }
    }
    false
}

fn wrap_lines(text: &str, width: usize, mode: Wrap) -> Vec<String> {
    let mut out = Vec::new();
    for para in text.split('\n') {
        if para.is_empty() {
            out.push(String::new());
            continue;
        }
        match mode {
            Wrap::Char => wrap_char(para, width, &mut out),
            Wrap::Word => wrap_word(para, width, &mut out),
        }
    }
    out
}

fn wrap_char(para: &str, width: usize, out: &mut Vec<String>) {
    let mut line = String::new();
    let mut used = 0usize;
    for ch in para.chars() {
        let cw = char_width(ch);
        if used > 0 && used + cw > width {
            out.push(line.trim_end().to_owned());
            line.clear();
            used = 0;
        }
        line.push(ch);
        used += cw;
    }
    out.push(line.trim_end().to_owned());
}

fn wrap_word(para: &str, width: usize, out: &mut Vec<String>) {
    let mut line = String::new();
    let mut used = 0usize;
    let mut rest = para;
    let lead_len = rest.len() - rest.trim_start_matches(' ').len();
    if lead_len > 0 {
        let lead = &rest[..lead_len];
        rest = &rest[lead_len..];
        for ch in lead.chars() {
            if used > 0 && used + 1 > width {
                out.push(String::new());
                line.clear();
                used = 0;
            }
            line.push(ch);
            used += 1;
        }
    }
    while !rest.is_empty() {
        let ws_len = rest.len() - rest.trim_start_matches(' ').len();
        let ws = &rest[..ws_len];
        rest = &rest[ws_len..];
        let word_len = rest.find(' ').unwrap_or(rest.len());
        let word = &rest[..word_len];
        rest = &rest[word_len..];
        if word.is_empty() {
            break;
        }
        let word_w: usize = word.chars().map(char_width).sum();
        if used == 0 {
            if word_w <= width {
                line.push_str(word);
                used = word_w;
            } else {
                push_long_word(word, width, &mut line, &mut used, out);
            }
        } else if used + ws_len + word_w <= width {
            line.push_str(ws);
            line.push_str(word);
            used += ws_len + word_w;
        } else {
            out.push(line.trim_end().to_owned());
            line.clear();
            used = 0;
            if word_w <= width {
                line.push_str(word);
                used = word_w;
            } else {
                push_long_word(word, width, &mut line, &mut used, out);
            }
        }
    }
    out.push(line.trim_end().to_owned());
}

fn push_long_word(
    word: &str,
    width: usize,
    line: &mut String,
    used: &mut usize,
    out: &mut Vec<String>,
) {
    for ch in word.chars() {
        let cw = char_width(ch);
        if *used > 0 && *used + cw > width {
            out.push(line.trim_end().to_owned());
            line.clear();
            *used = 0;
        }
        line.push(ch);
        *used += cw;
    }
}
