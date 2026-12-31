//! Messages into the box of `agy` (#414), against a stand-in that behaves as
//! measured. The rules are in `docs/message-and-draft.md`.

use super::*;
use crate::terminal::{program_status_from_vt, snapshot_from_vt};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::fake_agy::FakeAgy;

/// A tab with the stand-in. Time passes only in the pauses.
struct AgyTab {
    agy: FakeAgy,
    typed: u64,
    half: bool,
    prompt: bool,
    time: Instant,
    writes: Vec<Vec<u8>>,
    /// Somebody else types after this many writes.
    other_after: Option<usize>,
    /// Instead of the stand-in: a program that draws this.
    screen: Option<String>,
    no_paste: bool,
    /// Runs in each pause, with the number of the pause.
    during: Option<fn(&mut AgyTab, usize)>,
    pauses: usize,
    /// The program in front of the terminal is `agy`.
    in_front: bool,
    /// Optional explicit foreground classification override.
    front: Option<agent::Front>,
    /// The job in front: 0 is the one that the stand-in reports from.
    job: u32,
    /// Its `rustermd` does not say which job sent a report.
    old_rustermd: bool,
    /// When each write was made.
    at: Vec<Duration>,
    start: Instant,
    /// The answer to the write with this number is lost, and it arrives.
    lost_write: Option<usize>,
    /// The tab is closed before the write with this number.
    refused_write: Option<usize>,
    /// The tab is closed after so many writes.
    closed_after: Option<usize>,
    /// Each look takes long from so many writes on.
    slow_from: Option<usize>,
}

impl AgyTab {
    fn new(agy: FakeAgy) -> Self {
        let time = Instant::now();
        Self {
            agy,
            typed: 7,
            half: false,
            prompt: false,
            time,
            writes: Vec::new(),
            other_after: None,
            screen: None,
            no_paste: false,
            during: None,
            pauses: 0,
            in_front: false,
            front: None,
            job: 0,
            old_rustermd: false,
            at: Vec::new(),
            start: time,
            lost_write: None,
            refused_write: None,
            closed_after: None,
            slow_from: None,
        }
    }

    fn with_draft(text: &str) -> Self {
        let mut agy = FakeAgy::default();
        agy.key(text.as_bytes());
        Self::new(agy)
    }

    fn send(&mut self, text: &str) -> Answer {
        let message = self.message(text);
        try_now(self, &message)
    }

    fn message(&self, text: &str) -> Message {
        Message {
            text: text.into(),
            paste: false,
            call: Call::default(),
            came: self.time,
            whom: For::Anyone,
            met: Met::default(),
        }
    }
}

