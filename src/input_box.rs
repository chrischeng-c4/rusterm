//! Reads the input box of Claude Code from the screen, which is the only sign
//! of a draft. See `docs/message-and-draft.md`.

use crate::terminal::{Cell, CellFlags, Snapshot};

const EDGE: char = '─';
/// The sign and the blank behind it.
const INDENT: usize = 2;

/// What stands in the box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Content {
    Empty,
    /// The text that is in view, without the sign in front of it.
    Draft(String),
    /// Shell mode without a command. A text would run as one.
    Shell,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InputBox {
    pub(crate) content: Content,
    /// Another draft was put aside.
    pub(crate) stashed: bool,
    /// The sign in front of the text is that of the shell mode.
    pub(crate) shell: bool,
    /// The box shows only the end of a tall text.
    pub(crate) cut: bool,
    /// A menu stands where a stash is said, so `stashed` is not known.
    pub(crate) menu: bool,
}

/// The rows of the upper and the lower edge of the box, with the cursor
/// between them.
fn edges(screen: &Snapshot) -> Option<(u16, u16)> {
    // The default mode of the program hides it, but puts it there too.
    let (_, line) = screen.cursor_cell?;
    let low = (0..screen.size.rows)
        .rev()
        .find(|row| screen.row(*row).iter().all(|cell| cell.character == EDGE))?;
    let color = screen.row(low).first()?.foreground;
    // It can carry a name, or how many rows are out of view.
    let top = (0..low).rev().find(|row| {
        let last = screen.row(*row).last();
        last.is_some_and(|cell| cell.character == EDGE && cell.foreground == color)
    })?;
    (top + 1..low).contains(&line).then_some((top, low))
}

/// The text in front of the cursor, with the sign of the shell mode.
pub(crate) fn before_cursor(screen: &Snapshot) -> Option<String> {
    let (column, line) = screen.cursor_cell?;
    let (top, _) = edges(screen)?;
    let shell = screen.row(top + 1).first()?.character == '!';
    let rows = (top + 1..=line).map(|row| {
        let cells = screen.row(row);
        let end = match row == line {
            true => cells.len().min(column.into()),
            false => cells.len(),
        };
        typed(&cells[..end], None)
    });
    let rows: Vec<String> = rows.collect();
    Some(format!(
        "{}{}",
        if shell { "!" } else { "" },
        rows.join("\n")
    ))
}

/// `None` when there is no box that can be read with certainty.
pub(crate) fn read(screen: &Snapshot) -> Option<InputBox> {
    let (column, line) = screen.cursor_cell?;
    let (top, low) = edges(screen)?;
    let says_stashed = |row| screen.row_text(row).trim_end().ends_with("draft stashed");
    // Above the box in full screen mode, below it in the default mode.
    let below = low + 1..screen.size.rows;
    if below.is_empty() || (screen.alternate_screen && top == 0) {
        return None;
    }
    let stashed = (top > 0 && says_stashed(top - 1)) || below.into_iter().any(says_stashed);

    let sign = screen.row(top + 1).first()?.character;
    let cut = screen.row_text(top).contains('↑');
    if !matches!(sign, '❯' | '!') && !(cut && sign == ' ') {
        return None;
    }
    let lines: Vec<String> = (top + 1..low)
        .map(|row| typed(screen.row(row), (row == line).then_some(column.into())))
        .collect();
    let text = lines.join("\n").trim_end().to_owned();
    let start = (line, usize::from(column)) == (top + 1, INDENT);
    let content = match sign {
        _ if !text.is_empty() || !start => Content::Draft(text),
        '!' => Content::Shell,
        '❯' => Content::Empty,
        _ => return None,
    };
    Some(InputBox {
        content,
        stashed,
        shell: sign == '!',
        cut,
        menu: !stashed && has_menu(screen, top, low, (column, line)),
    })
}

/// Whether the list for a `/command` or an `@path` may stand in the place of
/// the row that says of a stash. Its rows start in column 4, or with `❯` in
/// column 2.
fn has_menu(screen: &Snapshot, top: u16, low: u16, cursor: (u16, u16)) -> bool {
    let blank = |cell: &Cell| cell.character == ' ';
    let start = |row| {
        let cells = screen.row(row);
        let at = cells.iter().position(|cell| !blank(cell))?;
        Some((at, cells[at].character))
    };
    let next = match screen.alternate_screen {
        true => top - 1,
        false => low + 1,
    };
    let first = start(next);
    if first == Some((INDENT, '❯')) {
        return true;
    }
    // A menu takes the place of all rows below the box. The usual ones have
    // the permission mode, also below an indented status line.
    let usual = |(at, first)| at == INDENT && first != '❯';
    if !screen.alternate_screen && (next..screen.size.rows).filter_map(start).any(usual) {
        return false;
    }
    // The hint on the right side can start there in a narrow window.
    if first.is_some_and(|(at, first)| at == 4 && first != '●') {
        return true;
    }
    // The last row can be the rest of a description. So for a word that can
    // have a menu the row must look like the usual one.
    let before = &screen.row(cursor.1)[..usize::from(cursor.0)];
    let word = before.iter().rev().take_while(|cell| !blank(cell)).last();
    if !word.is_some_and(|cell| matches!(cell.character, '/' | '@')) {
        return false;
    }
    if !screen.alternate_screen {
        return true;
    }
    let chosen = (0..top)
        .rev()
        .map_while(start)
        .any(|first| first == (INDENT, '❯'));
    let cells = screen.row(next);
    let end = cells.iter().rposition(|cell| !blank(cell));
    chosen || end.is_some_and(|end| end + 3 < cells.len())
}

