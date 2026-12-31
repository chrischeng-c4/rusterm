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

fn char_width(c: char) -> usize {
    UnicodeWidthChar::width(c).unwrap_or(0)
}

fn is_no_width(c: char) -> bool {
    matches!(c, '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}')
}

fn is_symbol(c: char) -> bool {
    matches!(c, '\u{2600}'..='\u{27bf}' | '\u{1f000}'..='\u{1faff}')
}

/// Normalizes text to composed Unicode and drops control / zero-width chars,
/// keeping tabs (`\t`), ASCII spaces, and fullwidth spaces so internal spacing
/// stays strict while tab expansion on screen can still match.
fn normalize_chars(text: &str) -> Vec<char> {
    let text = objc2_foundation::NSString::from_str(text).precomposedStringWithCanonicalMapping();
    let text = text.to_string();
    text.chars()
        .filter(|&c| (c == '\t' || !c.is_control()) && !is_no_width(c))
        .collect()
}

/// Checks a cut `agy` input box (`↑ N more lines` above `seen`) without relying
/// on exact line-break positions inside wrapped paragraphs (#540).
///
/// Because the hidden prefix cannot be seen on screen, this refuses whenever
/// uncertain and requires ALL of:
/// 1. `hidden >= 1`, `cols >= 6`, and `visible` contains at least one
///    non-whitespace, non-symbol visible character (rejects blank-only tails).
/// 2. **Wrap-independent, paragraph-strict visible tail match**:
///    - Every `\n` inside the visible suffix corresponds to a row boundary in
///      `visible` (no merged paragraphs, no added/missing blank lines, and
///      trailing `\n` matches a trailing empty row).
///    - Within each paragraph, joining its visible rows (allowing ASCII `' '`
///      or `\t` to be omitted only at soft-wrap boundaries between rows of the
///      same paragraph; preserving internal spaces and `\u{3000}`; allowing
///      `\t` to match 0..=8 ASCII spaces) equals the full paragraph — or a
///      suffix of the first visible paragraph when the cut falls mid-paragraph.
///    - Trailing Unicode whitespace on a paragraph is ignored to match what
///      `input_box::typed()` trims.
///    - Emoji/symbols in `visible` must match symbols present in that same
///      visible paragraph slice (never borrowed from the hidden prefix), and a
///      mid-paragraph cut must hide at least one non-symbol character (or a
///      whitespace run at least `width_lo` wide).
/// 3. **Tight hidden-prefix line-count bound**:
///    - For the exact missing prefix `text[..cut]`, compute `[min_h, max_h]`
///      paragraph-by-paragraph:
///      - `width_hi = cols - 2` (max columns after `> ` / `  `).
///      - `width_lo = max(cols - 4, max_visible_row_width).min(width_hi)`.
///      - Empty paragraph: `[1, 1]`.
///      - Non-empty paragraph: `min` is greedy char-wrap at `width_hi` dropping
///        ASCII space runs at wrap breaks (treating `\t` as width 0); `max` is
///        `max(wrap_char, wrap_word)` at `width_lo` (treating `\t` as advancing
///        to the next 8-column stop).
///    - `text[..cut]` must be non-empty and `hidden` must lie within
///      `[min_h, max_h]`.
///
/// Limitation: a few unseen characters typed on the same first line of a tall
/// wrapped paragraph cannot be detected from the screen alone if the resulting
/// hidden line count stays within `[min_h, max_h]`. Pre-paste quiet checks and
/// `now.typed != writes` still guard against that window.
fn holds_cut(screen: &Snapshot, text: &str, seen: &str, hidden: usize) -> bool {
    let cols = usize::from(screen.size.columns);
    if hidden == 0 || cols < 6 {
        return false;
    }
    let visible: Vec<&str> = seen.split('\n').map(str::trim_end).collect();
    if visible.is_empty() {
        return false;
    }
    let visible_chars: Vec<Vec<char>> = visible.iter().map(|r| normalize_chars(r)).collect();
    let has_content = visible_chars
        .iter()
        .flatten()
        .any(|&c| !c.is_whitespace() && !is_symbol(c));
    if !has_content {
        return false;
    }

    let width_hi = cols - 2;
    let max_obs = visible
        .iter()
        .map(|row| row.chars().map(char_width).sum::<usize>())
        .max()
        .unwrap_or(0);
    let width_lo = cols.saturating_sub(4).max(max_obs).min(width_hi);

    let paras: Vec<Vec<char>> = text.split('\n').map(normalize_chars).collect();
    // Match paragraphs from the end backward so every hard `\n` aligns with a
    // row boundary and the cut point cleanly separates hidden from visible text.
    let mut memo = std::collections::HashSet::new();
    match_tail(
        &paras,
        &visible_chars,
        paras.len(),
        visible_chars.len(),
        hidden,
        width_lo,
        width_hi,
        &mut memo,
    )
}