impl Tab for AgyTab {
    fn look(&mut self) -> io::Result<Now> {
        if self.slow_from.is_some_and(|n| self.writes.len() >= n) {
            self.time += Duration::from_millis(300);
        }
        let mut screen = self.screen.clone().unwrap_or_else(|| self.agy.screen());
        if self.no_paste {
            screen.push_str("\x1b[?2004l");
        }
        let columns = self.agy.columns as u16;
        let mut status = program_status_from_vt(screen.as_bytes());
        if let Some(status) = status.as_mut().filter(|_| self.old_rustermd) {
            status.job = None;
        }
        Ok(Now {
            screen: Arc::new(snapshot_from_vt(columns, 60, screen.as_bytes())),
            exit: None,
            status,
            typed: self.typed,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.refused_write == Some(self.writes.len() + 1) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.at.push(self.time - self.start);
        self.writes.push(bytes.to_vec());
        self.typed += 1;
        self.agy.key(bytes);
        if self.other_after == Some(self.writes.len()) {
            self.typed += 1;
        }
        if self.lost_write == Some(self.writes.len()) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    fn pause(&mut self, pause: Duration) -> io::Result<()> {
        if self.closed_after.is_some_and(|n| self.writes.len() >= n) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.time += pause;
        self.pauses += 1;
        if let Some(during) = self.during {
            during(self, self.pauses);
        }
        Ok(())
    }

    fn now(&self) -> Instant {
        self.time
    }

    fn half_written(&self) -> bool {
        self.half
    }

    fn at_prompt(&mut self) -> bool {
        self.prompt
    }

    fn to_bottom(&mut self) {}

    fn in_front(&mut self) -> Option<&'static super::agent::Agent> {
        self.in_front.then_some(&super::agy::AGY)
    }

    fn front_job(&mut self) -> Option<u32> {
        Some(self.job)
    }

    fn front(&mut self) -> agent::Front {
        if let Some(front) = self.front {
            front
        } else if self.in_front {
            agent::Front::Agent(Program::Agy)
        } else {
            agent::Front::Other
        }
    }
}

/// The box stays on the screen, and the report says that it asks.
fn asks_behind_the_box(tab: &mut AgyTab) {
    let screen = tab.agy.screen();
    tab.screen = Some(screen.replace("state=idle", "state=blocked:kind=permission"));
}

fn not(why: Why) -> Answer {
    Answer::Not {
        why,
        stashed: false,
    }
}

/// Nothing was typed, the sender hears why, and another try can be better.
#[track_caller]
fn held_back(tab: &mut AgyTab, why: Why) {
    let before = tab.agy.text.clone();
    let answer = tab.send("hello");
    assert_eq!(answer, not(why));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
    assert!(tab.agy.sent.is_empty() && tab.agy.allowed == 0);
    assert_eq!(tab.agy.text, before);
    let (reason, outcome) = answer.not_sent().expect("not sent");
    assert_eq!(outcome, Outcome::NotDone, "{reason}");
    assert!(why.passes(), "{reason}");
}

#[test]
fn several_lines_are_pasted_and_sent_once() {
    for text in ["hi", "[Message from x] one\ntwo\n第三行中文", "one\r\ntwo"] {
        let mut tab = AgyTab::new(FakeAgy::default());
        assert_eq!(tab.send(text), Answer::Sent(Draft::None), "{text:?}");
        assert_eq!(tab.agy.sent, [text.replace("\r\n", "\n")]);
        assert_eq!(tab.writes, [input::paste(text, true), ENTER.to_vec()]);
    }
}

#[test]
fn a_message_that_agy_shows_as_a_mark_is_recognised() {
    let tall: String = (0..40).map(|n| format!("row {n}\n")).collect::<String>() + "end";
    let long = "word ".repeat(400);
    for text in [tall, long] {
        let mut tab = AgyTab::new(FakeAgy::default());
        assert_eq!(tab.send(&text), Answer::Sent(Draft::None));
        assert_eq!(tab.agy.sent, [text.as_str()]);
    }
}

#[test]
fn a_text_in_the_box_is_never_joined() {
    held_back(&mut AgyTab::with_draft("half a line"), Why::DraftThere);
    // Ctrl+C does not empty the box of `agy`.
    let mut tab = AgyTab::with_draft("half a line");
    tab.agy.key(b"\x03");
    held_back(&mut tab, Why::DraftThere);
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.agy.paste(&"x\n".repeat(40));
    held_back(&mut tab, Why::DraftThere);
}

#[test]
fn a_line_that_may_be_half_written_in_this_window_stops_it() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.half = true;
    held_back(&mut tab, Why::HalfWritten);
}

#[test]
fn nothing_is_typed_in_shell_mode() {
    held_back(&mut AgyTab::with_draft("!"), Why::ShellMode);
    held_back(&mut AgyTab::with_draft("!ls"), Why::ShellMode);
}

#[test]
fn nothing_is_typed_into_a_question() {
    for kind in ["permission", "question", "auth"] {
        let mut agy = FakeAgy::default();
        agy.asks = Some(kind);
        held_back(&mut AgyTab::new(agy), Why::Question);
    }
}

#[test]
fn a_question_that_comes_up_behind_the_text_gets_no_enter() {
    let mut agy = FakeAgy::default();
    agy.asks_after_paste = true;
    let mut tab = AgyTab::new(agy);
    assert_eq!(tab.send("one\ntwo"), not(Why::QuestionBehind));
    assert_eq!(tab.writes.len(), 1, "{:?}", tab.writes);
    assert_eq!(tab.agy.allowed, 0);
}

/// Measured: it queues the message and handles it once, after the turn.
#[test]
fn a_message_goes_into_the_queue_of_an_agy_that_works() {
    let mut agy = FakeAgy::default();
    agy.working = true;
    let mut tab = AgyTab::new(agy);
    assert_eq!(tab.send("one\ntwo"), Answer::Sent(Draft::None));
    assert_eq!(tab.agy.sent, ["one\ntwo"]);
    // And behind one that is queued already.
    assert_eq!(tab.send("next"), Answer::Sent(Draft::None));
    assert_eq!(tab.agy.sent, ["one\ntwo", "next"]);
    // A draft stops it then too.
    tab.writes.clear();
    tab.agy.key(b"mine");
    assert_eq!(tab.send("third"), not(Why::DraftThere));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
    assert_eq!(tab.agy.sent.len(), 2);
    assert_eq!(tab.agy.text, "mine");
}

#[test]
fn nothing_is_typed_when_the_box_cannot_be_told() {
    let mut agy = FakeAgy::default();
    agy.other_footer = true;
    held_back(&mut AgyTab::new(agy), Why::NoBox);
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.no_paste = true;
    held_back(&mut tab, Why::NoBox);
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.screen = Some("\x1b[?2004h\x1b]7501;app=antigravity:state=idle\x07> ".into());
    held_back(&mut tab, Why::NoBox);
}

#[test]
fn an_enter_that_is_not_taken_is_said_and_not_repeated() {
    let mut agy = FakeAgy::default();
    agy.ignores_enter = true;
    let mut tab = AgyTab::new(agy);
    let answer = tab.send("hi");
    assert_eq!(answer, not(Why::StillThere));
    assert_eq!(tab.writes.iter().filter(|w| *w == ENTER).count(), 1);
}

#[test]
fn keys_of_somebody_else_behind_the_text_stop_the_enter() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.other_after = Some(1);
    assert_eq!(tab.send("hi"), not(Why::TypedBehind));
    assert!(tab.agy.sent.is_empty());
}

/// Its last report can still be there.
#[test]
fn a_shell_after_agy_has_ended_gets_its_text_as_before() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.screen = Some("\x1b]7501;app=antigravity:state=done\x07$ ".into());
    (tab.prompt, tab.half) = (true, true);
    assert_eq!(tab.send("ls"), Answer::Sent(Draft::None));
    assert_eq!(tab.writes, [&b"ls"[..], b"\r"]);
}

/// Its Enter would allow the command.
#[test]
fn a_question_that_comes_up_before_the_enter_gets_none() {
    // The box showed the text, and the question is there a pause later.
    let drawn: fn(&mut AgyTab, usize) = |tab, _| {
        if tab.writes.len() == 1 {
            tab.agy.asks = Some("permission");
        }
    };
    // Reported, and not drawn yet.
    let reported: fn(&mut AgyTab, usize) = |tab, _| {
        if tab.writes.len() == 1 {
            asks_behind_the_box(tab);
        }
    };
    for during in [drawn, reported] {
        let mut tab = AgyTab::new(FakeAgy::default());
        tab.during = Some(during);
        let answer = tab.send("hi");
        assert_eq!(answer, not(Why::QuestionBehind));
        assert_eq!(tab.writes.len(), 1, "{:?}", tab.writes);
        assert_eq!(tab.agy.allowed, 0);
        let (reason, _) = answer.not_sent().expect("not sent");
        assert!(reason.contains("still be in the input box"), "{reason}");
    }
}

