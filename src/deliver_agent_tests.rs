//! The shared way of typing (#438), for an agent that is not in the table yet,
//! against a stand-in for `codex`. The rules are in
//! `docs/message-and-draft.md`.

use super::agent::{same_text, Agent, AGENTS};
use super::*;
use crate::input_box::Content;
use crate::terminal::{program_status_from_vt, snapshot_from_vt, Snapshot};
use crate::Program;
use std::sync::Arc;

#[path = "../tests/support/fake_codex.rs"]
mod fake_codex;
use fake_codex::FakeCodex;

/// What is needed of the box of the stand-in.
fn read(screen: &Snapshot) -> Option<Content> {
    let rows: Vec<String> = (0..screen.size.rows)
        .map(|row| screen.row_text(row).trim_end().to_owned())
        .collect();
    let at = rows.iter().position(|row| row.starts_with('›'))?;
    let text = rows[at..]
        .iter()
        .map(|row| row.chars().skip(2).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_owned();
    Some(match text.is_empty() {
        true => Content::Empty,
        false => Content::Draft(text),
    })
}

fn holds(found: &Content, text: &str) -> bool {
    matches!(found, Content::Draft(seen) if same_text(seen, text))
}

const CODEX: Agent = Agent {
    program: Program::Codex,
    names: &[b"codex"],
    read,
    holds,
    blank_after_backslash: false,
};

struct CodexTab {
    codex: FakeCodex,
    agents: &'static [Agent],
    typed: u64,
    half: bool,
    time: Instant,
    writes: Vec<Vec<u8>>,
    /// Instead of the stand-in: a program that draws this.
    screen: Option<String>,
    /// The program in front of the terminal is `codex`.
    in_front: bool,
}

impl CodexTab {
    fn new(codex: FakeCodex) -> Self {
        Self {
            codex,
            agents: &[CODEX],
            typed: 0,
            half: false,
            time: Instant::now(),
            writes: Vec::new(),
            screen: None,
            in_front: false,
        }
    }

    fn send(&mut self, text: &str) -> Answer {
        let message = Message {
            text: text.into(),
            paste: false,
            call: Call::default(),
            came: self.time,
            whom: For::Anyone,
            met: Met::default(),
        };
        try_now(self, &message)
    }
}

impl Tab for CodexTab {
    fn look(&mut self) -> io::Result<Now> {
        let screen = self.screen.clone().unwrap_or_else(|| self.codex.screen());
        Ok(Now {
            screen: Arc::new(snapshot_from_vt(100, 60, screen.as_bytes())),
            exit: None,
            status: program_status_from_vt(screen.as_bytes()),
            typed: self.typed,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.writes.push(bytes.to_vec());
        self.typed += 1;
        self.codex.key(bytes);
        Ok(())
    }

    fn pause(&mut self, pause: Duration) -> io::Result<()> {
        self.time += pause;
        Ok(())
    }

    fn now(&self) -> Instant {
        self.time
    }

    fn half_written(&self) -> bool {
        self.half
    }

    fn at_prompt(&mut self) -> bool {
        false
    }

    fn to_bottom(&mut self) {}

    fn agents(&self) -> &'static [Agent] {
        self.agents
    }

    fn in_front(&mut self) -> Option<&'static Agent> {
        self.in_front.then(|| &self.agents[0])
    }
}

fn not(why: Why) -> Answer {
    Answer::Not {
        why,
        stashed: false,
    }
}

#[test]
fn a_message_is_pasted_and_entered_once() {
    let mut tab = CodexTab::new(FakeCodex::default());
    assert_eq!(tab.send("one\ntwo"), Answer::Sent(Draft::None));
    assert_eq!(tab.codex.sent, ["one\ntwo"]);
    assert_eq!(tab.writes, [&b"\x1b[200~one\rtwo\x1b[201~"[..], b"\r"]);
}

#[test]
fn a_paste_that_ends_in_a_backslash_gets_no_blank() {
    let mut tab = CodexTab::new(FakeCodex::default());
    assert_eq!(tab.send("C:\\"), Answer::Sent(Draft::None));
    assert_eq!(tab.codex.sent, ["C:\\"]);
}

/// "Yes, proceed" is selected: an Enter approves.
#[test]
fn a_question_gets_neither_the_text_nor_an_enter() {
    let mut tab = CodexTab::new(FakeCodex {
        asks: true,
        ..FakeCodex::default()
    });
    assert_eq!(tab.send("hi"), not(Why::Question));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
    let mut tab = CodexTab::new(FakeCodex {
        asks_after_paste: true,
        ..FakeCodex::default()
    });
    assert_eq!(tab.send("hi"), not(Why::QuestionBehind));
    assert_eq!(tab.writes.len(), 1, "{:?}", tab.writes);
    assert_eq!(tab.codex.allowed, 0);
}

#[test]
fn an_enter_without_effect_is_not_known_and_not_pressed_again() {
    let mut tab = CodexTab::new(FakeCodex {
        ignores_enter: true,
        ..FakeCodex::default()
    });
    let answer = tab.send("hi");
    assert_eq!(answer, not(Why::StillThere));
    assert_eq!(answer.not_sent().expect("why").1, Outcome::Unknown);
    assert_eq!(tab.writes.iter().filter(|w| *w == ENTER).count(), 1);
    // The next message does not join it.
    tab.writes.clear();
    assert_eq!(tab.send("again"), not(Why::DraftThere));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
    assert_eq!(tab.codex.text, "hi");
}

#[test]
fn a_text_of_the_user_is_never_sent_or_joined() {
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.codex.key(b"mine");
    assert_eq!(tab.send("hi"), not(Why::DraftThere));
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.half = true;
    assert_eq!(tab.send("hi"), not(Why::HalfWritten));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
}

#[test]
fn nothing_is_typed_before_the_first_report() {
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.screen = Some("\x1b[?2004hDo you trust this folder?".into());
    tab.in_front = true;
    let answer = tab.send("hi");
    assert_eq!(answer, not(Why::NotReported(Program::Codex)));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
    let (reason, _) = answer.not_sent().expect("why");
    assert!(reason.starts_with("codex has not reported"), "{reason}");
}

/// The report of one agent can stay in the tab after it has ended.
#[test]
fn nothing_is_typed_when_another_agent_runs_than_the_report_names() {
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.agents = &[CODEX, super::agy::AGY];
    tab.screen = Some("\x1b[?2004h\x1b]7501;app=antigravity:state=done\x07Trust?".into());
    tab.in_front = true;
    assert_eq!(tab.send("hi"), not(Why::NotReported(Program::Codex)));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
}

/// Until #442 puts it into the table, a `codex` tab is typed into as before.
#[test]
fn codex_is_not_in_the_table_yet() {
    assert!(AGENTS.iter().all(|agent| agent.program != Program::Codex));
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.agents = AGENTS;
    assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
    assert_eq!(tab.writes, [&b"hi"[..], b"\r"]);
}