/// The box of Antigravity CLI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgyBox {
    pub(crate) content: Content,
    /// When a tall message overflows the box, `agy` 1.6.5 replaces the first
    /// row with `↑ N more lines`. Holds `Some(N)` when present, while `content`
    /// contains only the visible rows below that indicator.
    pub(crate) hidden_lines: Option<usize>,
}

/// What `agy` writes below an empty box while it rests. With a text in the box
/// it is not there.
const AGY_RESTS: &str = "? for shortcuts";
/// What it writes there while it works, with a text in the box or without.
const AGY_WORKS: [&str; 2] = ["esc to cancel", "Press up to edit queued messages"];

fn is_edge_row(screen: &Snapshot, row: u16) -> bool {
    screen.row(row).iter().all(|cell| cell.character == EDGE)
}

/// Finds `(top, low, list_low)` for `agy`. With no background tasks, `list_low`
/// is `None`. With one or more background tasks (#512), `low` is the bottom of
/// the input box and `list_low` is the second full-width `─` row below the task
/// list.
fn agy_edges(screen: &Snapshot) -> Option<(u16, u16, Option<u16>)> {
    let (_, line) = screen.cursor_cell?;
    let bottom = (0..screen.size.rows)
        .rev()
        .find(|&row| is_edge_row(screen, row))?;
    if line >= bottom {
        return None;
    }
    let color = screen.row(bottom).first()?.foreground;
    let same_edge = |row: u16| {
        is_edge_row(screen, row)
            && screen
                .row(row)
                .first()
                .is_some_and(|cell| cell.foreground == color)
    };
    let top = (0..line).rev().find(|&row| same_edge(row))?;
    let low = (line + 1..=bottom).find(|&row| same_edge(row))?;
    if !(top + 1..low).contains(&line) {
        return None;
    }
    if low == bottom {
        return Some((top, low, None));
    }
    // Reject any extra full-width edge between the box and the task-list edge.
    let extra = (low + 1..bottom).any(|row| is_edge_row(screen, row));
    if extra {
        return None;
    }
    Some((top, low, Some(bottom)))
}

/// Validates the background task list rows between `low` and `bottom` (#512).
/// Every logical line (joining terminal soft-wrapped rows) must start with
/// `● `, and there must be at least one task entry.
fn is_agy_task_list(screen: &Snapshot, low: u16, bottom: u16) -> bool {
    if bottom <= low + 1 {
        return false;
    }
    let mut count = 0usize;
    let mut continued = false;
    for row in low + 1..bottom {
        let cells = screen.row(row);
        let wrapped = cells
            .last()
            .is_some_and(|cell| cell.flags.contains(CellFlags::WRAPLINE));
        if continued {
            continued = wrapped;
            continue;
        }
        let trimmed = screen.row_text(row).trim().to_owned();
        if trimmed.is_empty() {
            continued = false;
            continue;
        }
        if !trimmed.starts_with("● ") {
            return false;
        }
        count += 1;
        continued = wrapped;
    }
    count >= 1
}

/// Joins non-empty footer rows below `after`, preserving words across soft
/// wraps and separating hard-wrapped rows with a space.
fn agy_footer(screen: &Snapshot, after: u16) -> String {
    let mut out = String::new();
    let mut prev_wrapped = false;
    for row in after + 1..screen.size.rows {
        let cells = screen.row(row);
        let wrapped = cells
            .last()
            .is_some_and(|cell| cell.flags.contains(CellFlags::WRAPLINE));
        let text = screen.row_text(row);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            prev_wrapped = false;
            continue;
        }
        if !out.is_empty() && !prev_wrapped {
            out.push(' ');
        }
        out.push_str(trimmed);
        prev_wrapped = wrapped;
    }
    out
}