#[test]
fn a_question_that_comes_up_before_the_paste_gets_nothing() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.during = Some(|tab, pause| {
        if pause == 1 {
            asks_behind_the_box(tab);
        }
    });
    assert_eq!(tab.send("hi"), not(Why::Question));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
}

/// The letter was typed before the first look and is drawn after the second.
#[test]
fn keys_that_are_drawn_late_are_a_draft() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.during = Some(|tab, pause| match pause {
        1 => tab.typed += 1,
        2 => tab.agy.key(b"x"),
        _ => {}
    });
    assert_eq!(tab.send("hi"), not(Why::DraftThere));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
}

#[test]
fn a_box_with_more_than_the_message_gets_no_enter() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.during = Some(|tab, _| {
        if tab.writes.len() == 1 && !tab.agy.text.ends_with('x') {
            tab.agy.key(b"x");
        }
    });
    // It comes up with the paste already there.
    tab.agy.text.clear();
    assert_eq!(tab.send("hi"), not(Why::NotShown));
    assert_eq!(tab.writes.len(), 1, "{:?}", tab.writes);
    assert!(tab.agy.sent.is_empty());
}

#[test]
fn a_mark_that_names_another_size_gets_no_enter() {
    let tall = "row\n".repeat(40) + "end";
    let long = "word ".repeat(400);
    for text in [tall, long] {
        let mut agy = FakeAgy::default();
        agy.miscounts = 3;
        let mut tab = AgyTab::new(agy);
        assert_eq!(tab.send(&text), not(Why::NotShown));
        assert_eq!(tab.writes.len(), 1, "{:?}", tab.writes);
        assert!(tab.agy.sent.is_empty());
    }
}

/// An Enter right behind a backslash only makes a new line, as in Claude Code.
#[test]
fn a_text_that_ends_with_a_backslash_gets_a_blank() {
    let mut tab = AgyTab::new(FakeAgy::default());
    assert_eq!(tab.send("C:\\"), Answer::Sent(Draft::None));
    assert_eq!(tab.agy.sent, ["C:\\ "]);
}

/// It can show a question next, and nothing tells yet what is on the screen.
#[test]
fn nothing_is_typed_before_agy_has_reported() {
    let stale = "\x1b]7501;app=claude-code:state=done\x07";
    for report in ["", stale] {
        let mut tab = AgyTab::new(FakeAgy::default());
        tab.screen = Some(format!("\x1b[?2004h{report}Do you trust this folder?"));
        tab.in_front = true;
        held_back(&mut tab, Why::NotReported(crate::Program::Agy));
    }
}

#[test]
fn after_its_report_an_agy_in_front_gets_the_message() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.in_front = true;
    assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
}

/// What an `agy` that was killed leaves: its result, and no program.
const LEFT: &str = "\x1b[?2004h\x1b]7501;app=antigravity:state=done\x07Trust?";

#[test]
fn a_result_of_an_earlier_job_does_not_count() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.screen = Some(LEFT.into());
    tab.in_front = true;
    tab.job = 7;
    held_back(&mut tab, Why::NotReported(crate::Program::Agy));
}

/// A worker that has just finished is the most common receiver, so with an
/// older `rustermd` its result counts, as before. For `codex` it does not
/// (`deliver_agent_tests.rs`).
#[test]
fn a_result_without_its_job_counts() {
    let mut tab = AgyTab::new(FakeAgy::default());
    let screen = tab.agy.screen();
    assert!(screen.contains("state=idle"), "{screen}");
    tab.screen = Some(screen.replace("state=idle", "state=done"));
    tab.in_front = true;
    tab.old_rustermd = true;
    // The screen stands still here, so the text is not seen in the box.
    assert_eq!(tab.send("hi"), not(Why::NotShown));
    assert_eq!(tab.writes.len(), 1, "{:?}", tab.writes);
}

/// An older `rustermd` drops the other reports of a job that loses the
/// terminal, so such a report is of the job in front.
#[test]
fn an_unfinished_report_without_its_job_counts() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.in_front = true;
    tab.old_rustermd = true;
    assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
}

/// The paste and the Enter, each in a write of its own, in this order and with
/// a rest before the Enter. A new line goes as a Return.
#[test]
fn the_bytes_and_their_order() {
    let cases: [(&str, &[u8]); 3] = [
        ("one\ntwo", b"\x1b[200~one\rtwo\x1b[201~"),
        ("C:\\", b"\x1b[200~C:\\ \x1b[201~"),
        ("a\x1bb\x03c", b"\x1b[200~abc\x1b[201~"),
    ];
    for (text, paste) in cases {
        let mut tab = AgyTab::new(FakeAgy::default());
        assert_eq!(tab.send(text), Answer::Sent(Draft::None), "{text:?}");
        assert_eq!(tab.writes, [paste, &b"\r"[..]], "{text:?}");
        assert!(tab.at[0] >= QUIET, "{:?}", tab.at);
        assert!(tab.at[1] - tab.at[0] >= BEFORE_ENTER, "{:?}", tab.at);
    }
}

/// Nothing was typed, and no later try can be better.
#[track_caller]
fn refused(tab: &mut AgyTab, message: &Message, why: Why) {
    assert_eq!(try_now(tab, message), not(why));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
    assert!(tab.agy.sent.is_empty() && tab.agy.allowed == 0);
}

#[test]
fn a_message_without_a_text_is_not_typed() {
    let mut tab = AgyTab::new(FakeAgy::default());
    let message = tab.message(" \n\x1b");
    refused(&mut tab, &message, Why::NoText);
}