#[allow(clippy::too_many_arguments)]
fn match_tail(
    paras: &[Vec<char>],
    rows: &[Vec<char>],
    para_end: usize,
    row_end: usize,
    hidden: usize,
    width_lo: usize,
    width_hi: usize,
    memo: &mut std::collections::HashSet<(usize, usize)>,
) -> bool {
    if para_end == 0 || row_end == 0 {
        return false;
    }
    if !memo.insert((para_end, row_end)) {
        return false;
    }
    let p_idx = para_end - 1;
    let para = trim_end_ws(&paras[p_idx]);

    // Case 1: This paragraph is completely visible (`rows[start..row_end]`),
    // and we continue matching earlier paragraphs (or stop if `start == 0`).
    for start in (0..row_end).rev() {
        let group = &rows[start..row_end];
        if !para_matches_rows(para, group) {
            continue;
        }
        if start == 0 {
            // Exact boundary between paragraphs `0..p_idx` (hidden) and `p_idx..` (visible).
            if hidden_range_matches(&paras[..p_idx], None, hidden, width_lo, width_hi) {
                return true;
            }
        } else if match_tail(paras, rows, p_idx, start, hidden, width_lo, width_hi, memo) {
            return true;
        }
    }

    // Case 2: The cut lands INSIDE this paragraph (`rows[0..row_end]` matches a
    // suffix of `para`, and the non-empty prefix before the cut is hidden).
    let group = &rows[..row_end];
    if !para.is_empty() && group.iter().all(|r| !r.is_empty()) {
        for cut in matching_prefix_cuts(para, group) {
            if cut == 0 {
                continue;
            }
            let hidden_prefix = trim_end_ws(&para[..cut]);
            let valid_hidden_prefix =
                hidden_prefix.iter().any(|&c| !is_symbol(c)) || cut >= width_lo;
            if valid_hidden_prefix
                && hidden_range_matches(
                    &paras[..p_idx],
                    Some(&para[..cut]),
                    hidden,
                    width_lo,
                    width_hi,
                )
            {
                return true;
            }
        }
    }
    false
}

/// Trims trailing Unicode whitespace to stay consistent with `input_box::typed()`.
/// Internal spaces and internal `\u{3000}` remain intact and are strictly matched.
fn trim_end_ws(chars: &[char]) -> &[char] {
    let end = chars
        .iter()
        .rposition(|&c| !c.is_whitespace())
        .map_or(0, |idx| idx + 1);
    &chars[..end]
}

/// Returns whether `para` (already trailing-whitespace trimmed) matches `rows`
/// completely (allowing leading dropped symbols).
fn para_matches_rows(para: &[char], rows: &[Vec<char>]) -> bool {
    if rows.is_empty() {
        return false;
    }
    if para.is_empty() {
        return rows.len() == 1 && rows[0].is_empty();
    }
    if rows.iter().any(Vec::is_empty) {
        return false;
    }
    matching_prefix_cuts(para, rows)
        .into_iter()
        .any(|cut| para[..cut].iter().all(|&c| is_symbol(c)))
}