/// Whether the footer reports at least one background task: `N task(s) · /tasks`.
fn has_agy_tasks_footer(footer: &str) -> bool {
    let mut rest = footer;
    while let Some(at) = rest.find("task(s)") {
        let before = rest[..at].trim_end();
        let count = before
            .rsplit(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap_or("");
        let after = rest[at + "task(s)".len()..].trim_start();
        let has_slash_tasks = after
            .strip_prefix('·')
            .is_some_and(|s| s.trim_start().starts_with("/tasks"));
        if !count.is_empty() && count.parse::<usize>().is_ok_and(|n| n >= 1) && has_slash_tasks {
            return true;
        }
        rest = &rest[at + "task(s)".len()..];
    }
    false
}

/// Returns the background kinds and counts shown in `agy`'s resting footer
/// (`? for shortcuts ...`), or `None` when the agent is working (`esc to cancel`),
/// truncated, contains unknown trailing text, is invalid, or has none.
pub(crate) fn agy_resting_background(screen: &Snapshot) -> Option<Vec<(&'static str, usize)>> {
    let (_, low, list_low) = agy_edges(screen)?;
    let footer_start = list_low.unwrap_or(low);
    let footer = agy_footer(screen, footer_start);
    let after_rest = footer.strip_prefix(AGY_RESTS)?;
    if AGY_WORKS.iter().any(|w| footer.contains(w)) {
        return None;
    }
    let parse_counted = |seg: &str| -> Option<(&'static str, usize, &'static str)> {
        if let Some(num) = seg.strip_suffix("task(s)") {
            let num = num.trim();
            if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let n = num.parse::<usize>().ok().filter(|&n| n >= 1)?;
            return Some(("task", n, "/tasks"));
        }
        if let Some(num) = seg.strip_suffix("subagent") {
            let num = num.trim();
            if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let n = num.parse::<usize>().ok().filter(|&n| n >= 1)?;
            return Some(("subagent", n, "/agents"));
        }
        None
    };
    let segs: Vec<&str> = after_rest.split('·').map(str::trim).collect();
    let first = segs.iter().position(|s| parse_counted(s).is_some())?;
    // Reject truncated/stray background tokens before the first valid pair.
    for seg in &segs[..first] {
        if seg.contains("task(s)")
            || seg.contains("subagent")
            || seg.contains("/tasks")
            || seg.contains("/agents")
            || seg.contains("tas")
            || seg.contains("subag")
        {
            return None;
        }
    }
    let mut kinds: Vec<(&'static str, usize)> = Vec::new();
    let mut i = first;
    while i < segs.len() {
        let (kind, count, expected_suffix) = parse_counted(segs[i])?;
        if segs.get(i + 1).copied() != Some(expected_suffix) {
            return None;
        }
        if kinds.iter().any(|(k, _)| *k == kind) {
            return None;
        }
        kinds.push((kind, count));
        i += 2;
    }
    (!kinds.is_empty()).then_some(kinds)
}

/// Parses `↑ N more lines` (or `↑ 1 more line`) from the first content row of
/// `agy`'s box, reading raw cell text so both grey and SGR-dim styling match.
fn agy_hidden_lines(screen: &Snapshot, row: u16) -> Option<usize> {
    let raw = screen.row_text(row);
    let after_sign = raw.strip_prefix("> ")?.trim();
    let rest = after_sign.strip_prefix('↑')?.trim_start();
    let (digits, unit) = rest.split_once(' ')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !matches!(unit.trim(), "more lines" | "more line") {
        return None;
    }
    digits.parse::<usize>().ok().filter(|&n| n >= 1)
}

/// `None` when nobody can tell what is in the box of `agy`. Read as `agy` 1.6.4
/// and 1.6.5 drew it (`docs/agy.md`).
pub(crate) fn read_agy(screen: &Snapshot) -> Option<AgyBox> {
    let (column, line) = screen.cursor_cell?;
    let (top, low, list_low) = agy_edges(screen)?;
    let sign = screen.row(top + 1).first()?.character;
    if !matches!(sign, '>' | '!') {
        return None;
    }
    let footer_start = list_low.unwrap_or(low);
    let footer = agy_footer(screen, footer_start);
    if let Some(list_low) = list_low {
        if !is_agy_task_list(screen, low, list_low) {
            return None;
        }
        let bash_footer = sign == '!' && footer.starts_with("activated bash mode");
        if !has_agy_tasks_footer(&footer) && !bash_footer {
            return None;
        }
    }
    if sign == '!' {
        return Some(AgyBox {
            content: Content::Shell,
            hidden_lines: None,
        });
    }
    if let Some(hidden) = agy_hidden_lines(screen, top + 1) {
        let rows: Vec<String> = (top + 2..low)
            .map(|row| typed(screen.row(row), None))
            .collect();
        return Some(AgyBox {
            content: Content::Draft(rows.join("\n")),
            hidden_lines: Some(hidden),
        });
    }
    let rows = (top + 1..low).map(|row| typed(screen.row(row), None));
    let text = rows.collect::<Vec<_>>().join("\n").trim_end().to_owned();
    let at_start = (line, usize::from(column)) == (top + 1, INDENT) && low == top + 2;
    let content = match at_start {
        false => Content::Draft(text),
        // What stands there then is a hint.
        true if footer.starts_with(AGY_RESTS) => Content::Empty,
        true if text.is_empty() && AGY_WORKS.iter().any(|w| footer.starts_with(w)) => {
            Content::Empty
        }
        true => return None,
    };
    Some(AgyBox {
        content,
        hidden_lines: None,
    })
}

/// The box of Codex CLI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexBox {
    /// A draft of the shell mode starts with `!`.
    pub(crate) content: Content,
    /// Enter would run the text as a command, without asking.
    pub(crate) shell: bool,
    /// The box shows only the end of a tall text.
    pub(crate) cut: bool,
    /// A menu stands above the box, and would take the Enter.
    pub(crate) menu: bool,
}

/// `None` when nobody can tell what is in the box of `codex`. Read as `codex`
/// 0.180.0 drew it (`docs/codex.md`). It hides the cursor in its questions and
/// pages, and the chosen line there starts like the box.
pub(crate) fn read_codex(screen: &Snapshot) -> Option<CodexBox> {
    screen.cursor?;
    let (column, line) = screen.cursor_cell?;
    let blank = |cell: &Cell| matches!(cell.character, ' ' | '\0');
    let indented = |row| screen.row(row).iter().take(INDENT).all(blank);
    // The row of the sign: bold, and not dim as in the history.
    let top = (0..=line).rev().find(|row| !indented(*row))?;
    let first = screen.row(top).first()?;
    let sign = first.character;
    let bold = first.flags.contains(CellFlags::BOLD) && !first.flags.contains(CellFlags::DIM);
    if !matches!(sign, '›' | '!') || !bold || !screen.row(top).get(1).is_some_and(blank) {
        return None;
    }
    // The box has a colour of its own, or a line above and below when the
    // terminal did not say its colours.
    let color = first.background;
    let edge = |row| screen.row(row).iter().all(|cell| cell.character == EDGE);
    let low = if color == Default::default() {
        (top > 0 && edge(top - 1)).then_some(())?;
        (line + 1..screen.size.rows).rev().find(|row| edge(*row))?
    } else {
        let filled = |row| screen.row(row).iter().all(|cell| cell.background == color);
        (top == 0 || (filled(top - 1) && indented(top - 1))).then_some(())?;
        (top + 1..screen.size.rows)
            .find(|row| !filled(*row))
            .unwrap_or(screen.size.rows)
    };
    (line < low).then_some(())?;
    let rows = (top..low).map(|row| typed(screen.row(row), None));
    let text = rows.collect::<Vec<_>>().join("\n").trim_end().to_owned();
    let shell = sign == '!';
    let empty = text.is_empty() && (line, usize::from(column)) == (top, INDENT);
    let content = match (empty, shell) {
        (true, false) => Content::Empty,
        (true, true) => Content::Shell,
        (false, false) => Content::Draft(text),
        (false, true) => Content::Draft(format!("!{text}")),
    };
    let last = screen.row(top).last()?;
    let footer = top.checked_sub(2).map(|row| screen.row_text(row));
    Some(CodexBox {
        content,
        shell,
        cut: last.character == '↑' && last.flags.contains(CellFlags::DIM),
        menu: footer
            .is_some_and(|row| row.trim_start().starts_with("enter") && row.contains("esc close")),
    })
}

/// The text of a row of the box. What is dim is a hint and not typed. The
/// cursor can stand on the first letter of one.
fn typed(row: &[Cell], cursor: Option<usize>) -> String {
    let dim = |at: usize| {
        row.get(at)
            .is_some_and(|c| c.flags.contains(CellFlags::DIM) && c.character != ' ')
    };
    let mut text = String::new();
    for (at, cell) in row.iter().enumerate().skip(INDENT) {
        let offered = cursor == Some(at) && cell.flags.contains(CellFlags::INVERSE) && dim(at + 1);
        if cell.flags.contains(CellFlags::DIM) || offered {
            text.push(' ');
        } else if cell.character != '\0' {
            text.push(cell.character);
            text.push_str(cell.extra.as_deref().unwrap_or_default());
        }
    }
    text.truncate(text.trim_end().len());
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deliver::fake_claude::FakeClaude;
    use crate::terminal::snapshot_from_vt;

    fn seen(claude: &FakeClaude) -> Option<InputBox> {
        let (columns, rows) = (claude.columns as u16, claude.rows as u16);
        read(&snapshot_from_vt(columns, rows, claude.screen().as_bytes()))
    }

    fn raw(screen: &str) -> Option<InputBox> {
        // The row above the box is where a stash is said.
        read(&snapshot_from_vt(24, 8, format!("\r\n{screen}").as_bytes()))
    }

    fn found(content: Content, stashed: bool) -> Option<InputBox> {
        Some(InputBox {
            shell: content == Content::Shell,
            content,
            stashed,
            cut: false,
            menu: false,
        })
    }

    fn draft(text: &str) -> Content {
        Content::Draft(text.into())
    }

    /// As `agy` 1.6.4 drew it: the sign, the text, and a hint below.
    fn agy(rows: &str, footer: &str, cursor: &str) -> Option<Content> {
        let edge = "─".repeat(40);
        let screen = format!("hint\r\n{edge}\r\n{rows}\r\n{edge}\r\n{footer}{cursor}");
        read_agy(&snapshot_from_vt(40, 12, screen.as_bytes())).map(|b| b.content)
    }

    #[test]
    fn the_box_of_agy_is_read() {
        let grey = "\x1b[38;2;154;160;166m";
        let hint = format!("> {grey}Auto mode: edits approved\x1b[m");
        let shortcuts = "? for shortcuts";
        let at_start = "\x1b[3;3H";
        for rows in [hint.as_str(), ">"] {
            assert_eq!(
                agy(rows, shortcuts, at_start),
                Some(Content::Empty),
                "{rows}"
            );
        }
        let queued = "  Press up to edit queued messages";
        for footer in ["esc to cancel", queued] {
            assert_eq!(agy(">", footer, at_start), Some(Content::Empty), "{footer}");
            assert_eq!(agy("> text", footer, at_start), None, "{footer}");
        }
        assert_eq!(agy("> half 行", "", "\x1b[3;10H"), Some(draft("half 行")));
        let lines = "> one\r\n  two";
        assert_eq!(agy(lines, "", "\x1b[4;6H"), Some(draft("one\ntwo")));
        // The cursor at the start of a text: no hint below shows that.
        assert_eq!(agy("> text", "", at_start), None);
        let bash = " activated bash mode · esc to cancel";
        assert_eq!(agy("!", bash, at_start), Some(Content::Shell));
        assert_eq!(agy("! env", bash, "\x1b[3;6H"), Some(Content::Shell));
        // Nobody knows with another hint, and there is no box in a question.
        assert_eq!(agy(">", "press ctrl+c again to exit", at_start), None);
        assert_eq!(agy("  text", shortcuts, at_start), None);
        assert_eq!(agy(">", shortcuts, "\x1b[1;1H"), None);
    }

    /// Renders an `agy` 1.6.5 screen with an optional background task list and
    /// footer below a second full-width edge (#512).
    fn agy_with_tasks(
        cols: usize,
        box_rows: &str,
        tasks: &[&str],
        footer: &str,
        cursor: &str,
    ) -> Option<Content> {
        let edge = format!("\x1b[38;2;60;64;67m{}\x1b[m", "─".repeat(cols));
        let mut screen = format!("hint\r\n{edge}\r\n{box_rows}\r\n{edge}");
        if !tasks.is_empty() {
            for task in tasks {
                screen.push_str("\r\n");
                screen.push_str(task);
            }
            screen.push_str("\r\n");
            screen.push_str(&edge);
        }
        screen.push_str("\r\n");
        screen.push_str(footer);
        screen.push_str(cursor);
        read_agy(&snapshot_from_vt(cols as u16, 30, screen.as_bytes())).map(|b| b.content)
    }

    #[test]
    fn agy_box_with_background_tasks_is_read() {
        let t1 = "  ● [19:33:52] cargoq test --lib … running";
        let t2 = "  ● [19:34:05] cargoq clippy --workspace … running";
        let footer_1 =
            "? for shortcuts                      auto · … · medium · 1 task(s) · /tasks";
        let footer_2 =
            "? for shortcuts                      auto · … · medium · 2 task(s) · /tasks";
        let at_start = "\x1b[3;3H";

        // No tasks (baseline), 1 task, and 2 tasks at 80 columns.
        assert_eq!(
            agy_with_tasks(80, ">", &[], "? for shortcuts", at_start),
            Some(Content::Empty)
        );
        assert_eq!(
            agy_with_tasks(80, ">", &[t1], footer_1, at_start),
            Some(Content::Empty)
        );
        assert_eq!(
            agy_with_tasks(80, ">", &[t1, t2], footer_2, at_start),
            Some(Content::Empty)
        );
        // Empty box with grey hint and working footers.
        let grey = "\x1b[38;2;154;160;166m";
        let hint = format!("> {grey}Auto mode: edits approved\x1b[m");
        assert_eq!(
            agy_with_tasks(80, &hint, &[t1], footer_1, at_start),
            Some(Content::Empty)
        );
        let work_footer =
            "esc to cancel                        auto · … · medium · 1 task(s) · /tasks";
        assert_eq!(
            agy_with_tasks(80, ">", &[t1], work_footer, at_start),
            Some(Content::Empty)
        );
        // Draft, multi-line draft, and shell mode remain protected with tasks.
        assert_eq!(
            agy_with_tasks(
                80,
                "> my draft",
                &[t1],
                "auto · 1 task(s) · /tasks",
                "\x1b[3;11H"
            ),
            Some(draft("my draft"))
        );
        assert_eq!(
            agy_with_tasks(
                80,
                "> one\r\n  two",
                &[t1],
                "auto · 1 task(s) · /tasks",
                "\x1b[4;6H"
            ),
            Some(draft("one\ntwo"))
        );
        assert_eq!(
            agy_with_tasks(
                80,
                "!",
                &[t1],
                " activated bash mode · esc to cancel",
                at_start
            ),
            Some(Content::Shell)
        );
        assert_eq!(
            agy_with_tasks(80, "! ls", &[t1], "auto · 1 task(s) · /tasks", "\x1b[3;5H"),
            Some(Content::Shell)
        );

        // Narrower terminals: 40 cols and 30 cols (task line and footer wrap).
        let narrow_footer = "? for shortcuts  1 task(s) · /tasks";
        assert_eq!(
            agy_with_tasks(40, ">", &[t1], narrow_footer, at_start),
            Some(Content::Empty)
        );
        let wrapped_footer = "? for shortcuts\r\n1 task(s) · /tasks";
        assert_eq!(
            agy_with_tasks(30, ">", &[t1], wrapped_footer, at_start),
            Some(Content::Empty)
        );

        // Existing checks and unrecognized text are still refused.
        // Missing `>` sign.
        assert_eq!(
            agy_with_tasks(80, "  text", &[t1], footer_1, at_start),
            None
        );
        // Cursor outside the input box (in the task row or above the box).
        assert_eq!(agy_with_tasks(80, ">", &[t1], footer_1, "\x1b[5;3H"), None);
        assert_eq!(agy_with_tasks(80, ">", &[t1], footer_1, "\x1b[1;1H"), None);
        // Unrecognized row inside the task list section.
        assert_eq!(
            agy_with_tasks(80, ">", &["  1. Yes, allow command"], footer_1, at_start),
            None
        );
        // Unrecognized footer with a task list section.
        assert_eq!(
            agy_with_tasks(80, ">", &[t1], "press ctrl+c again to exit", at_start),
            None
        );
        // `? for shortcuts` without `N task(s) · /tasks` when a 3rd edge exists.
        assert_eq!(
            agy_with_tasks(80, ">", &[t1], "? for shortcuts", at_start),
            None
        );
        // Draft with an unrecognized footer behind a 3rd edge.
        assert_eq!(
            agy_with_tasks(80, "> mine", &[t1], "press enter to confirm", "\x1b[3;7H"),
            None
        );
        // `0 task(s) · /tasks` is not a valid task-list footer.
        assert_eq!(
            agy_with_tasks(
                80,
                ">",
                &[t1],
                "? for shortcuts  0 task(s) · /tasks",
                at_start
            ),
            None
        );
        // Different border color on the task-list bottom edge.
        let edge = format!("\x1b[38;2;60;64;67m{}\x1b[m", "─".repeat(80));
        let red_edge = format!("\x1b[31m{}\x1b[m", "─".repeat(80));
        let mismatch =
            format!("hint\r\n{edge}\r\n>\r\n{edge}\r\n{t1}\r\n{red_edge}\r\n{footer_1}{at_start}");
        assert_eq!(
            read_agy(&snapshot_from_vt(80, 30, mismatch.as_bytes())),
            None
        );
        // Empty task list section between two edges.
        let empty_list =
            format!("hint\r\n{edge}\r\n>\r\n{edge}\r\n   \r\n{edge}\r\n{footer_1}{at_start}");
        assert_eq!(
            read_agy(&snapshot_from_vt(80, 30, empty_list.as_bytes())),
            None
        );
    }

    #[test]
    fn agy_resting_background_reads_only_resting_complete_footers() {
        let edge = format!("\x1b[38;2;60;64;67m{}\x1b[m", "─".repeat(80));
        let t1 = "  ● [19:33:52] cargo test … running";
        let make = |footer: &str| {
            let s = format!("hint\r\n{edge}\r\n>\r\n{edge}\r\n{t1}\r\n{edge}\r\n{footer}\x1b[3;3H");
            snapshot_from_vt(80, 30, s.as_bytes())
        };
        assert_eq!(
            agy_resting_background(&make(
                "? for shortcuts  auto · … · medium · 1 task(s) · /tasks"
            )),
            Some(vec![("task", 1)])
        );
        assert_eq!(
            agy_resting_background(&make(
                "? for shortcuts  auto · … · medium · 2 task(s) · /tasks"
            )),
            Some(vec![("task", 2)])
        );
        assert_eq!(
            agy_resting_background(&make(
                "? for shortcuts  auto · … · medium · 1 subagent · /agents"
            )),
            Some(vec![("subagent", 1)])
        );
        assert_eq!(
            agy_resting_background(&make(
                "? for shortcuts  auto · 1 task(s) · /tasks · 1 subagent · /agents"
            )),
            Some(vec![("task", 1), ("subagent", 1)])
        );
        for bad in [
            "esc to cancel  auto · 1 task(s) · /tasks",
            "Press up to edit queued messages  auto · 1 task(s) · /tasks",
            "? for shortcuts  auto · 1 tas",
            "? for shortcuts  auto · 1 subag",
            "? for shortcuts  auto · 1 task(s) · /tasks · 1 subag",
            "? for shortcuts  auto · 1 task(s) · /tasks · extra",
            "? for shortcuts  auto · 1 task(s) · /tasks · ",
            "? for shortcuts  auto · 0 task(s) · /tasks",
            "? for shortcuts",
        ] {
            assert_eq!(agy_resting_background(&make(bad)), None, "{bad}");
        }
    }

    #[test]
    fn agy_box_with_overflow_indicator_excludes_indicator_from_draft() {
        let edge = format!("\x1b[38;2;60;64;67m{}\x1b[m", "─".repeat(80));
        let grey = "\x1b[38;2;154;160;166m";
        for (indicator, dim) in [
            ("↑ 1 more lines", false),
            ("↑ 4 more lines", false),
            ("↑ 2 more lines", true),
        ] {
            let first = if dim {
                format!("> \x1b[2m{indicator}\x1b[m")
            } else {
                format!("> {grey}{indicator}\x1b[m")
            };
            let body = (2..=14)
                .map(|n| format!("  line {n}"))
                .collect::<Vec<_>>()
                .join("\r\n");
            let screen = format!("hint\r\n{edge}\r\n{first}\r\n{body}\r\n{edge}\r\n\x1b[16;10H");
            let expected = (2..=14)
                .map(|n| format!("line {n}"))
                .collect::<Vec<_>>()
                .join("\n");
            let found = read_agy(&snapshot_from_vt(80, 30, screen.as_bytes()));
            assert_eq!(
                found.map(|b| b.content),
                Some(draft(&expected)),
                "{indicator} dim={dim}"
            );
        }
        // Degenerate single-row box with only `↑ 1 more lines`: never Empty.
        let single = format!(
            "hint\r\n{edge}\r\n> {grey}↑ 1 more lines\x1b[m\r\n{edge}\r\n? for shortcuts\x1b[3;3H"
        );
        assert_eq!(
            read_agy(&snapshot_from_vt(80, 30, single.as_bytes())).map(|b| b.content),
            Some(draft(""))
        );
        // Combined with a trailing newline row (blank row where the cursor sits).
        let trailing = format!(
            "hint\r\n{edge}\r\n> {grey}↑ 1 more lines\x1b[m\r\n  line 2\r\n  line 3\r\n  \r\n{edge}\r\n\x1b[6;3H"
        );
        assert_eq!(
            read_agy(&snapshot_from_vt(80, 30, trailing.as_bytes())).map(|b| b.content),
            Some(draft("line 2\nline 3\n"))
        );
        // Combined with a background task list below the box.
        let t1 = "  ● [19:33:52] cargoq test --lib … running";
        let footer = "auto · … · medium · 1 task(s) · /tasks";
        let both = format!(
            "hint\r\n{edge}\r\n> {grey}↑ 1 more lines\x1b[m\r\n  line 2\r\n  line 3\r\n{edge}\r\n{t1}\r\n{edge}\r\n{footer}\x1b[5;9H"
        );
        assert_eq!(
            read_agy(&snapshot_from_vt(80, 30, both.as_bytes())).map(|b| b.content),
            Some(draft("line 2\nline 3"))
        );
    }

    #[test]
    fn an_empty_box_is_empty_with_or_without_its_placeholder() {
        let mut claude = FakeClaude::default();
        assert_eq!(seen(&claude), found(Content::Empty, false));
        claude.working = true;
        assert_eq!(seen(&claude), found(Content::Empty, false));
        claude.stash = Some(("old".into(), false));
        assert_eq!(seen(&claude), found(Content::Empty, true));
        claude.inline = true;
        assert_eq!(seen(&claude), found(Content::Empty, true));
        let edge = "─".repeat(24);
        let bare = format!("{edge}\r\n❯\r\n{edge}\r\n  status\x1b[3;3H");
        assert_eq!(raw(&bare), found(Content::Empty, false));
        // Without the row above it nobody knows of a stash, nor without one
        // below it.
        let low = format!("\x1b[5;1Hhint\r\n{edge}\r\n❯\r\n{edge}\x1b[7;3H");
        assert_eq!(read(&snapshot_from_vt(24, 8, low.as_bytes())), None);
        let top = format!("{edge}\r\n❯\r\n{edge}\r\n  status\x1b[2;3H");
        assert_eq!(
            read(&snapshot_from_vt(
                24,
                8,
                format!("\x1b[?1049h{top}").as_bytes()
            )),
            None
        );
    }

    #[test]
    fn a_draft_is_read_in_every_form() {
        for (text, want) in [
            ("my draft", "my draft"),
            ("one\ntwo", "one\ntwo"),
            ("see /tmp/x now", "see /tmp/x now"),
            ("Try \"fix lint errors\"", "Try \"fix lint errors\""),
            ("   ", ""),
            ("!ls", "ls"),
            ("a\nb\nc\nd\ne\nf", "[Pasted text #1 +5 lines]"),
        ] {
            for (inline, stashed) in [(false, false), (false, true), (true, false), (true, true)] {
                let mut claude = FakeClaude::with_draft(text);
                claude.inline = inline;
                claude.stash = stashed.then(|| ("old".into(), false));
                let mut want = found(draft(want), stashed).unwrap();
                want.shell = text.starts_with('!');
                assert_eq!(seen(&claude), Some(want), "{text:?} {inline}");
            }
        }
    }

    #[test]
    fn the_text_in_front_of_the_cursor_is_read() {
        let edge = "─".repeat(24);
        let screen = |rows: &str, cursor: &str| {
            let screen = format!("hint\r\n{edge}\r\n{rows}\r\n{edge}\r\n on{cursor}");
            before_cursor(&snapshot_from_vt(24, 8, screen.as_bytes()))
        };
        let some = |text: &str| Some(text.to_owned());
        assert_eq!(screen("❯ hello", "\x1b[3;6H"), some("hel"));
        assert_eq!(screen("❯ 標題", "\x1b[3;7H"), some("標題"));
        assert_eq!(screen("❯ one\r\n  two", "\x1b[4;5H"), some("one\ntw"));
        assert_eq!(screen("❯ one\r\n  two", "\x1b[3;6H"), some("one"));
        assert_eq!(screen("! ls", "\x1b[3;5H"), some("!ls"));
        assert_eq!(screen("❯ \x1b[2mTry it\x1b[m", "\x1b[3;3H"), some(""));
        assert_eq!(screen("❯ hello", "\x1b[1;1H"), None);
    }

    #[test]
    fn a_draft_taller_than_the_box_is_a_draft() {
        let mut claude = FakeClaude::default();
        claude.text = (0..14).map(|n| format!("row {n}\n")).collect();
        let Some(InputBox {
            content: Content::Draft(text),
            stashed: false,
            shell: false,
            cut: true,
            menu: false,
        }) = seen(&claude)
        else {
            panic!("{:?}", seen(&claude));
        };
        assert!(text.starts_with("row 5\nrow 6"), "{text}");
    }

    #[test]
    fn a_menu_hides_whether_a_draft_is_stashed() {
        for text in ["/co", "see @src/del", "please /co"] {
            for (columns, inline) in [(60, false), (24, false), (60, true), (24, true)] {
                let mut claude = FakeClaude::with_draft(text);
                (claude.columns, claude.inline) = (columns, inline);
                claude.stash = Some(("old".into(), false));
                let found = seen(&claude).expect("a box");
                assert!(found.menu && !found.stashed, "{text} {columns} {inline}");
                claude.menu_closed = true;
                let found = seen(&claude).expect("a box");
                assert!(!found.menu && found.stashed, "{text} {columns} {inline}");
            }
        }
    }

    #[test]
    fn what_the_program_offers_behind_the_text_is_not_typed() {
        for (text, offers) in [("please /co", "py +5"), ("", "Try it")] {
            let mut claude = FakeClaude::with_draft(text);
            (claude.inline, claude.offers) = (true, Some(offers));
            let content = match text {
                "" => Content::Empty,
                _ => Content::Draft(text.into()),
            };
            assert_eq!(seen(&claude).expect("a box").content, content);
        }
    }

    /// With `padding` it starts where the rows of a menu start.
    #[test]
    fn a_status_line_is_not_a_menu() {
        for text in ["my draft", "please /co"] {
            for inline in [false, true] {
                let mut claude = FakeClaude::with_draft(text);
                claude.inline = inline;
                claude.status_line = Some("    my status");
                claude.menu_closed = true;
                let found = seen(&claude).expect("a box");
                assert!(!found.menu, "{text} {inline}");
                claude.menu_closed = false;
                let found = seen(&claude).expect("a box");
                assert_eq!(found.menu, text != "my draft", "{text} {inline}");
            }
        }
    }

    /// The last row of a menu can be the rest of a description.
    #[test]
    fn a_menu_whose_last_row_is_broken_is_one() {
        let edge = "─".repeat(24);
        let menu = "  ❯ /copy    Copy the\r\n             last one";
        let screen = format!("\x1b[?1049h{menu}\r\n{edge}\r\n❯ /co\r\n{edge}\r\n  on\x1b[4;6H");
        let found = read(&snapshot_from_vt(24, 8, screen.as_bytes())).expect("a box");
        assert!(found.menu, "{found:?}");
    }

    #[test]
    fn shell_mode_without_a_command_is_not_empty() {
        let mut claude = FakeClaude::default();
        claude.shell = true;
        assert_eq!(seen(&claude), found(Content::Shell, false));
    }

    #[test]
    fn a_named_session_and_a_narrow_window_are_read() {
        for (columns, inline) in [(24, false), (50, false), (100, false), (24, true)] {
            let mut claude = FakeClaude::with_draft("abc");
            claude.inline = inline;
            claude.columns = columns;
            claude.name = "rusterm:context-usage".into();
            claude.stash = Some(("old".into(), false));
            assert_eq!(seen(&claude), found(draft("abc"), true), "{columns}");
        }
    }

    #[test]
    fn lines_in_the_conversation_are_not_the_box() {
        let mut claude = FakeClaude::default();
        claude.sent = vec!["one".into(), "two".into()];
        assert_eq!(seen(&claude), found(Content::Empty, false));
    }

    #[test]
    fn without_a_whole_box_nothing_is_read() {
        let mut claude = FakeClaude::default();
        claude.question = true;
        assert_eq!(seen(&claude), None, "a question");

        let edge = "─".repeat(24);
        let red = format!("\x1b[31m{edge}\x1b[m");
        for (what, screen) in [
            ("a shell", "$ ls\r\n$ ".to_owned()),
            ("one edge", format!("❯ abc\r\n{edge}\x1b[2;6H")),
            (
                "another color",
                format!("{red}\r\n❯ abc\r\n{edge}\x1b[3;6H"),
            ),
            ("no sign", format!("{edge}\r\n  abc\r\n{edge}\x1b[3;6H")),
            ("nothing inside", format!("{edge}\r\n{edge}\x1b[2;1H")),
            (
                "the cursor is somewhere else",
                format!("{edge}\r\n❯ abc\r\n{edge}\r\n$ \x1b[5;3H"),
            ),
            (
                "a short edge",
                format!("{edge}\r\n❯ abc\r\n{}\x1b[3;6H", "─".repeat(20)),
            ),
        ] {
            assert_eq!(raw(&screen), None, "{what}");
        }
    }
}