#[test]
fn a_message_for_claude_is_not_for_agy() {
    for whom in [For::Claude, For::ClaudeKeys { enter: true }] {
        let mut tab = AgyTab::new(FakeAgy::default());
        let message = Message {
            whom,
            ..tab.message("hi")
        };
        refused(&mut tab, &message, Why::Ended);
    }
}

#[test]
fn a_message_for_agy_is_delivered_only_to_a_running_agy() {
    let mut tab = AgyTab::new(FakeAgy::default());
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..tab.message("hi")
    };
    assert_eq!(try_now(&mut tab, &message), Answer::Sent(Draft::None));
    assert_eq!(tab.agy.sent, ["hi"]);

    // Refused for a different agent.
    let mut tab = AgyTab::new(FakeAgy::default());
    let message = Message {
        whom: For::Agent(Program::Codex),
        ..tab.message("hi")
    };
    refused(&mut tab, &message, Why::Ended);

    // Refused at a shell prompt even if an old antigravity report remains.
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.prompt = true;
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..tab.message("hi")
    };
    refused(&mut tab, &message, Why::Ended);

    // Refused if the old report belongs to a different job than the one in front.
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.in_front = true;
    tab.job = 42;
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..tab.message("hi")
    };
    assert_eq!(
        try_now(&mut tab, &message),
        not(Why::NotReported(Program::Agy))
    );
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
}

#[test]
fn agent_keys_for_agy_deliver_only_to_agy() {
    let mut tab = AgyTab::new(FakeAgy::default());
    let message = Message {
        whom: For::AgentKeys {
            program: Program::Agy,
            enter: false,
        },
        ..tab.message("hello")
    };
    assert_eq!(try_now(&mut tab, &message), Answer::Sent(Draft::None));
    assert_eq!(tab.agy.text, "hello");
    assert!(tab.agy.sent.is_empty());

    let mut tab = AgyTab::new(FakeAgy::default());
    tab.prompt = true;
    let message = Message {
        whom: For::AgentKeys {
            program: Program::Agy,
            enter: true,
        },
        ..tab.message("hello")
    };
    refused(&mut tab, &message, Why::Ended);
}

/// Guards the lower-level `deliver_agent::keys` function against future callers
/// that pass `For::AgentKeys { enter: true }` with non-empty text (today
/// `held_text::type_next` routes non-empty `enter: true` to `For::Agent`, so
/// `type_next` itself never builds this combination).
#[test]
fn keys_recheck_foreground_agent_before_enter() {
    type During = fn(&mut AgyTab, usize);
    let cases: [(&str, During); 3] = [
        ("shell", |tab, _| {
            if tab.writes.len() == 1 {
                tab.in_front = false;
                tab.front = Some(agent::Front::Shell);
            }
        }),
        ("other-agent", |tab, _| {
            if tab.writes.len() == 1 {
                tab.in_front = false;
                tab.front = Some(agent::Front::Agent(Program::Codex));
            }
        }),
        ("question", |tab, _| {
            if tab.writes.len() == 1 {
                asks_behind_the_box(tab);
            }
        }),
    ];
    for (name, during) in cases {
        let mut tab = AgyTab::new(FakeAgy::default());
        tab.in_front = true;
        tab.during = Some(during);
        let text = "a message long enough to pause before enter";
        let message = Message {
            whom: For::AgentKeys {
                program: Program::Agy,
                enter: true,
            },
            ..tab.message(text)
        };
        let answer = try_now(&mut tab, &message);
        let enters = tab.writes.iter().filter(|w| *w == ENTER).count();
        assert_eq!(enters, 0, "{name}: writes={:?}", tab.writes);
        assert!(tab.agy.sent.is_empty(), "{name}: sent={:?}", tab.agy.sent);
        assert!(
            matches!(
                answer,
                Answer::Not {
                    why: Why::Ended | Why::QuestionBehind,
                    ..
                }
            ),
            "{name}: answer={answer:?}"
        );
    }
}

#[test]
fn outlived_refuses_shell_or_other_agent_in_front() {
    for front in [
        agent::Front::Shell,
        agent::Front::Unknown,
        agent::Front::Agent(Program::Codex),
    ] {
        let mut agy = FakeAgy::default();
        agy.working = true;
        let mut tab = AgyTab::new(agy);
        tab.front = Some(front);
        let until = tab.now() + Duration::from_secs(1);
        assert_eq!(
            outlived(&mut tab, For::Agent(Program::Agy), false, until),
            Err(Why::Ended),
            "front={front:?}"
        );
    }
}

#[test]
fn deliver_retry_rechecks_receiver_on_every_attempt() {
    for (name, switch) in [
        ("claude", "claude-code"),
        ("codex", "codex"),
        ("shell", "shell"),
    ] {
        let mut agy = FakeAgy::default();
        agy.asks = Some("permission");
        let mut tab = AgyTab::new(agy);
        let message = Message {
            whom: For::Agent(Program::Agy),
            ..tab.message("pinned for agy")
        };
        let first = try_now(&mut tab, &message);
        assert_eq!(first, not(Why::Question), "{name}");
        assert!(first.passes(), "{name}");
        assert!(tab.writes.is_empty(), "{name}");

        match switch {
            "claude-code" => {
                tab.screen = Some(
                    "\x1b]7501;state=idle:app=claude-code\x07\x1b[?2004h\
                     \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\r\n\u{276f} \r\n\
                     \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\x1b[2;3H"
                        .to_owned(),
                );
            }
            "codex" => {
                tab.screen = Some(
                    "\x1b]7501;state=idle:app=codex\x07\x1b[?2004h\r\n\u{203a} \r\n".to_owned(),
                );
            }
            "shell" => {
                tab.agy.asks = None;
                tab.front = Some(agent::Front::Shell);
            }
            _ => unreachable!(),
        }
        let second = try_now(&mut tab, &message);
        assert_eq!(second, not(Why::Ended), "{name}");
        assert!(!second.passes(), "{name}");
        assert!(tab.writes.is_empty(), "{name}: {:?}", tab.writes);
    }
}

