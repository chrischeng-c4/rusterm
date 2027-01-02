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
    last_keys: LastKeys,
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
            last_keys: LastKeys::default(),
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

    fn user_key(&mut self, bytes: &[u8]) {
        self.half = half_written_after(self.half, bytes);
        self.last_keys.note(bytes, self.time);
        self.typed += 1;
        self.agy.key(bytes);
    }

    fn user_key_not_drawn(&mut self, bytes: &[u8]) {
        self.half = half_written_after(self.half, bytes);
        self.last_keys.note(bytes, self.time);
        self.typed += 1;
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
            guard: TurnGuard::default(),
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
        self.last_keys.note(bytes, self.time);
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

    fn last_keys(&self) -> LastKeys {
        self.last_keys.clone()
    }

    fn keys_are_drawn(&mut self) {
        self.last_keys.are_drawn();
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
    let stage = match why {
        Why::NotShown
        | Why::NotRead
        | Why::NotReady
        | Why::QuestionBehind
        | Why::ShellBehind
        | Why::MenuBehind
        | Why::TypedBehind
        | Why::EndedTyped => Stage::InBox,
        Why::StillThere | Why::Unknown => Stage::Entered,
        _ => Stage::Untouched,
    };
    Answer::Not {
        stage,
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
    // The old half-written mark alone no longer stops `agy` when the box is empty.
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.half = true;
    assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
    assert_eq!(tab.agy.sent, ["hi"]);
    // Rule 4 still holds: a key typed right before the message that is not drawn yet stops it.
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.user_key_not_drawn(b"x");
    held_back(&mut tab, Why::NotDrawn);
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
    assert_eq!(try_now(&mut tab, &message), not(Why::EndedTyped));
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
    assert_eq!(try_now(&mut tab, &message), not(Why::EndedTyped));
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
    refused(&mut tab, &message, Why::Slow);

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
    for (lost, stage) in [(1, Stage::InBox), (2, Stage::Entered)] {
        let mut tab = AgyTab::new(FakeAgy::default());
        tab.lost_write = Some(lost);
        let answer = tab.send("hi");
        assert_eq!(
            answer,
            Answer::Not {
                stage,
                why: Why::Unknown,
                stashed: false,
            },
            "write {lost}"
        );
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

/// Renders an 80-column `agy` 1.6.x overflow screen directly from the given
/// visible rows and hidden line count.
fn agy_overflow_screen(cols: usize, hidden: usize, visible_rows: &[&str]) -> String {
    const GREY: &str = "\x1b[38;2;154;160;166m";
    const BLUE: &str = "\x1b[38;2;138;180;248m";
    let edge = format!("\x1b[38;2;60;64;67m{}\x1b[m", "─".repeat(cols));
    let mut lines = vec!["  Antigravity CLI 1.6.5".to_owned(), edge.clone()];
    lines.push(format!("{BLUE}>\x1b[m {GREY}↑ {hidden} more lines\x1b[m"));
    for row in visible_rows {
        lines.push(format!("  {row}"));
    }
    let last_w: usize = visible_rows.last().map_or(0, |r| {
        r.chars()
            .map(|c| unicode_width::UnicodeWidthChar::width(c).unwrap_or(0))
            .sum()
    });
    let cursor = (lines.len(), 3 + last_w);
    lines.push(edge);
    lines.push(format!("{GREY}esc to cancel\x1b[m"));
    format!(
        "\x1b[?2004h\x1b[H\x1b[J\x1b]7501;app=antigravity:state=idle\x07{}\x1b[{};{}H\x1b[?25h",
        lines.join("\r\n"),
        cursor.0,
        cursor.1
    )
}

#[test]
fn issue_540_long_chinese_message_with_different_agy_wraps_is_sent() {
    // Reproduces the two real diff lines from issue #540 at 80 columns:
    //   Ours (width 77/78): `… ready（例如沿用 ` / `ECHO）。`
    //   agy:                `… ` / `ready（例如沿用 ECHO）。`
    //
    //   Ours (width 76..78): `…並驗證 shell 收到 0 ` / `個字、…`
    //   agy:                 `…並驗證 shell 收到 ` / `0 個字、新…`
    let dw = |s: &str| -> usize {
        s.chars()
            .map(|c| unicode_width::UnicodeWidthChar::width(c).unwrap_or(0))
            .sum()
    };
    let prefix_a = "請先確認本機服務已經啟動完成並回報目前狀態直到準備好都顯示 ok"; // width 61
    assert_eq!(dw(prefix_a), 61);
    assert_eq!(dw("ready（例如沿用"), 15);
    let para_a = format!("{prefix_a} ready（例如沿用 ECHO）。");
    let prefix_b = "接著執行完整測試流程確認所有項目都通過之後再印出摘要結果並驗證 shell 收到"; // width 73
    assert_eq!(dw(prefix_b), 73);
    let para_b = format!("{prefix_b} 0 個字、新檔案與舊紀錄都保持不變");

    // 25 hidden rows (short distinct lines) + 12 visible rows = 37 drawn rows.
    let hidden_lines: Vec<String> = (1..=25).map(|n| format!("前段說明第 {n} 項")).collect();
    let visible_tail_paras = [
        "後續檢查項目 A",
        "後續檢查項目 B",
        "後續檢查項目 C",
        "後續檢查項目 D",
        "後續檢查項目 E",
        "後續檢查項目 F",
        "後續檢查項目 G",
        "最後結論",
    ];
    let mut all_paras = hidden_lines.clone();
    all_paras.push(para_a.clone());
    all_paras.push(para_b.clone());
    for p in visible_tail_paras {
        all_paras.push(p.to_owned());
    }
    let text = all_paras.join("\n");

    let mut visible_rows: Vec<String> = vec![
        prefix_a.to_owned(),
        "ready（例如沿用 ECHO）。".to_owned(),
        prefix_b.to_owned(),
        "0 個字、新檔案與舊紀錄都保持不變".to_owned(),
    ];
    for p in visible_tail_paras {
        visible_rows.push(p.to_owned());
    }
    assert_eq!(visible_rows.len(), 12);
    let visible_refs: Vec<&str> = visible_rows.iter().map(String::as_str).collect();
    let screen = agy_overflow_screen(80, 25, &visible_refs);
    let snap = snapshot_from_vt(80, 60, screen.as_bytes());
    assert!(
        (super::agy::AGY.holds)(&snap, &text),
        "expected holds() to accept agy's wrap points for issue #540"
    );

    // Also verify end-to-end delivery through `try_now` using the real 80-col screen.
    let mut agy = FakeAgy::default();
    agy.columns = 80;
    let mut tab = AgyTab::new(agy);
    // Once the message is pasted, show the real `agy` overflow screen; once Enter
    // is sent, revert to the empty `agy` screen.
    tab.during = Some(|tab, _| {
        if tab.writes.len() == 1 {
            let prefix_a = "請先確認本機服務已經啟動完成並回報目前狀態直到準備好都顯示 ok";
            let prefix_b =
                "接著執行完整測試流程確認所有項目都通過之後再印出摘要結果並驗證 shell 收到";
            let visible = [
                prefix_a,
                "ready（例如沿用 ECHO）。",
                prefix_b,
                "0 個字、新檔案與舊紀錄都保持不變",
                "後續檢查項目 A",
                "後續檢查項目 B",
                "後續檢查項目 C",
                "後續檢查項目 D",
                "後續檢查項目 E",
                "後續檢查項目 F",
                "後續檢查項目 G",
                "最後結論",
            ];
            tab.screen = Some(agy_overflow_screen(80, 25, &visible));
        } else if tab.writes.len() >= 2 {
            tab.screen = None;
        }
    });
    assert_eq!(tab.send(&text), Answer::Sent(Draft::None));
    assert_eq!(tab.agy.sent, [text]);
    assert_eq!(tab.writes.iter().filter(|w| *w == ENTER).count(), 1);
}

#[test]
fn issue_540_not_shown_reason_mentions_text_may_remain_in_box() {
    let mut agy = FakeAgy::default();
    agy.columns = 80;
    agy.max_box_rows = Some(13);
    agy.tamper_visible = Some((3, "different text".to_owned()));
    let text = (1..=14)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut tab = AgyTab::new(agy);
    let answer = tab.send(&text);
    assert_eq!(answer, not(Why::NotShown));
    assert_eq!(tab.writes.len(), 1);
    let (reason, _) = answer.not_sent().expect("not sent");
    assert!(
        reason.contains("still be in the input box"),
        "expected NotShown reason to say text can remain in input box, got: {reason}"
    );
}

#[test]
fn issue_540_rejects_user_text_missing_parts_changed_text_and_suspicious_hidden() {
    let holds = super::agy::AGY.holds;
    let base_paras: Vec<String> = (1..=20).map(|n| format!("paragraph line {n}")).collect();
    let text = base_paras.join("\n");
    let vis = |from: usize, to: usize| base_paras[from..to].to_vec();

    let check = |cols: usize, hidden: usize, rows: &[&str], msg: &str| -> bool {
        let screen = agy_overflow_screen(cols, hidden, rows);
        let snap = snapshot_from_vt(cols as u16, 60, screen.as_bytes());
        holds(&snap, msg)
    };

    // Baseline: exact tail of 10 rows with 10 hidden rows passes.
    let v_ok = vis(10, 20);
    let r_ok: Vec<&str> = v_ok.iter().map(String::as_str).collect();
    assert!(check(80, 10, &r_ok, &text));

    // 1. User typed text BEFORE the message -> extra hidden line(s).
    assert!(!check(80, 11, &r_ok, &text));
    assert!(!check(80, 15, &r_ok, &text));

    // 1b. Single-char prefix before a full-width (78-col) first line pushes it
    //     to 2 hidden lines; observed visible width 78 tightens width_lo to 78.
    let full_a = "a".repeat(78);
    let full_b = "b".repeat(78);
    let full_c = "c".repeat(78);
    let full_msg = format!("{full_a}\n{full_b}\n{full_c}");
    assert!(check(80, 1, &[&full_b, &full_c], &full_msg));
    assert!(!check(80, 2, &[&full_b, &full_c], &full_msg));

    // 2. User typed text AFTER the message (extra char, word, trailing Enter).
    let mut extra_char = v_ok.clone();
    extra_char.last_mut().unwrap().push('x');
    let r: Vec<&str> = extra_char.iter().map(String::as_str).collect();
    assert!(!check(80, 10, &r, &text));

    let mut extra_blank = v_ok.clone();
    extra_blank.push(String::new());
    let r: Vec<&str> = extra_blank.iter().map(String::as_str).collect();
    assert!(!check(80, 9, &r, &text));
    assert!(!check(80, 10, &r, &text));

    // 2b. Extra emoji after the message that also appeared in the hidden part
    //     must be rejected (symbols are scoped to the visible slice only).
    let emoji_msg = format!("🎉 hidden start\n{}", base_paras[1..].join("\n"));
    let mut with_extra_emoji = vis(10, 20);
    with_extra_emoji.last_mut().unwrap().push('🎉');
    let r: Vec<&str> = with_extra_emoji.iter().map(String::as_str).collect();
    assert!(!check(80, 10, &r, &emoji_msg));

    // 3. Missing segment (deleted paragraph, deleted char, merged paragraphs,
    //    missing blank line).
    let mut missing_para = v_ok.clone();
    missing_para.remove(4);
    let r: Vec<&str> = missing_para.iter().map(String::as_str).collect();
    assert!(!check(80, 10, &r, &text));
    assert!(!check(80, 11, &r, &text));

    let mut merged = v_ok.clone();
    let next = merged.remove(5);
    merged[4].push_str(&next);
    let r: Vec<&str> = merged.iter().map(String::as_str).collect();
    assert!(!check(80, 10, &r, &text));
    assert!(!check(80, 11, &r, &text));

    let blank_msg = "top\n\nmid\n\nbottom\nend";
    assert!(check(80, 2, &["mid", "", "bottom", "end"], blank_msg));
    assert!(!check(80, 2, &["mid", "bottom", "end"], blank_msg));
    assert!(!check(80, 2, &["mid", "", "", "bottom", "end"], blank_msg));

    // 4. Different content (single char changed, internal ASCII space changed,
    //    fullwidth space altered).
    let mut changed = v_ok.clone();
    changed[3] = "paragraph line X".to_owned();
    let r: Vec<&str> = changed.iter().map(String::as_str).collect();
    assert!(!check(80, 10, &r, &text));

    let mut extra_space = v_ok.clone();
    extra_space[2] = "paragraph  line 13".to_owned();
    let r: Vec<&str> = extra_space.iter().map(String::as_str).collect();
    assert!(!check(80, 10, &r, &text));

    let fw_msg = "h1\nh2\nh3\n甲\u{3000}乙\nend";
    assert!(check(80, 3, &["甲\u{3000}乙", "end"], fw_msg));
    assert!(!check(80, 3, &["甲 乙", "end"], fw_msg));

    // 5. Suspicious hidden part only (too few, too many, or nothing missing).
    assert!(!check(80, 9, &r_ok, &text));
    assert!(!check(80, 0, &r_ok, &text));
    let whole: Vec<&str> = base_paras.iter().map(String::as_str).collect();
    assert!(!check(80, 1, &whole, &text));

    // 6. Blank-only visible tail is refused when uncertain.
    let trailing_blanks = "hello\n\n\n\n";
    assert!(!check(80, 1, &["", "", ""], trailing_blanks));
}

/// Splits `para` into rows at arbitrary positions (simulating `agy`'s wrap
/// differing from both `Wrap::Char` and `Wrap::Word`).
fn wrap_with_shift(para: &str, width: usize, shift: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut cur = String::new();
    let mut used = 0usize;
    let mut target = width.saturating_sub(shift).max(4);
    let mut line_idx = 0usize;
    for ch in para.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used > 0 && used + cw > target {
            rows.push(cur.trim_end().to_owned());
            cur.clear();
            used = 0;
            line_idx += 1;
            target = if line_idx.is_multiple_of(2) {
                width.saturating_sub(shift).max(4)
            } else {
                width
            };
        }
        cur.push(ch);
        used += cw;
    }
    rows.push(cur.trim_end().to_owned());
    rows
}

#[test]
fn issue_540_matrix_wraps_at_60_80_120() {
    let holds = super::agy::AGY.holds;

    let pure_cjk = "這是一段純中文測試訊息沒有任何空白字元用來確認輸入框折行位置不同時依然能正確比對並安全送出避免卡住";
    let pure_en = "This is a long pure English paragraph with several words of varying lengths so wrapping rules differ across terminals and CLI versions cleanly";
    let mixed = "請先確認本機服務 ready（例如沿用 ECHO）。接著驗證 shell 收到 0 個字、新檔案與舊紀錄都保持不變，並回報 cargoq test --lib --locked 的結果";
    let long_word = "https://example.invalid/".to_owned() + &"abcdefghij0123456789".repeat(10);
    let fullwidth_punct =
        "甲，乙。丙、丁；戊：己（「庚」『辛』）！壬？癸，子。丑、寅；卯：辰（「巳」『午』）！未？";

    let cases: [(&str, String); 6] = [
        (
            "pure_chinese",
            format!("前導\n{pure_cjk}\n中段\n{pure_cjk}\n結尾"),
        ),
        (
            "pure_english",
            format!("Intro\n{pure_en}\nMiddle\n{pure_en}\nOutro"),
        ),
        ("mixed", format!("標題\n{mixed}\n\n{mixed}\n完成")),
        (
            "long_word",
            format!("URL:\n{long_word}\nDone\n{long_word}\nEnd"),
        ),
        (
            "blank_lines",
            format!("一\n\n{pure_cjk}\n\n\n{mixed}\n\n尾\n"),
        ),
        (
            "fullwidth_punct",
            format!("開始\n{fullwidth_punct}\n繼續\n{fullwidth_punct}\n結束"),
        ),
    ];

    for cols in [60usize, 80, 120] {
        let width = cols - 2;
        for (name, text) in &cases {
            let paras: Vec<&str> = text.split('\n').collect();
            let mut rendered = Vec::new();
            for (idx, para) in paras.iter().enumerate() {
                if para.is_empty() {
                    rendered.push(String::new());
                } else {
                    // Alternate shifted breaks across lines (including inside
                    // the hidden part and visible part).
                    let shift = if idx % 2 == 0 { 0 } else { 2 };
                    rendered.extend(wrap_with_shift(para, width, shift));
                }
            }
            // Ensure at least 1 hidden row and at least 2 visible content rows.
            let visible_count = rendered.len().clamp(2, 4);
            let hidden = rendered.len().saturating_sub(visible_count).max(1);
            let visible_rows: Vec<&str> = rendered[rendered.len() - (rendered.len() - hidden)..]
                .iter()
                .map(String::as_str)
                .collect();
            // Skip blank-only visible tails (which are intentionally refused).
            if visible_rows
                .iter()
                .all(|r| r.chars().all(char::is_whitespace))
            {
                continue;
            }
            let screen = agy_overflow_screen(cols, hidden, &visible_rows);
            let snap = snapshot_from_vt(cols as u16, 60, screen.as_bytes());
            assert!(
                holds(&snap, text),
                "matrix failed: case={name} cols={cols} hidden={hidden} visible={visible_rows:?}"
            );
            // Also verify that an extra bogus hidden line (when count is tight)
            // or tampered last line is refused.
            let mut tampered: Vec<String> = visible_rows.iter().map(|s| (*s).to_owned()).collect();
            if let Some(last_non_empty) = tampered.iter_mut().rev().find(|r| !r.is_empty()) {
                last_non_empty.push('!');
                let t_refs: Vec<&str> = tampered.iter().map(String::as_str).collect();
                let bad_screen = agy_overflow_screen(cols, hidden, &t_refs);
                let bad_snap = snapshot_from_vt(cols as u16, 60, bad_screen.as_bytes());
                assert!(
                    !holds(&bad_snap, text),
                    "expected tampered rejection: case={name} cols={cols}"
                );
            }
        }
    }
}

#[test]
fn issue_540_long_single_paragraph_exceeds_old_budget_and_is_accepted() {
    let holds = super::agy::AGY.holds;

    // 1. At 120 columns, a single wrapped English paragraph with 10 visible rows
    //    (~1100 visible chars) exceeds the WIP 512-step per-cut budget.
    let long_en = "the quick brown fox jumps over the lazy dog again ".repeat(40);
    let cols = 120usize;
    let width = cols - 2;
    let rows = wrap_with_shift(&long_en, width, 1);
    assert!(rows.len() >= 15);
    let visible_count = 10usize;
    let hidden = rows.len() - visible_count;
    let visible_rows: Vec<&str> = rows[hidden..].iter().map(String::as_str).collect();
    let vis_chars: usize = visible_rows.iter().map(|r| r.chars().count()).sum();
    assert!(vis_chars > 600, "vis_chars={vis_chars}");
    let snap = snapshot_from_vt(
        cols as u16,
        60,
        agy_overflow_screen(cols, hidden, &visible_rows).as_bytes(),
    );
    assert!(
        holds(&snap, &long_en),
        "expected long single English paragraph cut box to match (hidden={hidden}, vis_chars={vis_chars})"
    );

    let mut tampered: Vec<String> = visible_rows.iter().map(|s| (*s).to_owned()).collect();
    tampered.last_mut().unwrap().push('x');
    let t_refs: Vec<&str> = tampered.iter().map(String::as_str).collect();
    let bad_snap = snapshot_from_vt(
        cols as u16,
        60,
        agy_overflow_screen(cols, hidden, &t_refs).as_bytes(),
    );
    assert!(!holds(&bad_snap, &long_en));

    // 2. Repeated CJK character in a single paragraph (> 1000 chars) where many
    //    positions share the first visible character (exceeds WIP 4096 total budget).
    let long_cjk = "的".repeat(600) + "結尾內容";
    let cols = 80usize;
    let cjk_rows = wrap_with_shift(&long_cjk, cols - 2, 0);
    assert!(cjk_rows.len() >= 14);
    let cjk_hidden = cjk_rows.len() - 10;
    let cjk_vis: Vec<&str> = cjk_rows[cjk_hidden..].iter().map(String::as_str).collect();
    let cjk_snap = snapshot_from_vt(
        cols as u16,
        60,
        agy_overflow_screen(cols, cjk_hidden, &cjk_vis).as_bytes(),
    );
    assert!(
        holds(&cjk_snap, &long_cjk),
        "expected repeated-char CJK paragraph to match (hidden={cjk_hidden})"
    );
}

#[test]
fn issue_540_tabs_and_trailing_fullwidth_space_and_hidden_edge_cases() {
    let holds = super::agy::AGY.holds;

    // 1. Tabs rendered as spaces to 8-col tab stops (matches `agy_box_real::tabs`).
    let tab_lines: Vec<String> = (1..=20)
        .map(|n| format!("row {n}\tvalue\t值 {n}"))
        .collect();
    let tab_text = tab_lines.join("\n");
    let expand_tabs = |s: &str| -> String {
        let mut out = String::new();
        let mut col = 0usize;
        for ch in s.chars() {
            if ch == '\t' {
                let pad = 8 - (col % 8);
                for _ in 0..pad {
                    out.push(' ');
                }
                col += pad;
            } else {
                out.push(ch);
                col += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            }
        }
        out
    };
    let expanded: Vec<String> = tab_lines[10..].iter().map(|s| expand_tabs(s)).collect();
    let exp_refs: Vec<&str> = expanded.iter().map(String::as_str).collect();
    let snap = snapshot_from_vt(80, 60, agy_overflow_screen(80, 10, &exp_refs).as_bytes());
    assert!(
        holds(&snap, &tab_text),
        "expected tab-expanded rows to match"
    );

    // 9 spaces in place of a single tab must still be rejected.
    let mut too_many_spaces = expanded.clone();
    too_many_spaces[0] = "row 11         value   值 11".to_owned();
    let bad_refs: Vec<&str> = too_many_spaces.iter().map(String::as_str).collect();
    let bad_snap = snapshot_from_vt(80, 60, agy_overflow_screen(80, 10, &bad_refs).as_bytes());
    assert!(!holds(&bad_snap, &tab_text));

    // 2. Trailing fullwidth space (`\u{3000}`) is trimmed by `input_box::typed()`.
    let mut fw_lines: Vec<String> = (1..=15).map(|n| format!("line {n}")).collect();
    fw_lines[12].push('\u{3000}');
    let fw_text = fw_lines.join("\n");
    let fw_vis: Vec<&str> = fw_lines[5..].iter().map(|s| s.trim_end()).collect();
    let fw_snap = snapshot_from_vt(80, 60, agy_overflow_screen(80, 5, &fw_vis).as_bytes());
    assert!(
        holds(&fw_snap, &fw_text),
        "expected trailing fullwidth space to match screen-trimmed row"
    );

    // 3. Dropped leading symbol on a short single paragraph must not count as a hidden line.
    let sym_text = format!("🎉{}", "a".repeat(40));
    let sym_vis = ["a".repeat(40)];
    let sym_refs: Vec<&str> = sym_vis.iter().map(String::as_str).collect();
    let sym_snap = snapshot_from_vt(80, 60, agy_overflow_screen(80, 1, &sym_refs).as_bytes());
    assert!(
        !holds(&sym_snap, &sym_text),
        "expected symbol-only mid-paragraph hidden prefix to be rejected"
    );

    // 4. Space-only mid-paragraph hidden prefix uses its actual line count (160 spaces -> 2..3 lines).
    let spaces_text = format!("{}{}", " ".repeat(160), "tail content");
    let spaces_vis = ["tail content"];
    let sp_snap_2 = snapshot_from_vt(80, 60, agy_overflow_screen(80, 2, &spaces_vis).as_bytes());
    let sp_snap_1 = snapshot_from_vt(80, 60, agy_overflow_screen(80, 1, &spaces_vis).as_bytes());
    assert!(holds(&sp_snap_2, &spaces_text));
    assert!(
        !holds(&sp_snap_1, &spaces_text),
        "expected 160 hidden spaces at 80 cols to reject hidden=1"
    );
}

#[test]
fn issue_540_review_rejects_impossible_hidden_prefix_wraps() {
    let holds = super::agy::AGY.holds;
    let check = |cols: usize, hidden: usize, rows: &[&str], msg: &str| -> bool {
        let screen = agy_overflow_screen(cols, hidden, rows);
        let snap = snapshot_from_vt(cols as u16, 60, screen.as_bytes());
        holds(&snap, msg)
    };

    let tail: Vec<String> = (1..=11).map(|n| format!("後續第 {n} 行")).collect();
    let tail_refs: Vec<&str> = tail.iter().map(String::as_str).collect();

    // Exact review counterexample: `甲乙` (4 cols) cannot wrap into 2 lines at 80 cols.
    let msg = format!("甲乙\n{}", tail.join("\n"));
    let mut vis = vec!["乙"];
    vis.extend_from_slice(&tail_refs);
    assert!(
        !check(80, 1, &vis, &msg),
        "expected 4-col paragraph `甲乙` cut across hidden line to be rejected"
    );

    // Multi-line variant: 78-col prefix + `甲乙` cannot break between `甲` and `乙`.
    let msg_multi = format!("{}甲乙\n{}", "a".repeat(78), tail.join("\n"));
    assert!(
        !check(80, 2, &vis, &msg_multi),
        "expected impossible break between `甲` and `乙` on line 2 to be rejected"
    );

    // Short space-separated prefix: `foo bar baz` (11 cols) cannot wrap before `baz`.
    let msg_short_ws = format!("foo bar baz\n{}", tail.join("\n"));
    let mut vis_baz = vec!["baz"];
    vis_baz.extend_from_slice(&tail_refs);
    assert!(
        !check(80, 1, &vis_baz, &msg_short_ws),
        "expected short word-wrapped prefix `foo bar` to be rejected"
    );

    // Multi-line word-wrap variant with short first line: `hi <75 a's> 甲乙`.
    let msg_word_multi = format!("hi {} 甲乙\n{}", "a".repeat(75), tail.join("\n"));
    assert!(!check(80, 2, &vis, &msg_word_multi));
    assert!(!check(80, 3, &vis, &msg_word_multi));

    // Positive control: genuine word wrap before a 78-col word.
    let long_word = "a".repeat(78);
    let msg_word_wrap = format!("甲 {long_word}\n{}", tail.join("\n"));
    let mut vis_word = vec![long_word.as_str()];
    vis_word.extend_from_slice(&tail_refs);
    assert!(
        check(80, 1, &vis_word, &msg_word_wrap),
        "expected genuine word wrap before 78-col word to be accepted"
    );

    // Positive controls: #540's two real wrap points when the cut lands right at them.
    let prefix_a = "請先確認本機服務已經啟動完成並回報目前狀態直到準備好都顯示 ok"; // width 61
    let row_a = "ready（例如沿用 ECHO）。"; // width 24
    let msg_a = format!("{prefix_a} {row_a}\n{}", tail.join("\n"));
    let mut vis_a = vec![row_a];
    vis_a.extend_from_slice(&tail_refs);
    assert!(
        check(80, 1, &vis_a, &msg_a),
        "expected #540 wrap point A right at cut boundary to be accepted"
    );

    let prefix_b = "接著執行完整測試流程確認所有項目都通過之後再印出摘要結果並驗證 shell 收到"; // width 73
    let row_b = "0 個字、新檔案與舊紀錄都保持不變"; // width 32
    let msg_b = format!("{prefix_b} {row_b}\n{}", tail.join("\n"));
    let mut vis_b = vec![row_b];
    vis_b.extend_from_slice(&tail_refs);
    assert!(
        check(80, 1, &vis_b, &msg_b),
        "expected #540 wrap point B right at cut boundary to be accepted"
    );
}

#[test]
fn issue_540_review_rejects_lost_symbols_in_cut_box() {
    let holds = super::agy::AGY.holds;
    let check = |hidden: usize, rows: &[&str], msg: &str| -> bool {
        let screen = agy_overflow_screen(80, hidden, rows);
        let snap = snapshot_from_vt(80, 60, screen.as_bytes());
        holds(&snap, msg)
    };
    let hidden_lines: Vec<String> = (1..=10).map(|n| format!("前段第 {n} 行")).collect();
    let tail: Vec<String> = (1..=6).map(|n| format!("後段第 {n} 行")).collect();

    for (expected, shown, label) in [
        ("請刪除❌資料", "請刪除資料", "middle cross mark"),
        ("完成✅", "完成", "trailing check mark"),
        ("🎉結果", "結果", "leading party popper"),
    ] {
        let mut paras = hidden_lines.clone();
        paras.push(expected.to_owned());
        paras.extend(tail.clone());
        let msg = paras.join("\n");

        let mut bad_vis = vec![shown];
        bad_vis.extend(tail.iter().map(String::as_str));
        assert!(
            !check(10, &bad_vis, &msg),
            "expected missing symbol ({label}) to be rejected"
        );

        let mut good_vis = vec![expected];
        good_vis.extend(tail.iter().map(String::as_str));
        assert!(
            check(10, &good_vis, &msg),
            "expected exact symbol ({label}) to be accepted"
        );
    }
}

#[test]
fn issue_540_review_handles_fullwidth_space_and_tab_widths_and_wrap_boundary() {
    let holds = super::agy::AGY.holds;
    let check = |cols: usize, hidden: usize, rows: &[&str], msg: &str| -> bool {
        let screen = agy_overflow_screen(cols, hidden, rows);
        let snap = snapshot_from_vt(cols as u16, 60, screen.as_bytes());
        holds(&snap, msg)
    };

    // 1. 39 fullwidth spaces = 78 terminal columns (char count 39 < width_lo 76).
    let fw_39 = format!("{}{}", "\u{3000}".repeat(39), "tail content");
    assert!(
        check(80, 1, &["tail content"], &fw_39),
        "expected 39 fullwidth spaces (78 cols) to satisfy hidden=1 at 80 cols"
    );
    assert!(!check(80, 3, &["tail content"], &fw_39));

    // 37 fullwidth spaces = 74 columns < width_lo 76 -> cannot fill a hidden line.
    let fw_37 = format!("{}{}", "\u{3000}".repeat(37), "tail content");
    assert!(!check(80, 1, &["tail content"], &fw_37));

    // 2. 10 tabs = up to 80 terminal columns (char count 10 < width_lo 76).
    let tabs_10 = format!("{}{}", "\t".repeat(10), "tail content");
    assert!(
        check(80, 1, &["tail content"], &tabs_10),
        "expected 10 tabs (80 cols) to satisfy hidden=1 at 80 cols"
    );

    // 9 tabs = up to 72 columns < width_lo 76 -> cannot fill a hidden line.
    let tabs_9 = format!("{}{}", "\t".repeat(9), "tail content");
    assert!(!check(80, 1, &["tail content"], &tabs_9));

    // 3. Fullwidth space right at a soft-wrap boundary (trimmed by `input_box::typed()`).
    let hidden_lines: Vec<String> = (1..=10).map(|n| format!("h{n}")).collect();
    let row1 = "a".repeat(76);
    let row2 = "b".repeat(10);
    let wrapped_fw = format!("{}\n{row1}\u{3000}{row2}", hidden_lines.join("\n"));
    assert!(
        check(80, 10, &[row1.as_str(), row2.as_str()], &wrapped_fw),
        "expected fullwidth space trimmed at soft-wrap boundary to be accepted"
    );

    // Internal fullwidth space replaced by ASCII space must still be rejected.
    let internal_fw = format!("{}\n甲\u{3000}乙", hidden_lines.join("\n"));
    assert!(!check(80, 10, &["甲 乙"], &internal_fw));
}

#[test]
fn issue_540_recheck_accepts_cjk_space_and_tab_wrap_at_76_cols() {
    let holds = super::agy::AGY.holds;
    let check = |cols: usize, hidden: usize, rows: &[&str], msg: &str| -> bool {
        let screen = agy_overflow_screen(cols, hidden, rows);
        let snap = snapshot_from_vt(cols as u16, 60, screen.as_bytes());
        holds(&snap, msg)
    };

    // Exact case from recheck report:
    //   80-col terminal, actual wrap width 76.
    //   Hidden prefix: `甲×34` (68) + ' ' (1) + `乙×4` (8) + '\t' + `丙×34` (68).
    //     Line 1: `甲×34` (68) + ' ' (1) + `乙×3` (6) = 75 cols.
    //     Line 2: `乙` (2) + '\t' (advances 2 -> 8) + `丙×34` (68) = 76 cols.
    //   Next visible char: `丁` (2 cols) -> wraps to line 3.
    let hidden_prefix = format!("{}{}{}{}", "甲".repeat(34), " ", "乙".repeat(4), "\t");
    let hidden_prefix = format!("{hidden_prefix}{}", "丙".repeat(34));
    let tail: Vec<String> = (1..=10).map(|n| format!("後續第 {n} 行")).collect();
    let msg = format!("{hidden_prefix}丁戊己\n{}", tail.join("\n"));
    let mut vis = vec!["丁戊己"];
    vis.extend(tail.iter().map(String::as_str));
    assert!(
        check(80, 2, &vis, &msg),
        "expected mixed CJK/space/tab 2-line hidden prefix (75 + 76 cols) to be accepted"
    );
}

#[test]
fn agy_deleted_text_and_up_down_history_behave_by_the_box() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.user_key(b"draft");
    for _ in 0..5 {
        tab.user_key(b"\x7f");
    }
    assert!(tab.agy.text.is_empty());
    assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
    assert_eq!(tab.agy.sent, ["hi"]);

    let mut agy = FakeAgy::default();
    agy.history = vec!["previous prompt".into()];
    let mut tab = AgyTab::new(agy);
    tab.user_key(b"\x1b[A");
    assert_eq!(tab.agy.text, "previous prompt");
    held_back(&mut tab, Why::DraftThere);
    tab.user_key(b"\x1b[B");
    assert!(tab.agy.text.is_empty());
    assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
    assert_eq!(tab.agy.sent, ["hi"]);
}

/// Stand-in survey screen is made up because the real screen is not recorded (#477, #560).
#[test]
fn agy_survey_dismissed_by_digit_waits_10s_then_sends_once() {
    for digit in [b"0".as_slice(), b"1", b"2"] {
        let mut agy = FakeAgy::default();
        agy.survey = true;
        let mut tab = AgyTab::new(agy);
        // While survey is open: nothing is typed.
        held_back(&mut tab, Why::NoBox);
        // Dismiss survey with one key that never enters the box.
        tab.user_key(digit);
        assert!(!tab.agy.survey);
        assert!(tab.agy.text.is_empty());
        // Within 10 s: refused as NotDrawn, nothing typed.
        held_back(&mut tab, Why::NotDrawn);
        tab.time += Duration::from_secs(1);
        held_back(&mut tab, Why::NotDrawn);
        // After 10 s: sends once without Enter or Ctrl+C by the user.
        tab.time += Duration::from_secs(9);
        assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
        assert_eq!(tab.agy.sent, ["hi"]);
    }
}

#[test]
fn agy_keys_in_time_and_late_letter_between_look_and_paste() {
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.user_key_not_drawn(b"a");
    held_back(&mut tab, Why::NotDrawn);
    tab.time += Duration::from_secs(1);
    held_back(&mut tab, Why::NotDrawn);
    tab.time += Duration::from_secs(9);
    assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
    assert_eq!(tab.agy.sent, ["hi"]);

    // Letter arriving between look and paste triggers TypedBehind and no Enter.
    let mut tab = AgyTab::new(FakeAgy::default());
    tab.other_after = Some(1);
    assert_eq!(tab.send("hi"), not(Why::TypedBehind));
    assert_eq!(tab.writes.len(), 1);
    assert!(tab.agy.sent.is_empty());
}

struct StubProc {
    start_ns: Option<u64>,
    pgid: Option<u32>,
    front_job: Option<u32>,
}

impl crate::turn_over::ProcEnv for StubProc {
    fn shell_pid(&self) -> Option<u32> {
        Some(10)
    }
    fn is_descendant(&self, _: u32, _: u32) -> bool {
        true
    }
    fn process_start_ns(&self, _: u32) -> Option<u64> {
        self.start_ns
    }
    fn process_pgid(&self, pid: u32) -> Option<u32> {
        if pid == 10 {
            Some(10)
        } else {
            self.pgid
        }
    }
    fn front_job(&self, _: u32) -> Option<u32> {
        self.front_job
    }
    fn is_inner(&self, _: u32, _: u32) -> Option<bool> {
        Some(false)
    }
    fn claude_session_status(&self, _: u32) -> Option<String> {
        None
    }
}

#[test]
fn unreadable_front_process_retries_as_slow_not_ended_for_agy() {
    let dummy_confirmed = crate::turn_over::Confirmed {
        over: crate::turn_over::OverSign {
            t: 1,
            pid: 100,
            agent: "agy".to_owned(),
            kinds: vec!["task".to_owned()],
        },
        start_ns: 1_000,
        second: crate::turn_over::SecondSign::AgyFooter(vec![("task".to_owned(), 1)]),
    };
    for is_bg in [false, true] {
        let mut tab = AgyTab::new(FakeAgy::default());
        tab.front = Some(agent::Front::Unknown);
        let handover = if is_bg {
            let h = Handover::new_background(
                1,
                Program::Agy,
                dummy_confirmed.clone(),
                None,
                None,
                Some(10),
                crate::turn_over::TurnMarks::new(),
            );
            Arc::new(
                Arc::try_unwrap(h)
                    .ok()
                    .unwrap()
                    .with_proc_env(Arc::new(StubProc {
                        start_ns: Some(1_000),
                        pgid: Some(100),
                        front_job: Some(100),
                    })),
            )
        } else {
            Handover::new_normal(crate::turn_over::TurnMarks::new())
        };
        let message = Message {
            whom: For::Agent(Program::Agy),
            guard: TurnGuard::from_handover(handover),
            ..tab.message("hello")
        };
        let answer = try_now(&mut tab, &message);
        assert_eq!(
            answer,
            not(Why::Slow),
            "is_bg={is_bg}: unreadable foreground process must retry as Why::Slow, not fail as Why::Ended; got {answer:?}"
        );
        assert!(tab.writes.is_empty());
        assert!(!crate::msg_queue::is_unclear_delivery(answer));
    }
}

#[test]
fn replaced_agy_process_with_new_pid_or_start_time_gets_zero_bytes() {
    let confirmed = crate::turn_over::Confirmed {
        over: crate::turn_over::OverSign {
            t: 1,
            pid: 100,
            agent: "agy".to_owned(),
            kinds: vec!["task".to_owned()],
        },
        start_ns: 1_000,
        second: crate::turn_over::SecondSign::AgyFooter(vec![("task".to_owned(), 1)]),
    };
    for (label, stub) in [
        (
            "unreadable start_ns",
            StubProc {
                start_ns: None,
                pgid: Some(100),
                front_job: Some(100),
            },
        ),
        (
            "different foreground job",
            StubProc {
                start_ns: Some(1_000),
                pgid: Some(100),
                front_job: Some(200),
            },
        ),
        (
            "reused pid with new start time",
            StubProc {
                start_ns: Some(2_000),
                pgid: Some(100),
                front_job: Some(100),
            },
        ),
    ] {
        let env = Arc::new(stub);
        for state_tag in ["idle", "done", "working"] {
            let mut agy = FakeAgy::default();
            agy.working = state_tag == "working";
            let mut tab = AgyTab::new(agy);
            tab.front = Some(agent::Front::Agent(Program::Agy));
            if state_tag == "done" {
                let s = tab.agy.screen().replace("state=idle", "state=done");
                tab.screen = Some(s);
            }
            let h = Handover::new_background(
                1,
                Program::Agy,
                confirmed.clone(),
                None,
                None,
                Some(10),
                crate::turn_over::TurnMarks::new(),
            );
            let handover = Arc::new(Arc::try_unwrap(h).ok().unwrap().with_proc_env(
                Arc::clone(&env) as Arc<dyn crate::turn_over::ProcEnv + Send + Sync>,
            ));
            let message = Message {
                whom: For::Agent(Program::Agy),
                guard: TurnGuard::from_handover(handover),
                ..tab.message("for agy A only")
            };
            assert_eq!(
                try_now(&mut tab, &message),
                not(Why::Working),
                "{label} ({state_tag}): must wait with Why::Working"
            );
            assert!(
                tab.writes.is_empty(),
                "{label} ({state_tag}): zero bytes written"
            );
        }
    }
}

#[test]
fn agy_handover_stamps_enter_before_stop_and_allows_second_message() {
    struct StopDuringAgyEnter {
        inner: AgyTab,
        marks: crate::turn_over::TurnMarks,
        stop_ns: u64,
        enter_seen_ns: u64,
    }
    impl Tab for StopDuringAgyEnter {
        fn look(&mut self) -> io::Result<Now> {
            self.inner.look()
        }
        fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
            if bytes == ENTER {
                std::thread::sleep(Duration::from_millis(2));
                self.stop_ns = crate::turn_over::now_ns();
                self.enter_seen_ns = self.marks.last_enter_ns();
            }
            self.inner.write(bytes)
        }
        fn pause(&mut self, pause: Duration) -> io::Result<()> {
            self.inner.pause(pause)
        }
        fn now(&self) -> Instant {
            self.inner.now()
        }
        fn half_written(&self) -> bool {
            self.inner.half_written()
        }
        fn last_keys(&self) -> LastKeys {
            self.inner.last_keys()
        }
        fn keys_are_drawn(&mut self) {
            self.inner.keys_are_drawn();
        }
        fn at_prompt(&mut self) -> bool {
            self.inner.at_prompt()
        }
        fn to_bottom(&mut self) {
            self.inner.to_bottom();
        }
        fn front_job(&mut self) -> Option<u32> {
            self.inner.front_job()
        }
        fn front(&mut self) -> agent::Front {
            self.inner.front()
        }
    }

    let marks = crate::turn_over::TurnMarks::new();
    let handover1 = Handover::new_normal(marks.clone());
    let mut tab = StopDuringAgyEnter {
        inner: AgyTab::new(FakeAgy::default()),
        marks: marks.clone(),
        stop_ns: 0,
        enter_seen_ns: 0,
    };
    tab.inner.front = Some(agent::Front::Agent(Program::Agy));
    let m1 = Message {
        whom: For::Agent(Program::Agy),
        guard: TurnGuard::from_handover(Arc::clone(&handover1)),
        ..tab.inner.message("first")
    };
    assert_eq!(try_now(&mut tab, &m1), Answer::Sent(Draft::None));
    let enter_ns = handover1.enter_sent_ns();
    assert!(enter_ns > 0);
    assert!(enter_ns < tab.stop_ns);
    assert_eq!(tab.enter_seen_ns, enter_ns);

    // Second message after the Stop (turn ended) succeeds.
    tab.inner.agy.sent.clear();
    tab.inner.agy.working = false;
    let handover2 = Handover::new_normal(marks);
    let m2 = Message {
        whom: For::Agent(Program::Agy),
        guard: TurnGuard::from_handover(handover2),
        ..tab.inner.message("second")
    };
    assert_eq!(try_now(&mut tab, &m2), Answer::Sent(Draft::None));
    assert_eq!(tab.inner.agy.sent, ["second"]);
}