/// Iteratively matches `rows` from the end of `para` backward and returns all
/// `cut` positions in `0..=para.len()` such that `para[cut..]` matches `rows`.
///
/// Anchoring at the end avoids per-cut rescans, removes recursion/stack-depth
/// risk, and has no fixed character-count cutoff on long wrapped paragraphs.
fn matching_prefix_cuts(para: &[char], rows: &[Vec<char>]) -> Vec<usize> {
    if para.is_empty() || rows.is_empty() || rows.iter().any(Vec::is_empty) {
        return Vec::new();
    }
    let row_chars: usize = rows.iter().map(Vec::len).sum();
    let para_tabs = para.iter().filter(|&&c| c == '\t').count();
    if row_chars > para.len() + para_tabs * 7 {
        return Vec::new();
    }

    let last_row = rows.len() - 1;
    let last_len = rows[last_row].len();
    let mut stack: Vec<(usize, usize, usize)> = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut cuts = Vec::new();

    // Allow skipping trailing symbols that the terminal may drop at line end.
    let mut end = para.len();
    loop {
        if visited.insert((end, last_row, last_len)) {
            stack.push((end, last_row, last_len));
        }
        if end > 0 && is_symbol(para[end - 1]) {
            end -= 1;
        } else {
            break;
        }
    }

    while let Some((p, r, c)) = stack.pop() {
        if c == 0 {
            if r == 0 {
                cuts.push(p);
                continue;
            }
            let prev_len = rows[r - 1].len();
            // Soft-wrap boundary between `rows[r - 1]` and `rows[r]`:
            // allow skipping zero or more ASCII spaces or tabs in `para`.
            let mut np = p;
            loop {
                if visited.insert((np, r - 1, prev_len)) {
                    stack.push((np, r - 1, prev_len));
                }
                if np > 0 && matches!(para[np - 1], ' ' | '\t') {
                    np -= 1;
                } else {
                    break;
                }
            }
            continue;
        }

        if p == 0 {
            continue;
        }

        let want = rows[r][c - 1];
        let have = para[p - 1];
        if have == want && visited.insert((p - 1, r, c - 1)) {
            stack.push((p - 1, r, c - 1));
        }
        // Symbols (emoji) may be partially dropped by the terminal.
        if is_symbol(have) && visited.insert((p - 1, r, c)) {
            stack.push((p - 1, r, c));
        }
        // A tab may expand to 0..=8 ASCII spaces on screen.
        if have == '\t' {
            for k in 0..=8.min(c) {
                if k > 0 && rows[r][c - k] != ' ' {
                    break;
                }
                if visited.insert((p - 1, r, c - k)) {
                    stack.push((p - 1, r, c - k));
                }
            }
        }
    }

    cuts
}

/// Verifies `hidden` against the tight `[min_lines, max_lines]` range computed
/// from the hidden paragraphs and optional mid-paragraph prefix.
fn hidden_range_matches(
    hidden_full_paras: &[Vec<char>],
    hidden_partial_para: Option<&[char]>,
    hidden: usize,
    width_lo: usize,
    width_hi: usize,
) -> bool {
    if hidden_full_paras.is_empty() && hidden_partial_para.is_none() {
        return false;
    }
    let mut min_total = 0usize;
    let mut max_total = 0usize;
    for para in hidden_full_paras {
        let (lo, hi) = para_line_bounds(para, width_lo, width_hi);
        min_total += lo;
        max_total += hi;
    }
    if let Some(partial) = hidden_partial_para {
        let trimmed = trim_end_ws(partial);
        if trimmed.is_empty() {
            // Only whitespace preceded the cut: require at least `width_lo`
            // columns and bound lines by the actual hidden width (allowing
            // trailing wrap whitespace right before the cut to be dropped).
            let partial_w = ws_width(partial);
            if partial_w < width_lo {
                return false;
            }
            let min_lines = (partial_w / width_hi).max(1);
            let max_lines = wrap_char_count(partial, width_lo).max(min_lines);
            min_total += min_lines;
            max_total += max_lines;
        } else {
            let (lo, hi) = para_line_bounds(trimmed, width_lo, width_hi);
            min_total += lo;
            max_total += hi;
        }
    }
    min_total > 0 && (min_total..=max_total).contains(&hidden)
}