#[test]
fn outlived_for_agy_requires_a_matching_running_agy_and_job() {
    let mut agy = FakeAgy::default();
    agy.working = true;
    let mut tab = AgyTab::new(agy);
    let until = tab.now() + Duration::from_secs(1);
    assert_eq!(
        outlived(&mut tab, For::Agent(Program::Agy), false, until),
        Ok(())
    );

    // Still idle for STAYS also confirms it outlived the previous text.
    let mut tab = AgyTab::new(FakeAgy::default());
    let until = tab.now() + Duration::from_secs(1);
    assert_eq!(
        outlived(&mut tab, For::Agent(Program::Agy), true, until),
        Ok(())
    );

    // At a shell prompt, or with a report from an earlier job, it ended.
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.prompt = true;
    let until = tab.now() + Duration::from_secs(1);
    assert_eq!(
        outlived(&mut tab, For::Agent(Program::Agy), false, until),
        Err(Why::Ended)
    );

    let mut tab = AgyTab::new(FakeAgy::default());
    tab.job = 99;
    let until = tab.now() + Duration::from_secs(1);
    assert_eq!(
        outlived(&mut tab, For::Agent(Program::Agy), false, until),
        Err(Why::Ended)
    );

    let mut tab = AgyTab::new(FakeAgy::default());
    let until = tab.now() + Duration::from_secs(1);
    assert_eq!(
        outlived(&mut tab, For::Agent(Program::Codex), false, until),
        Err(Why::Ended)
    );
}

/// Item 2: if `agy` exits to the shell while its last `done` report and box
/// remain on screen (no OSC 133;B prompt mark), neither the paste nor the Enter
/// may reach the shell.
#[test]
fn no_paste_when_agy_exits_to_shell_before_paste() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.in_front = true;
    tab.job = 0;
    tab.during = Some(|tab, pause| {
        if pause == 1 {
            // The agy job ended and the shell is back in front, keeping the
            // stale report and box on screen without a prompt mark.
            tab.in_front = false;
            tab.front = Some(agent::Front::Shell);
            tab.job = 77;
        }
    });
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..tab.message("secret")
    };
    refused(&mut tab, &message, Why::Ended);
}

#[test]
fn no_enter_when_agy_exits_to_shell_before_enter() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.in_front = true;
    tab.job = 0;
    tab.during = Some(|tab, _| {
        if tab.writes.len() == 1 {
            // Exited to the shell right after paste, before Enter.
            tab.in_front = false;
            tab.front = Some(agent::Front::Shell);
            tab.job = 77;
        }
    });
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..tab.message("secret")
    };
    assert_eq!(try_now(&mut tab, &message), not(Why::Ended));
    let enters = tab.writes.iter().filter(|w| *w == ENTER).count();
    assert_eq!(enters, 0, "{:?}", tab.writes);
    assert!(tab.agy.sent.is_empty());
}

/// Review-2 item 2: on an old `rustermd` (`status.job == None`), if `agy` exits
/// and the foreground job returns to the shell (0), neither paste nor Enter may
/// be sent even when the stale report and box stay on screen.
#[test]
fn no_paste_when_agy_exits_to_shell_on_old_rustermd() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.old_rustermd = true;
    tab.in_front = true;
    tab.job = 0;
    tab.during = Some(|tab, pause| {
        if pause == 1 {
            tab.in_front = false;
            tab.front = Some(agent::Front::Shell);
            tab.job = 0;
        }
    });
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..tab.message("secret")
    };
    refused(&mut tab, &message, Why::Ended);
}

#[test]
fn no_enter_when_agy_exits_to_shell_on_old_rustermd() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.old_rustermd = true;
    tab.in_front = true;
    tab.job = 0;
    tab.during = Some(|tab, _| {
        if tab.writes.len() == 1 {
            tab.in_front = false;
            tab.front = Some(agent::Front::Shell);
            tab.job = 0;
        }
    });
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..tab.message("secret")
    };
    assert_eq!(try_now(&mut tab, &message), not(Why::Ended));
    let enters = tab.writes.iter().filter(|w| *w == ENTER).count();
    assert_eq!(enters, 0, "{:?}", tab.writes);
    assert!(tab.agy.sent.is_empty());
}

/// Review-3 rule 1: when a shell is in front, never send — even on an old
/// `rustermd` with a stale report and stale box still on screen.
#[test]
fn rule1_shell_in_front_never_sends_even_on_old_rustermd() {
    for shell in [
        &b"sh"[..],
        b"bash",
        b"zsh",
        b"-zsh",
        b"fish",
        b"dash",
        b"csh",
        b"tcsh",
        b"ksh",
        b"nu",
        b"rush",
        b"rush-agent",
        b"login",
    ] {
        assert!(
            agent::is_shell_name(shell),
            "expected shell: {}",
            String::from_utf8_lossy(shell)
        );
    }
    for other in [&b"agy"[..], b"codex", b"message_draft-abc"] {
        assert!(
            !agent::is_shell_name(other),
            "expected non-shell: {}",
            String::from_utf8_lossy(other)
        );
    }

    let mut tab = AgyTab::new(FakeAgy::default());
    tab.old_rustermd = true;
    tab.front = Some(agent::Front::Shell);
    tab.job = 0;
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..tab.message("never to shell")
    };
    refused(&mut tab, &message, Why::Ended);
}

