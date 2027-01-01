//! A stand-in for Antigravity CLI that draws and takes keys as `agy` 1.6.4 did
//! when it was measured (docs/agy.md).

// Each test program uses its own part of this.
#![allow(dead_code)]

/// From so many lines on a paste is shown as a mark.
const MARKS_LINES: usize = 30;
/// The same for one line, from so many letters on.
const MARKS_CHARS: usize = 1000;

#[derive(Clone)]
pub struct FakeAgy {
    pub columns: usize,
    /// What is in the box, with the whole text of a paste in the place of its
    /// mark.
    pub text: String,
    /// The mark that is shown for it.
    mark: Option<String>,
    /// A `!` was typed into the empty box.
    pub shell: bool,
    pub working: bool,
    /// `permission` or `question`: it waits for an answer.
    pub asks: Option<&'static str>,
    /// It asks as soon as something is pasted.
    pub asks_after_paste: bool,
    pub ignores_enter: bool,
    /// The mark of a paste names so much more than was pasted.
    pub miscounts: usize,
    /// It draws no hint below the empty box, as a version that changed it.
    pub other_footer: bool,
    pub sent: Vec<String>,
    /// Enter at a question: what is chosen there allows.
    pub allowed: usize,
    /// Background task rows drawn between the input box and a second edge, as
    /// `agy` 1.6.5 drew them (#512). Each entry should include `● [HH:MM:SS] …`.
    pub tasks: Vec<String>,
    /// Optional footer override when tasks are shown (e.g. an unrecognized
    /// footer or a custom count string).
    pub task_footer: Option<String>,
    /// Maximum visible content rows inside the input box. When the wrapped
    /// message exceeds this, row 0 is replaced with `↑ N more lines`.
    pub max_box_rows: Option<usize>,
    /// Columns left unused at the right edge when wrapping inside the box.
    pub right_margin: usize,
    /// Wrap on ASCII word boundaries instead of strictly by character width.
    pub wrap_words: bool,
    /// Draw the `↑ N more lines` indicator with SGR dim (`\x1b[2m`).
    pub dim_overflow: bool,
    /// Shift the displayed `N` in `↑ N more lines` by this amount (to test
    /// mismatched hidden-line counts).
    pub hidden_delta: isize,
    /// Replace one visible line (0-indexed among the visible rows below the
    /// indicator) to test content-mismatch rejection.
    pub tamper_visible: Option<(usize, String)>,
    /// Override the `>` / `!` sign on the first row inside the box.
    pub sign_override: Option<char>,
    /// Made-up stand-in for `agy`'s unreported satisfaction survey (#477, #560):
    /// covers the box with no `─` input box and hides the cursor while still
    /// reporting `idle`. The real screen of the survey is not recorded.
    pub survey: bool,
    /// Older prompts recalled by Up/Down when no survey or question is open.
    pub history: Vec<String>,
    /// Index into `history` from the newest end (`None` = empty/current draft).
    pub history_pos: Option<usize>,
    /// Override the task-list bottom border color with SGR red.
    pub task_edge_red: bool,
    /// Skip drawing the second border below the task list.
    pub no_task_edge: bool,
}

impl Default for FakeAgy {
    fn default() -> Self {
        Self {
            columns: 100,
            text: String::new(),
            mark: None,
            shell: false,
            working: false,
            asks: None,
            asks_after_paste: false,
            ignores_enter: false,
            miscounts: 0,
            other_footer: false,
            sent: Vec::new(),
            allowed: 0,
            tasks: Vec::new(),
            task_footer: None,
            max_box_rows: None,
            right_margin: 0,
            wrap_words: false,
            dim_overflow: false,
            hidden_delta: 0,
            tamper_visible: None,
            sign_override: None,
            survey: false,
            history: Vec::new(),
            history_pos: None,
            task_edge_red: false,
            no_task_edge: false,
        }
    }
}

