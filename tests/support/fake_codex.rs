//! A stand-in for Codex CLI that takes keys as `codex` 0.180.0 did when it was
//! measured (docs/codex.md). How its box looks was not measured: the screen
//! here is made up, and only says what is in the box.

#[derive(Clone, Default)]
pub struct FakeCodex {
    /// What is in the box.
    pub text: String,
    /// A command waits for approval, and "Yes, proceed" is selected.
    pub asks: bool,
    /// It asks as soon as something is pasted.
    pub asks_after_paste: bool,
    /// Seen once in three tries while it worked: Enter does not submit.
    pub ignores_enter: bool,
    pub sent: Vec<String>,
    /// Enter at a question, which approves the command.
    pub allowed: usize,
}

impl FakeCodex {
    /// One write.
    pub fn key(&mut self, bytes: &[u8]) {
        let alone = bytes == b"\r";
        let mut left = String::from_utf8_lossy(bytes).into_owned();
        while !left.is_empty() {
            if let Some(rest) = left.strip_prefix("\x1b[200~") {
                let (text, after) = rest.split_once("\x1b[201~").expect("a whole paste");
                if !self.asks {
                    self.text
                        .push_str(&text.replace("\r\n", "\n").replace('\r', "\n"));
                    self.asks = self.asks_after_paste;
                }
                left = after.to_owned();
                continue;
            }
            match left.remove(0) {
                '\r' if self.asks => {
                    self.allowed += 1;
                    self.asks = false;
                }
                // Text and Enter in one write: a new line.
                '\r' if !alone => self.text.push('\n'),
                '\r' if self.text.is_empty() || self.ignores_enter => {}
                '\r' => self.sent.push(std::mem::take(&mut self.text)),
                key => self.text.push(key),
            }
        }
    }

    pub fn screen(&self) -> String {
        let state = if self.asks {
            "blocked:kind=permission"
        } else {
            "idle"
        };
        let body = if self.asks {
            "Run this command?\r\n> Yes, proceed".to_owned()
        } else {
            format!("› {}", self.text.replace('\n', "\r\n  "))
        };
        format!("\x1b[?2004h\x1b[H\x1b[J\x1b]7501;app=codex:state={state}\x07{body}")
    }
}