/// Review-3 rule 2: when the foreground job is unknown or the process ended,
/// never send — even on an old `rustermd` with a stale report and box on screen.
#[test]
fn rule2_unknown_front_or_ended_never_sends_even_on_old_rustermd() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.old_rustermd = true;
    tab.front = Some(agent::Front::Unknown);
    tab.job = 0;
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..tab.message("never when unknown")
    };
    refused(&mut tab, &message, Why::Ended);

    struct EndedAgyTab(AgyTab);
    impl Tab for EndedAgyTab {
        fn look(&mut self) -> io::Result<Now> {
            let mut now = self.0.look()?;
            now.exit = Some(crate::terminal::ExitStatus::Code(0));
            Ok(now)
        }
        fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.0.write(bytes)
        }
        fn pause(&mut self, pause: Duration) -> io::Result<()> {
            self.0.pause(pause)
        }
        fn now(&self) -> Instant {
            self.0.now()
        }
        fn half_written(&self) -> bool {
            self.0.half_written()
        }
        fn at_prompt(&mut self) -> bool {
            self.0.at_prompt()
        }
        fn to_bottom(&mut self) {
            self.0.to_bottom()
        }
        fn front_job(&mut self) -> Option<u32> {
            Some(0)
        }
        fn front(&mut self) -> agent::Front {
            agent::Front::Other
        }
    }
    let mut ended = EndedAgyTab(AgyTab::new(FakeAgy::default()));
    ended.0.old_rustermd = true;
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..ended.0.message("never when exited")
    };
    assert_eq!(try_now(&mut ended, &message), not(Why::Ended));
    assert!(ended.0.writes.is_empty());
}

/// Review-3 rule 3: when both `status.job` and `front_job` exist and differ,
/// never send.
#[test]
fn rule3_mismatched_job_never_sends() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.front = Some(agent::Front::Other);
    tab.job = 0;
    tab.during = Some(|tab, pause| {
        if pause == 1 {
            tab.job = 77;
        }
    });
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..tab.message("wrong job")
    };
    refused(&mut tab, &message, Why::Ended);
}

/// Review-3 rule 4: a recognized foreground agent sends only when it matches
/// the recipient; another recognized agent is refused.
#[test]
fn rule4_recognized_agent_sends_only_to_matching_recipient() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.front = Some(agent::Front::Agent(Program::Agy));
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..tab.message("for agy")
    };
    assert_eq!(try_now(&mut tab, &message), Answer::Sent(Draft::None));
    assert_eq!(tab.agy.sent, ["for agy"]);

    let mut tab = AgyTab::new(FakeAgy::default());
    tab.front = Some(agent::Front::Agent(Program::Codex));
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..tab.message("wrong recipient")
    };
    refused(&mut tab, &message, Why::Ended);
}

/// Review-3 rule 5: an unrecognized non-shell foreground process sends when
/// `status.job` exists and matches `front_job`, the agent report is valid, and
/// the input box is readable; without `status.job` (old `rustermd`) it is
/// refused, and when the box cannot be read it waits (`Why::NoBox`).
#[test]
fn rule5_unrecognized_non_shell_sends_when_report_and_box_valid() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.front = Some(agent::Front::Other);
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..tab.message("for stand-in")
    };
    assert_eq!(try_now(&mut tab, &message), Answer::Sent(Draft::None));
    assert_eq!(tab.agy.sent, ["for stand-in"]);

    // Without `status.job` (old `rustermd`), held texts (`For::Agent`) are
    // refused under `Front::Other`, while normal messages (`For::Anyone`) keep
    // `main`'s behavior and still send when the report and box are valid.
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.old_rustermd = true;
    tab.front = Some(agent::Front::Other);
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..tab.message("refuse without job")
    };
    refused(&mut tab, &message, Why::Ended);

    let mut tab = AgyTab::new(FakeAgy::default());
    tab.old_rustermd = true;
    tab.front = Some(agent::Front::Other);
    assert_eq!(tab.send("normal old rustermd"), Answer::Sent(Draft::None));
    assert_eq!(tab.agy.sent, ["normal old rustermd"]);

    // Mismatched job under `Front::Other` (e.g. pwsh/xonsh after agy exited) is refused.
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.front = Some(agent::Front::Other);
    tab.job = 77;
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..tab.message("refuse wrong job")
    };
    refused(&mut tab, &message, Why::Ended);

    let mut tab = AgyTab::new(FakeAgy::default());
    tab.front = Some(agent::Front::Other);
    tab.screen = Some("\x1b[?2004h\x1b]7501;app=antigravity:state=idle\x07> ".into());
    held_back(&mut tab, Why::NoBox);
}

#[test]
fn recognized_agy_in_front_succeeds_for_agent_and_keys_and_old_rustermd() {
    for old_rustermd in [false, true] {
        let mut tab = AgyTab::new(FakeAgy::default());
        tab.in_front = true;
        tab.old_rustermd = old_rustermd;
        let message = Message {
            whom: For::Agent(Program::Agy),
            ..tab.message("normal agy")
        };
        assert_eq!(
            try_now(&mut tab, &message),
            Answer::Sent(Draft::None),
            "old_rustermd={old_rustermd}"
        );
        assert_eq!(tab.agy.sent, ["normal agy"]);

        let mut tab = AgyTab::new(FakeAgy::default());
        tab.in_front = true;
        tab.old_rustermd = old_rustermd;
        let message = Message {
            whom: For::AgentKeys {
                program: Program::Agy,
                enter: true,
            },
            ..tab.message("keys with enter for agy")
        };
        assert_eq!(
            try_now(&mut tab, &message),
            Answer::Sent(Draft::None),
            "keys old_rustermd={old_rustermd}"
        );
        assert_eq!(tab.agy.sent, ["keys with enter for agy"]);
    }
}

