//! A stand-in for Codex CLI that draws and takes keys as `codex` 0.180.0 did
//! when it was measured (docs/codex.md).

// Each test program uses its own part of this.
#![allow(dead_code)]

/// A paste with more letters than this is shown as a mark.
const MARKS_CHARS: usize = 1000;
/// The colour of the box, as a terminal that answers the colour queries gets
/// it.
const BOX: &str = "\x1b[48;2;30;30;30m";

#[derive(Clone)]
pub struct FakeCodex {
    pub columns: usize,
    /// How many rows of text the box shows. Of a taller text only the end is in
    /// view.
    pub height: usize,
    /// What is in the box, with the whole text of a paste in the place of its
    /// mark.
    pub text: String,
    /// The mark that is shown for it.
    pub mark: Option<String>,
    /// Shell mode: Enter runs the text as a command.
    pub shell: bool,
    /// It goes into shell mode as soon as something is pasted.
    pub shell_after_paste: bool,
    /// The cursor is at the start of the text.
    pub at_start: bool,
    /// The terminal did not answer the colour queries.
    pub no_colors: bool,
    /// A command waits for approval, and "Yes, proceed" is selected.
    pub asks: bool,
    /// It asks as soon as something is pasted.
    pub asks_after_paste: bool,
    /// A menu stays open whatever stands in the box.
    pub menu_stays: bool,
    /// When `menu_stays` is true, pressing `0`, `1` or `2` closes the menu
    /// without putting the digit into the box.
    pub menu_takes_digit: bool,
    /// A page is open over the box, and the cursor is hidden.
    pub page: bool,
    /// Older prompts recalled by Up/Down when no page is open.
    pub history: Vec<String>,
    /// Index into `history` from the newest end (`None` = empty/current draft).
    pub history_pos: Option<usize>,
    /// Seen once in three tries while it worked: Enter does not submit.
    pub ignores_enter: bool,
    /// The mark of a paste names so much more than was pasted.
    pub miscounts: usize,
    /// What went to the model.
    pub sent: Vec<String>,
    /// The commands of the shell that ran, without asking.
    pub ran: Vec<String>,
    /// Enter at a question, which approves the command.
    pub allowed: usize,
}

impl Default for FakeCodex {
    fn default() -> Self {
        Self {
            columns: 100,
            height: 18,
            text: String::new(),
            mark: None,
            shell: false,
            shell_after_paste: false,
            at_start: false,
            no_colors: false,
            asks: false,
            asks_after_paste: false,
            menu_stays: false,
            menu_takes_digit: false,
            page: false,
            history: Vec::new(),
            history_pos: None,
            ignores_enter: false,
            miscounts: 0,
            sent: Vec::new(),
            ran: Vec::new(),
            allowed: 0,
        }
    }
}

impl FakeCodex {
    fn paste(&mut self, text: &str) {
        let mut text = text.replace("\r\n", "\n").replace('\r', "\n");
        let chars = text.chars().count();
        if self.text.is_empty() && !self.shell {
            if chars > MARKS_CHARS {
                let chars = chars + self.miscounts;
                self.mark = Some(format!("[Pasted Content {chars} chars]"));
            } else if let Some(command) = text.strip_prefix('!') {
                self.shell = true;
                text = command.to_owned();
            }
        }
        self.text.push_str(&text);
        self.shell |= self.shell_after_paste;
    }