impl FakeAgy {
    pub fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let lines = text.matches('\n').count() + 1;
        let chars = text.chars().count();
        if self.text.is_empty() {
            if lines >= MARKS_LINES {
                let lines = lines + self.miscounts;
                self.mark = Some(format!("[Pasted text #1 +{lines} lines]"));
            } else if chars >= MARKS_CHARS {
                let chars = chars + self.miscounts;
                self.mark = Some(format!("[Pasted text #1 {chars} chars]"));
            }
        }
        self.text.push_str(&text);
    }

    pub fn key(&mut self, bytes: &[u8]) {
        let mut left = String::from_utf8_lossy(bytes).into_owned();
        while !left.is_empty() {
            if let Some(rest) = left.strip_prefix("\x1b[200~") {
                let (text, after) = rest.split_once("\x1b[201~").expect("a whole paste");
                if self.asks.is_none() {
                    self.paste(text);
                    if self.asks_after_paste {
                        self.asks = Some("permission");
                    }
                }
                left = after.to_owned();
                continue;
            }
            if let Some(rest) = left
                .strip_prefix("\x1b[A")
                .or_else(|| left.strip_prefix("\x1bOA"))
            {
                if self.asks.is_none() && !self.survey && !self.history.is_empty() {
                    let next = self
                        .history_pos
                        .map_or(0, |i| (i + 1).min(self.history.len() - 1));
                    self.history_pos = Some(next);
                    self.text = self.history[self.history.len() - 1 - next].clone();
                }
                left = rest.to_owned();
                continue;
            }
            if let Some(rest) = left
                .strip_prefix("\x1b[B")
                .or_else(|| left.strip_prefix("\x1bOB"))
            {
                if self.asks.is_none() && !self.survey {
                    match self.history_pos {
                        Some(0) => {
                            self.history_pos = None;
                            self.text.clear();
                        }
                        Some(i) => {
                            let next = i - 1;
                            self.history_pos = Some(next);
                            self.text = self.history[self.history.len() - 1 - next].clone();
                        }
                        None => {}
                    }
                }
                left = rest.to_owned();
                continue;
            }
            let key = left.remove(0);
            match key {
                '0' | '1' | '2' if self.survey => {
                    self.survey = false;
                }
                _ if self.survey => {}
                '\x1b' => {}
                '\r' if self.asks.is_some() => {
                    self.allowed += 1;
                    self.asks = None;
                }
                '\r' if self.text.is_empty() || self.ignores_enter => {}
                '\r' => {
                    let mut sent = std::mem::take(&mut self.text);
                    if std::mem::take(&mut self.shell) {
                        sent.insert(0, '!');
                    }
                    self.mark = None;
                    self.sent.push(sent);
                    self.working = true;
                }
                // It only says to press it once more.
                '\x03' => {}
                '\x7f' if self.text.is_empty() => self.shell = false,
                '\x7f' => {
                    self.text.pop();
                    if self.text.is_empty() {
                        self.mark = None;
                    }
                }
                '!' if self.text.is_empty() && !self.shell => self.shell = true,
                key => self.text.push(key),
            }
        }
    }

    /// The whole screen as the program writes it.
    pub fn screen(&self) -> String {
        const GREY: &str = "\x1b[38;2;154;160;166m";
        const BLUE: &str = "\x1b[38;2;138;180;248m";
        let state = match (self.asks, self.working) {
            (Some(kind), _) => format!("blocked:kind={kind}"),
            (None, true) => "working".to_owned(),
            (None, false) => "idle".to_owned(),
        };
        let mut lines = vec!["  Antigravity CLI 1.6.4".to_owned()];
        for sent in &self.sent {
            // One row each (clipped by display width), so the cursor row stays exact.
            let sent = format!("> SENT<{}>", sent.replace('\n', "|"));
            let mut clipped = String::new();
            let mut used = 0usize;
            let limit = self.columns.saturating_sub(1);
            for ch in sent.chars() {
                let cw = width(ch);
                if used + cw > limit {
                    break;
                }
                clipped.push(ch);
                used += cw;
            }
            lines.push(clipped);
        }
        let edge = format!("\x1b[38;2;60;64;67m{}\x1b[m", "─".repeat(self.columns));
        let mut cursor = None;
        if self.asks.is_some() {
            lines.push("Run this command?".into());
            lines.push(format!("{BLUE}> 1. Yes, run command\x1b[m"));
            lines.push("  4. No, cancel".into());
        } else if self.survey {
            // Made-up stand-in screen for the unreported survey (#477, #560).
            lines.push("How satisfied are you with this session?".into());
            lines.push("  1. Good  2. Fine  0. Skip".into());
        } else {
            let shown = self.mark.clone().unwrap_or_else(|| self.text.clone());
            let sign = self
                .sign_override
                .unwrap_or(if self.shell { '!' } else { '>' });
            lines.push(edge.clone());
            let hint_limit = self.columns.saturating_sub(2);
            let hint_text: String = "Auto mode: edits are approved"
                .chars()
                .take(hint_limit)
                .collect();
            let hint = format!("{GREY}{hint_text}\x1b[m");
            let mut overflow_indicator: Option<String> = None;
            let mut owned_rows: Vec<String> = if shown.is_empty() {
                vec![if self.shell || self.working {
                    String::new()
                } else {
                    hint
                }]
            } else if let Some(max_rows) = self.max_box_rows {
                let text_width = self.columns.saturating_sub(2 + self.right_margin).max(1);
                let wrapped = wrap_box_lines(&shown, text_width, self.wrap_words);
                if wrapped.len() > max_rows && max_rows >= 2 {
                    let keep = max_rows - 1;
                    let true_hidden = wrapped.len() - keep;
                    let shown_hidden = (true_hidden as isize + self.hidden_delta).max(1) as usize;
                    let label = format!("↑ {shown_hidden} more lines");
                    overflow_indicator = Some(if self.dim_overflow {
                        format!("\x1b[2m{label}\x1b[m")
                    } else {
                        format!("{GREY}{label}\x1b[m")
                    });
                    let mut tail = wrapped[true_hidden..].to_vec();
                    if let Some((idx, ref replacement)) = self.tamper_visible {
                        if let Some(slot) = tail.get_mut(idx) {
                            *slot = replacement.clone();
                        }
                    }
                    tail
                } else {
                    wrapped
                }
            } else {
                shown.split('\n').map(str::to_owned).collect()
            };
            if let Some(indicator) = overflow_indicator {
                owned_rows.insert(0, indicator);
            }
            for (n, row) in owned_rows.iter().enumerate() {
                let start = match n {
                    0 => format!("{BLUE}{sign}\x1b[m "),
                    _ => "  ".to_owned(),
                };
                lines.push(format!("{start}{row}"));
            }
            let end = match shown.is_empty() {
                true => 0,
                false => owned_rows
                    .last()
                    .map_or(0, |row| row.chars().map(width).sum()),
            };
            cursor = Some((lines.len(), 3 + end));
            lines.push(edge.clone());
            if !self.tasks.is_empty() {
                for task in &self.tasks {
                    lines.push(task.clone());
                }
                if !self.no_task_edge {
                    let task_edge = if self.task_edge_red {
                        format!("\x1b[31m{}\x1b[m", "─".repeat(self.columns))
                    } else {
                        edge
                    };
                    lines.push(task_edge);
                }
            }
            let footer = if let Some(ref custom) = self.task_footer {
                custom.clone()
            } else {
                let left = match () {
                    () if self.shell => " activated bash mode · esc to cancel",
                    () if self.working && !self.sent.is_empty() && shown.is_empty() => {
                        "  Press up to edit queued messages"
                    }
                    () if self.working => "esc to cancel",
                    () if shown.is_empty() && !self.other_footer => "? for shortcuts",
                    () => "",
                };
                if self.tasks.is_empty() {
                    left.to_owned()
                } else {
                    let right = format!("{} task(s) · /tasks", self.tasks.len());
                    let full_right = format!("auto · … · medium · {right}");
                    if left.is_empty() {
                        full_right
                    } else if left.chars().count() + 2 + full_right.chars().count() <= self.columns
                    {
                        let gap = self.columns - left.chars().count() - full_right.chars().count();
                        format!("{left}{}{full_right}", " ".repeat(gap))
                    } else if left.chars().count() + 2 + right.chars().count() <= self.columns {
                        let gap = self.columns - left.chars().count() - right.chars().count();
                        format!("{left}{}{right}", " ".repeat(gap))
                    } else {
                        format!("{left}\r\n{right}")
                    }
                }
            };
            lines.push(format!("{GREY}{footer}\x1b[m"));
        }
        let mut out = format!(
            "\x1b[?2004h\x1b[H\x1b[J\x1b]7501;app=antigravity:state={state}\x07{}",
            lines.join("\r\n")
        );
        match cursor {
            Some((row, column)) => out.push_str(&format!("\x1b[{row};{column}H\x1b[?25h")),
            None => out.push_str("\x1b[?25l"),
        }
        out
    }
}