#[test]
fn old_rustermd_still_delivers_while_agy_is_in_front() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.old_rustermd = true;
    tab.in_front = true;
    tab.job = 0;
    let message = Message {
        whom: For::Agent(Program::Agy),
        ..tab.message("still here")
    };
    assert_eq!(try_now(&mut tab, &message), Answer::Sent(Draft::None));
    assert_eq!(tab.agy.sent, ["still here"]);
}

/// Review-2 item 3: a message tagged for `agy` (or `codex`) must never take the
/// Claude path if the tab switches to Claude Code on a look or retry.
#[test]
fn a_message_for_agy_or_codex_never_enters_claude_path() {
    for program in [Program::Agy, Program::Codex] {
        let mut tab = AgyTab::new(FakeAgy::default());
        let claude_screen = "\x1b]7501;state=idle:app=claude-code\x07\x1b[?2004h\
            \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\r\n\u{276f} \r\n\
            \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\x1b[2;3H";
        tab.screen = Some(claude_screen.to_owned());
        let message = Message {
            whom: For::Agent(program),
            ..tab.message("wrong agent")
        };
        assert_eq!(try_now(&mut tab, &message), not(Why::Ended), "{program:?}");
        assert!(tab.writes.is_empty(), "{program:?}: {:?}", tab.writes);
    }
}

#[test]
fn a_message_that_met_another_program_is_not_for_agy() {
    let mut tab = AgyTab::new(FakeAgy::default());
    let message = tab.message("hi");
    let _ = message.met.set("codex".into());
    refused(&mut tab, &message, Why::Ended);
}

#[test]
fn a_sender_that_went_away_types_nothing() {
    let mut tab = AgyTab::new(FakeAgy::default());
    let message = tab.message("hi");
    message.call.gone.store(true, Ordering::SeqCst);
    refused(&mut tab, &message, Why::Gone);
}

#[test]
fn an_agy_that_ends_while_it_is_looked_at_gets_nothing() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.during = Some(|tab, _| tab.screen = Some("$ ".into()));
    let message = tab.message("hi");
    refused(&mut tab, &message, Why::Ended);
}

#[test]
fn a_box_that_changes_all_the_time_gets_nothing() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.during = Some(|tab, _| tab.typed += 1);
    held_back(&mut tab, Why::Typing);
}

#[test]
fn looks_that_are_too_slow_get_nothing_typed() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.slow_from = Some(0);
    held_back(&mut tab, Why::Slow);
}

/// The text is in the box, and nothing tells that it is still the same.
#[test]
fn looks_that_are_too_slow_get_no_enter() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.slow_from = Some(1);
    assert_eq!(tab.send("hi"), not(Why::NotReady));
    assert_eq!(tab.writes.len(), 1, "{:?}", tab.writes);
}

#[test]
fn a_box_that_cannot_be_read_behind_the_text_gets_no_enter() {
    let no_paste: fn(&mut AgyTab, usize) = |tab, _| tab.no_paste = !tab.writes.is_empty();
    let at_prompt: fn(&mut AgyTab, usize) = |tab, _| {
        if !tab.writes.is_empty() {
            tab.agy.other_footer = true;
            tab.agy.text.clear();
            tab.prompt = true;
        }
    };
    for during in [no_paste, at_prompt] {
        let mut tab = AgyTab::new(FakeAgy::default());
        tab.during = Some(during);
        assert_eq!(tab.send("hi"), not(Why::NotRead));
        assert_eq!(tab.writes.len(), 1, "{:?}", tab.writes);
    }
}

#[test]
fn a_tab_that_closes_behind_the_text_gets_no_enter() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.closed_after = Some(1);
    assert_eq!(tab.send("hi"), not(Why::EndedTyped));
    assert_eq!(tab.writes.len(), 1, "{:?}", tab.writes);
    // Also when the Enter is what finds it closed.
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.refused_write = Some(2);
    assert_eq!(tab.send("hi"), not(Why::EndedTyped));
    assert_eq!(tab.writes.len(), 1, "{:?}", tab.writes);
}

/// Nobody can say that such a message was not sent, and nothing is typed again.
#[test]
fn a_lost_answer_to_a_write_is_not_known() {
    for lost in [1, 2] {
        let mut tab = AgyTab::new(FakeAgy::default());
        tab.lost_write = Some(lost);
        let answer = tab.send("hi");
        assert_eq!(answer, not(Why::Unknown), "write {lost}");
        assert_eq!(answer.not_sent().expect("why").1, Outcome::Unknown);
        assert_eq!(tab.writes.len(), lost, "{:?}", tab.writes);
    }
}

#[test]
fn a_message_is_sent_with_one_or_more_background_tasks() {
    let t1 = "  ● [19:33:52] cargoq test --lib … running".to_owned();
    let t2 = "  ● [19:34:05] cargoq clippy --workspace … running".to_owned();
    for (cols, tasks) in [
        (80, vec![]),
        (80, vec![t1.clone()]),
        (80, vec![t1.clone(), t2.clone()]),
        (40, vec![t1.clone()]),
        (30, vec![t1]),
    ] {
        let mut agy = FakeAgy::default();
        agy.columns = cols;
        agy.tasks = tasks;
        let mut tab = AgyTab::new(agy);
        assert_eq!(tab.send("hello"), Answer::Sent(Draft::None), "cols={cols}");
        assert_eq!(tab.agy.sent, ["hello"]);
    }
}