fn ws_width(chars: &[char]) -> usize {
    let mut used = 0usize;
    for &ch in chars {
        used += if ch == '\t' {
            8 - (used % 8)
        } else {
            char_width(ch)
        };
    }
    used
}

fn para_line_bounds(para: &[char], width_lo: usize, width_hi: usize) -> (usize, usize) {
    let trimmed = trim_end_ws(para);
    if trimmed.is_empty() {
        return (1, 1);
    }
    let min_lines = wrap_char_drop_ws_count(trimmed, width_hi);
    let max_char = wrap_char_count(trimmed, width_lo);
    let max_word = wrap_word_count(trimmed, width_lo);
    let max_lines = max_char.max(max_word).max(min_lines);
    (min_lines, max_lines)
}

/// Greedy character-wrap line count that drops ASCII space/tab runs at wrap
/// breaks and treats `\t` as width 0, yielding a sound lower bound at `width`.
fn wrap_char_drop_ws_count(para: &[char], width: usize) -> usize {
    let mut lines = 1usize;
    let mut used = 0usize;
    let mut i = 0usize;
    while i < para.len() {
        let ch = para[i];
        let cw = if ch == '\t' { 0 } else { char_width(ch) };
        if used > 0 && used + cw > width {
            lines += 1;
            used = 0;
            while i < para.len() && matches!(para[i], ' ' | '\t') {
                i += 1;
            }
            continue;
        }
        used += cw;
        i += 1;
    }
    lines
}

fn tab_or_char_width(ch: char, used: usize) -> usize {
    if ch == '\t' {
        8 - (used % 8)
    } else {
        char_width(ch)
    }
}

fn wrap_char_count(para: &[char], width: usize) -> usize {
    let mut lines = 1usize;
    let mut used = 0usize;
    for &ch in para {
        let cw = tab_or_char_width(ch, used);
        if used > 0 && used + cw > width {
            lines += 1;
            used = 0;
        }
        used += tab_or_char_width(ch, used);
    }
    lines
}

fn wrap_word_count(para: &[char], width: usize) -> usize {
    let mut lines = 1usize;
    let mut used = 0usize;
    let mut i = 0usize;
    while i < para.len() && para[i] == ' ' {
        if used > 0 && used + 1 > width {
            lines += 1;
            used = 0;
        }
        used += 1;
        i += 1;
    }
    while i < para.len() {
        let ws_start = i;
        while i < para.len() && para[i] == ' ' {
            i += 1;
        }
        let ws_len = i - ws_start;
        let word_start = i;
        while i < para.len() && para[i] != ' ' {
            i += 1;
        }
        let word = &para[word_start..i];
        if word.is_empty() {
            break;
        }
        let mut word_w = 0usize;
        let mut col = used + ws_len;
        for &ch in word {
            let cw = tab_or_char_width(ch, col);
            word_w += cw;
            col += cw;
        }
        if used == 0 {
            if word_w <= width {
                used = word_w;
            } else {
                push_long_word_count(word, width, &mut used, &mut lines);
            }
        } else if used + ws_len + word_w <= width {
            used += ws_len + word_w;
        } else {
            lines += 1;
            used = 0;
            if word_w <= width {
                used = word_w;
            } else {
                push_long_word_count(word, width, &mut used, &mut lines);
            }
        }
    }
    lines
}

fn push_long_word_count(word: &[char], width: usize, used: &mut usize, lines: &mut usize) {
    for &ch in word {
        let cw = tab_or_char_width(ch, *used);
        if *used > 0 && *used + cw > width {
            *lines += 1;
            *used = 0;
        }
        *used += tab_or_char_width(ch, *used);
    }
}
