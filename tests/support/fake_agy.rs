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
            let key = left.remove(0);
            match key {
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
            // One row each, so that the box stays where it is.
            let sent = format!("> SENT<{}>", sent.replace('\n', "|"));
            lines.push(sent.chars().take(self.columns - 1).collect());
        }
        let edge = format!("\x1b[38;2;60;64;67m{}\x1b[m", "─".repeat(self.columns));
        let mut cursor = None;
        if self.asks.is_some() {
            lines.push("Run this command?".into());
            lines.push(format!("{BLUE}> 1. Yes, run command\x1b[m"));
            lines.push("  4. No, cancel".into());
        } else {
            let shown = self.mark.clone().unwrap_or_else(|| self.text.clone());
            let sign = if self.shell { '!' } else { '>' };
            lines.push(edge.clone());
            let mut rows: Vec<&str> = shown.split('\n').collect();
            let hint = format!("{GREY}Auto mode: edits are approved\x1b[m");
            if shown.is_empty() {
                // It shows no hint while it works.
                rows = vec![if self.shell || self.working {
                    ""
                } else {
                    &hint
                }];
            }
            for (n, row) in rows.iter().enumerate() {
                let start = match n {
                    0 => format!("{BLUE}{sign}\x1b[m "),
                    _ => "  ".to_owned(),
                };
                lines.push(format!("{start}{row}"));
            }
            let end = match shown.is_empty() {
                true => 0,
                false => rows.last().map_or(0, |row| row.chars().map(width).sum()),
            };
            cursor = Some((lines.len(), 3 + end));
            lines.push(edge);
            let footer = match () {
                () if self.shell => " activated bash mode · esc to cancel",
                () if self.working && !self.sent.is_empty() && shown.is_empty() => {
                    "  Press up to edit queued messages"
                }
                () if self.working => "esc to cancel",
                () if shown.is_empty() && !self.other_footer => "? for shortcuts",
                () => "",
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

/// Chinese takes two columns.
fn width(letter: char) -> usize {
    match letter {
        '\u{2e80}'..='\u{9fff}' | '\u{ff00}'..='\u{ff60}' => 2,
        _ => 1,
    }
}