#[test]
fn a_task_ending_between_two_looks_still_delivers() {
    let mut agy = FakeAgy::default();
    agy.columns = 80;
    agy.tasks = vec!["  ● [19:33:52] cargoq test --lib … running".to_owned()];
    let mut tab = AgyTab::new(agy);
    tab.during = Some(|tab, pause| {
        if pause == 1 {
            tab.agy.tasks.clear();
        }
    });
    assert_eq!(tab.send("after task"), Answer::Sent(Draft::None));
    assert_eq!(tab.agy.sent, ["after task"]);
}

#[test]
fn background_tasks_keep_draft_shell_question_and_unknown_checks() {
    let task = vec!["  ● [19:33:52] cargoq test --lib … running".to_owned()];

    // Draft in the box is never overwritten.
    let mut agy = FakeAgy::default();
    agy.columns = 80;
    agy.tasks = task.clone();
    agy.key(b"mine");
    held_back(&mut AgyTab::new(agy), Why::DraftThere);

    // Shell mode is still refused.
    let mut agy = FakeAgy::default();
    agy.columns = 80;
    agy.tasks = task.clone();
    agy.key(b"!");
    held_back(&mut AgyTab::new(agy), Why::ShellMode);

    // Question is still refused.
    let mut agy = FakeAgy::default();
    agy.columns = 80;
    agy.tasks = task.clone();
    agy.asks = Some("permission");
    held_back(&mut AgyTab::new(agy), Why::Question);

    // Unrecognized task row is refused.
    let mut agy = FakeAgy::default();
    agy.columns = 80;
    agy.tasks = vec!["  unrecognized dialog line".to_owned()];
    held_back(&mut AgyTab::new(agy), Why::NoBox);

    // Unrecognized footer behind task list is refused.
    let mut agy = FakeAgy::default();
    agy.columns = 80;
    agy.tasks = task;
    agy.task_footer = Some("press ctrl+c again to exit".to_owned());
    held_back(&mut AgyTab::new(agy), Why::NoBox);
}

#[test]
fn a_tall_message_with_overflow_indicator_is_sent_once() {
    // 14 lines with box cap 13 -> `↑ 1 more lines`; 17 lines -> `↑ 4 more lines`.
    for (line_count, dim, tasks, cols) in [
        (14, false, false, 80),
        (14, true, false, 80),
        (17, false, false, 80),
        (14, false, true, 80),
        (14, false, false, 40),
    ] {
        let text = (1..=line_count)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut agy = FakeAgy::default();
        agy.columns = cols;
        agy.max_box_rows = Some(13);
        agy.dim_overflow = dim;
        if tasks {
            agy.tasks = vec!["  ● [19:33:52] cargoq test --lib … running".to_owned()];
        }
        let mut tab = AgyTab::new(agy);
        assert_eq!(
            tab.send(&text),
            Answer::Sent(Draft::None),
            "lines={line_count} dim={dim} tasks={tasks} cols={cols}"
        );
        assert_eq!(tab.agy.sent, [text.as_str()]);
        assert_eq!(tab.writes.iter().filter(|w| *w == ENTER).count(), 1);
    }
}

#[test]
fn a_tall_wrapped_chinese_message_is_sent_once() {
    let long_cjk = "這是一段很長的中文測試訊息用來確認輸入框折行後的每一行都能精確比對並送出";
    let text = format!(
        "標題行一\n{long_cjk}\n行三\n行四\n行五\n行六\n行七\n行八\n行九\n行十\n行十一\n行十二"
    );
    for (cols, right_margin, wrap_words) in [
        (80, 0, false),
        (80, 2, false),
        (50, 0, false),
        (40, 1, false),
        (40, 0, true),
    ] {
        let mut agy = FakeAgy::default();
        agy.columns = cols;
        agy.max_box_rows = Some(10);
        agy.right_margin = right_margin;
        agy.wrap_words = wrap_words;
        let mut tab = AgyTab::new(agy);
        assert_eq!(
            tab.send(&text),
            Answer::Sent(Draft::None),
            "cols={cols} margin={right_margin} word={wrap_words}"
        );
        assert_eq!(tab.agy.sent, [text.as_str()]);
    }
}

#[test]
fn a_tall_message_mismatch_gets_no_enter() {
    let text = (1..=14)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");

    // Hidden line count off by +1 or -1.
    for delta in [1, -1] {
        let mut agy = FakeAgy::default();
        agy.columns = 80;
        agy.max_box_rows = Some(12);
        agy.hidden_delta = delta;
        let mut tab = AgyTab::new(agy);
        assert_eq!(tab.send(&text), not(Why::NotShown), "delta={delta}");
        assert_eq!(tab.writes.len(), 1, "no Enter for delta={delta}");
        assert!(tab.agy.sent.is_empty());
    }

    // One visible line differs by a single character.
    let mut agy = FakeAgy::default();
    agy.columns = 80;
    agy.max_box_rows = Some(13);
    agy.tamper_visible = Some((5, "line X".to_owned()));
    let mut tab = AgyTab::new(agy);
    assert_eq!(tab.send(&text), not(Why::NotShown));
    assert_eq!(tab.writes.len(), 1);
    assert!(tab.agy.sent.is_empty());

    // User's tall draft already showing `↑ N more lines` before paste.
    let mut agy = FakeAgy::default();
    agy.columns = 80;
    agy.max_box_rows = Some(13);
    agy.paste(&text);
    held_back(&mut AgyTab::new(agy), Why::DraftThere);

    // Question appears after the tall message is pasted.
    let mut agy = FakeAgy::default();
    agy.columns = 80;
    agy.max_box_rows = Some(13);
    agy.asks_after_paste = true;
    let mut tab = AgyTab::new(agy);
    assert_eq!(tab.send(&text), not(Why::QuestionBehind));
    assert_eq!(tab.writes.len(), 1);
    assert_eq!(tab.agy.allowed, 0);
}