fn wrap_box_lines(text: &str, max_width: usize, wrap_words: bool) -> Vec<String> {
    let mut out = Vec::new();
    for para in text.split('\n') {
        if para.is_empty() {
            out.push(String::new());
            continue;
        }
        if wrap_words {
            let mut line = String::new();
            let mut used = 0usize;
            for word in para.split(' ') {
                let ww: usize = word.chars().map(width).sum();
                if used == 0 {
                    if ww <= max_width {
                        line.push_str(word);
                        used = ww;
                    } else {
                        push_wrapped_word(word, max_width, &mut line, &mut used, &mut out);
                    }
                } else if used + 1 + ww <= max_width {
                    line.push(' ');
                    line.push_str(word);
                    used += 1 + ww;
                } else {
                    out.push(std::mem::take(&mut line));
                    used = 0;
                    if ww <= max_width {
                        line.push_str(word);
                        used = ww;
                    } else {
                        push_wrapped_word(word, max_width, &mut line, &mut used, &mut out);
                    }
                }
            }
            out.push(line);
        } else {
            let mut line = String::new();
            let mut used = 0usize;
            for ch in para.chars() {
                let cw = width(ch);
                if used > 0 && used + cw > max_width {
                    out.push(std::mem::take(&mut line));
                    used = 0;
                }
                line.push(ch);
                used += cw;
            }
            out.push(line);
        }
    }
    out
}

fn push_wrapped_word(
    word: &str,
    max_width: usize,
    line: &mut String,
    used: &mut usize,
    out: &mut Vec<String>,
) {
    for ch in word.chars() {
        let cw = width(ch);
        if *used > 0 && *used + cw > max_width {
            out.push(std::mem::take(line));
            *used = 0;
        }
        line.push(ch);
        *used += cw;
    }
}

/// Chinese takes two columns.
fn width(letter: char) -> usize {
    match letter {
        '\u{2e80}'..='\u{9fff}' | '\u{ff00}'..='\u{ff60}' => 2,
        _ => 1,
    }
}