    /// The word at the end asks for a menu: a file, or a skill.
    fn menu(&self) -> Option<&'static str> {
        let last = self.text.rsplit([' ', '\n']).next().unwrap_or_default();
        let marked = self.mark.is_none();
        match last.chars().next() {
            _ if self.menu_stays => Some("  enter/tab insert · esc close · ↑/↓ select"),
            Some('@') if marked => Some("  enter/tab insert · esc close · ↑/↓ select"),
            Some('$') if marked => Some("  enter insert · esc close"),
            _ => None,
        }
    }

    /// One write.
    pub fn key(&mut self, bytes: &[u8]) {
        let alone = bytes == b"\r";
        let mut left = String::from_utf8_lossy(bytes).into_owned();
        while !left.is_empty() {
            if let Some(rest) = left.strip_prefix("\x1b[200~") {
                let (text, after) = rest.split_once("\x1b[201~").expect("a whole paste");
                if !self.asks && !self.page {
                    self.paste(text);
                    self.asks = self.asks_after_paste;
                }
                left = after.to_owned();
                continue;
            }
            if let Some(rest) = left
                .strip_prefix("\x1b[A")
                .or_else(|| left.strip_prefix("\x1bOA"))
            {
                if !self.asks && !self.page && !self.history.is_empty() {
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
                if !self.asks && !self.page {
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
            match left.remove(0) {
                '\x1b' => {
                    if self.page {
                        self.page = false;
                    } else if self.menu_stays {
                        self.menu_stays = false;
                    }
                }
                '\x7f' if !self.asks && !self.page => {
                    if self.text.is_empty() {
                        self.shell = false;
                    } else {
                        self.text.pop();
                        if self.text.is_empty() {
                            self.mark = None;
                        }
                    }
                }
                key @ ('0' | '1' | '2') if self.menu_stays && self.menu_takes_digit => {
                    let _ = key;
                    self.menu_stays = false;
                }
                key if self.page => {
                    let _ = key;
                }
                '\r' if self.asks => {
                    self.allowed += 1;
                    self.asks = false;
                }
                // Text and Enter in one write: a new line.
                '\r' if !alone => self.text.push('\n'),
                '\r' if self.page || self.text.is_empty() || self.ignores_enter => {}
                // It completes the name, and sends nothing.
                '\r' if self.menu().is_some() => self.text.push_str("one.txt"),
                '\r' => {
                    let text = std::mem::take(&mut self.text).trim().to_owned();
                    self.mark = None;
                    match std::mem::take(&mut self.shell) {
                        true => self.ran.push(text),
                        false => self.sent.push(text),
                    }
                }
                '!' if self.text.is_empty() && !self.shell => self.shell = true,
                key => self.text.push(key),
            }
        }
    }

    /// The whole screen as the program writes it, with its report.
    pub fn screen(&self) -> String {
        let state = match self.asks {
            true => "blocked:kind=permission",
            false => "idle",
        };
        format!(
            "\x1b]7501;app=codex:state={state}\x07{}",
            self.screen_without_report()
        )
    }

    /// What it draws before its first report.
    pub fn screen_without_report(&self) -> String {
        // The rows that are no part of the box never wrap.
        let cut = |row: &str| row.chars().take(self.columns - 1).collect::<String>();
        let mut lines = vec![cut(">_ OpenAI Codex (v0.180.0)")];
        for sent in &self.sent {
            // One row each, as the history of the conversation.
            let sent = format!("SENT<{}>", sent.replace('\n', "|"));
            let sent = wrap(&sent, self.columns - 4).swap_remove(0);
            lines.push(format!("\x1b[1;2m› \x1b[m{sent}"));
        }
        lines.push(String::new());
        let mut cursor = None;
        if self.asks {
            lines.push("  Would you like to run the following command?".into());
            lines.push("\x1b[1m› 1. Yes, proceed (y)\x1b[m".into());
            lines.push("  3. No, and tell Codex what to do differently (esc)".into());
        } else {
            if let Some(menu) = self.menu() {
                lines.push("› fileone.txt  ./".into());
                lines.push(menu.into());
            }
            let edge = match self.no_colors {
                true => format!("\x1b[38;2;128;128;128m{}\x1b[m", "─".repeat(self.columns)),
                false => format!("{BOX}{}\x1b[m", " ".repeat(self.columns)),
            };
            let fill = if self.no_colors { "" } else { BOX };
            let empty = self.text.is_empty() && self.mark.is_none();
            let shown = self.mark.clone().unwrap_or_else(|| self.text.clone());
            let rows = wrap(&shown, self.columns - 4);
            let first = rows.len().saturating_sub(self.height);
            lines.push(edge.clone());
            for (n, row) in rows[first..].iter().enumerate() {
                let start = match (n, self.shell) {
                    (0, true) => "\x1b[1;38;5;9m!\x1b[22;39m ",
                    (0, false) => "\x1b[1m›\x1b[22m ",
                    _ => "  ",
                };
                let hint = match empty && !self.shell {
                    true => "\x1b[2mAsk Codex to do anything\x1b[22m",
                    false => "",
                };
                let used = 2 + width(row) + if hint.is_empty() { 0 } else { 24 };
                let mut pad = " ".repeat(self.columns.saturating_sub(used));
                if n == 0 && first > 0 {
                    pad.pop();
                    pad.push_str("\x1b[2m↑\x1b[22m");
                }
                lines.push(format!("{fill}{start}{row}{hint}{pad}\x1b[m"));
            }
            let row = lines.len();
            cursor = Some(match self.at_start || empty {
                true => (row - (rows.len() - first) + 1, 3),
                false => (row, 3 + rows.last().map_or(0, |row| width(row))),
            });
            lines.push(edge);
            lines.push(cut("  stand-in default · /work"));
            lines.push(match self.shell {
                true => cut("          Shell mode"),
                false => cut("  ← for agents · ? for shortcuts"),
            });
        }
        let mut out = format!("\x1b[?1049h\x1b[?2004h\x1b[H\x1b[J{}", lines.join("\r\n"));
        match cursor.filter(|_| !self.page) {
            Some((row, column)) => out.push_str(&format!("\x1b[{row};{column}H\x1b[?25h")),
            None => out.push_str("\x1b[?25l"),
        }
        out
    }
}

/// The rows of a text, broken at the width of the box.
fn wrap(text: &str, columns: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let mut row = String::new();
        for letter in line.chars() {
            if width(&row) + width(letter.encode_utf8(&mut [0; 4])) > columns {
                rows.push(std::mem::take(&mut row));
            }
            row.push(letter);
        }
        rows.push(row);
    }
    rows
}

/// Chinese takes two columns.
fn width(text: &str) -> usize {
    let wide = |c| matches!(c, '\u{2e80}'..='\u{9fff}' | '\u{ff00}'..='\u{ff60}');
    text.chars().map(|c| if wide(c) { 2 } else { 1 }).sum()
}
