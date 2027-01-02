//! Messages into the box of `codex` (#442), against a stand-in that behaves as
//! measured (docs/codex.md). The rules are in `docs/message-and-draft.md`.

use super::agent::{Agent, AGENTS};
use super::*;
use crate::terminal::{program_status_from_vt, snapshot_from_vt};
use std::sync::Arc;

use super::fake_codex::FakeCodex;

struct CodexTab {
    codex: FakeCodex,
    agents: &'static [Agent],
    typed: u64,
    half: bool,
    last_keys: LastKeys,
    time: Instant,
    writes: Vec<Vec<u8>>,
    /// Instead of the stand-in: a program that draws this.
    screen: Option<String>,
    /// No bracketed paste mode.
    no_paste: bool,
    /// Somebody else types after this many writes.
    other_after: Option<usize>,
    /// Delay applying user keys to `codex` (simulates a key not drawn yet).
    pending_key: Option<Vec<u8>>,
    /// The program in front of the terminal is `codex`.
    in_front: bool,
    /// Its `rustermd` does not say which job sent a report.
    old_rustermd: bool,
    /// The agent in front is below a `node`.
    wrapped: bool,
    /// The job in front: 0 is the one that the stand-in reports from.
    job: u32,
    /// Optional explicit foreground classification override.
    front: Option<agent::Front>,
}

impl CodexTab {
    fn new(codex: FakeCodex) -> Self {
        Self {
            codex,
            agents: AGENTS,
            typed: 0,
            half: false,
            last_keys: LastKeys::default(),
            time: Instant::now(),
            writes: Vec::new(),
            screen: None,
            no_paste: false,
            other_after: None,
            pending_key: None,
            in_front: false,
            old_rustermd: false,
            wrapped: false,
            job: 0,
            front: None,
        }
    }

    fn user_key(&mut self, bytes: &[u8]) {
        self.half = half_written_after(self.half, bytes);
        self.last_keys.note(bytes, self.time);
        self.typed += 1;
        self.codex.key(bytes);
    }

    fn user_key_not_drawn(&mut self, bytes: &[u8]) {
        self.half = half_written_after(self.half, bytes);
        self.last_keys.note(bytes, self.time);
        self.typed += 1;
        self.pending_key = Some(bytes.to_vec());
    }

    fn send(&mut self, text: &str) -> Answer {
        let message = Message {
            text: text.into(),
            paste: false,
            call: Call::default(),
            came: self.time,
            whom: For::Anyone,
            met: Met::default(),
            guard: TurnGuard::default(),
        };
        try_now(self, &message)
    }
}

impl Tab for CodexTab {
    fn wrapped(&mut self) -> bool {
        self.wrapped
    }

    fn front_job(&mut self) -> Option<u32> {
        Some(self.job)
    }

    fn look(&mut self) -> io::Result<Now> {
        let mut screen = self.screen.clone().unwrap_or_else(|| self.codex.screen());
        if self.no_paste {
            screen.push_str("\x1b[?2004l");
        }
        let columns = self.codex.columns as u16;
        let mut status = program_status_from_vt(screen.as_bytes());
        if let Some(status) = status.as_mut().filter(|_| self.old_rustermd) {
            status.job = None;
        }
        Ok(Now {
            screen: Arc::new(snapshot_from_vt(columns, 40, screen.as_bytes())),
            exit: None,
            status,
            typed: self.typed,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.writes.push(bytes.to_vec());
        self.typed += 1;
        self.last_keys.note(bytes, self.time);
        self.codex.key(bytes);
        if self.other_after == Some(self.writes.len()) {
            self.typed += 1;
            if let Some(pending) = self.pending_key.take() {
                self.codex.key(&pending);
            }
        }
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

    fn last_keys(&self) -> LastKeys {
        self.last_keys.clone()
    }

    fn keys_are_drawn(&mut self) {
        self.last_keys.are_drawn();
    }

    fn at_prompt(&mut self) -> bool {
        false
    }

    fn to_bottom(&mut self) {}

    fn agents(&self) -> &'static [Agent] {
        self.agents
    }

    fn in_front(&mut self) -> Option<&'static Agent> {
        let codex = |agent: &&Agent| agent.program == Program::Codex;
        self.agents.iter().find(codex).filter(|_| self.in_front)
    }
    fn front(&mut self) -> agent::Front {
        if let Some(front) = self.front {
            front
        } else if self.in_front {
            agent::Front::Agent(Program::Codex)
        } else {
            agent::Front::Other
        }
    }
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

#[test]
fn a_message_is_pasted_and_entered_once() {
    let mut tab = CodexTab::new(FakeCodex::default());
    assert_eq!(tab.send("one\ntwo"), Answer::Sent(Draft::None));
    assert_eq!(tab.codex.sent, ["one\ntwo"]);
    // With the blank that closes a menu, which `codex` does not send.
    assert_eq!(tab.writes, [&b"\x1b[200~one\rtwo \x1b[201~"[..], b"\r"]);
}

#[test]
fn a_message_that_ends_in_a_backslash_is_sent_as_it_is() {
    let mut tab = CodexTab::new(FakeCodex::default());
    assert_eq!(tab.send("C:\\"), Answer::Sent(Draft::None));
    assert_eq!(tab.codex.sent, ["C:\\"]);
}

#[test]
fn agent_background_guard_rechecks_after_rests_before_first_byte() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_in = Arc::clone(&calls);
    let message = Message {
        text: "hello".into(),
        paste: false,
        call: Call::default(),
        came: Instant::now(),
        whom: For::Anyone,
        met: Met::default(),
        guard: TurnGuard {
            empty_only: true,
            before_send: Some(Arc::new(move |_| {
                calls_in.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                Some(Why::Working)
            })),
            handover: None,
        },
    };
    let mut tab = CodexTab::new(FakeCodex::default());
    assert_eq!(try_now(&mut tab, &message), not(Why::Working));
    assert!(
        calls.load(std::sync::atomic::Ordering::Acquire) >= 1,
        "before_send must run after rests() and before the first byte"
    );
    assert!(
        tab.writes.is_empty(),
        "must write nothing when guard refuses"
    );
    assert!(tab.codex.sent.is_empty());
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
    assert_eq!(tab.codex.text.trim(), "hi");
}

#[test]
fn a_text_of_the_user_is_never_sent_or_joined() {
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.codex.key(b"mine");
    assert_eq!(tab.send("hi"), not(Why::DraftThere));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
    // The old half-written mark alone no longer stops Codex when the box is empty.
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.half = true;
    assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
    assert_eq!(tab.codex.sent, ["hi"]);
    // Rule 4 still holds for a key typed right before the message that is not drawn yet.
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.user_key_not_drawn(b"m");
    assert_eq!(tab.send("hi"), not(Why::NotDrawn));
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
    tab.screen = Some("\x1b[?2004h\x1b]7501;app=antigravity:state=done\x07Trust?".into());
    tab.in_front = true;
    assert_eq!(tab.send("hi"), not(Why::NotReported(Program::Codex)));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
}

/// A `rustermd` of an earlier version does not say which job sent a result. For
/// `codex` it does not count, and the sender hears what helps. For `agy` it
/// does (`deliver_agy_tests.rs`).
#[test]
fn a_result_without_its_job_does_not_count() {
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.screen = Some("\x1b[?2004h\x1b]7501;app=codex:state=done\x07Trust?".into());
    tab.in_front = true;
    tab.old_rustermd = true;
    let answer = tab.send("hi");
    assert_eq!(answer, not(Why::UnknownJob));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
    let (reason, _) = answer.not_sent().expect("why");
    assert!(reason.contains("cannot tell"), "{reason}");
    assert!(reason.contains("press Enter in the tab once"), "{reason}");
}

/// A tab with a `node` in front that has a `codex` below it, and `report`.
fn below_node(report: &str) -> CodexTab {
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.screen = Some(format!("\x1b[?2004h\x1b]7501;{report}\x07> "));
    tab.in_front = true;
    tab.wrapped = true;
    tab
}

/// Claude Code from npm is a `node`, and can have `codex mcp-server` below it.
#[test]
fn a_node_that_reports_itself_is_not_the_codex_below_it() {
    let mut tab = below_node("app=other-agent:state=idle");
    assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));

    // An older `rustermd` says no job, and the name of the report is all.
    let mut tab = below_node("app=claude-code:state=idle");
    tab.old_rustermd = true;
    assert_eq!(tab.send("hi"), not(Why::NoBox));
}

#[test]
fn a_report_of_an_earlier_job_does_not_name_the_node_in_front() {
    let mut tab = below_node("app=other-agent:state=done");
    tab.job = 7;
    assert_eq!(tab.send("hi"), not(Why::NotReported(Program::Codex)));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
}

/// The name of the program itself tells, whatever it reports.
#[test]
fn a_codex_in_front_is_codex_also_with_another_report() {
    let mut tab = below_node("app=other-agent:state=idle");
    tab.wrapped = false;
    assert_eq!(tab.send("hi"), not(Why::NotReported(Program::Codex)));
}

#[test]
fn a_command_with_more_lines_is_refused() {
    for text in ["/status\nand more", "/zzz\r\nmore"] {
        let mut tab = CodexTab::new(FakeCodex::default());
        let answer = tab.send(text);
        assert_eq!(answer, not(Why::CommandLines), "{text:?}");
        assert!(tab.writes.is_empty(), "{:?}", tab.writes);
        let (reason, _) = answer.not_sent().expect("why");
        assert!(reason.contains("lines"), "{reason}");
    }
    // A new line at the end is no other line, and behind a blank it is a text.
    for text in ["/status\n", " /status\nand more"] {
        let mut tab = CodexTab::new(FakeCodex::default());
        assert_eq!(tab.send(text), Answer::Sent(Draft::None), "{text:?}");
    }
}

fn not_entered(tab: &CodexTab) {
    let enters = tab.writes.iter().filter(|w| *w == ENTER).count();
    assert_eq!(enters, 0, "{:?}", tab.writes);
    assert!(tab.codex.sent.is_empty() && tab.codex.ran.is_empty());
}

fn reason(answer: Answer) -> String {
    answer.not_sent().expect("not sent").0
}

/// The shell mode of `codex` runs a command without asking.
#[test]
fn a_message_is_never_a_command_of_the_shell() {
    let long = format!("!touch {}", "x".repeat(1200));
    for text in [
        "!touch x",
        "! touch x",
        "!touch x\nand more",
        &long,
        "\x1b!touch x",
        "\n!touch x",
    ] {
        let mut tab = CodexTab::new(FakeCodex::default());
        assert_eq!(tab.send(text), Answer::Sent(Draft::None), "{text:?}");
        assert!(tab.codex.ran.is_empty(), "{:?}", tab.codex.ran);
        let want = text.replace('\x1b', "");
        assert_eq!(tab.codex.sent, [want.trim()], "{text:?}");
    }
}

#[test]
fn a_box_of_the_user_in_shell_mode_gets_nothing() {
    for command in ["", "env"] {
        let mut tab = CodexTab::new(FakeCodex::default());
        tab.codex.key(b"!");
        tab.codex.key(command.as_bytes());
        let answer = tab.send("hi");
        let why = if command.is_empty() {
            Why::ShellMode
        } else {
            Why::DraftThere
        };
        assert_eq!(answer, not(why));
        assert!(tab.writes.is_empty(), "{:?}", tab.writes);
    }
}

#[test]
fn no_enter_when_the_box_is_in_shell_mode_after_the_paste() {
    let mut tab = CodexTab::new(FakeCodex {
        shell_after_paste: true,
        ..FakeCodex::default()
    });
    let answer = tab.send("hi");
    let why = reason(answer);
    assert!(why.contains("shell mode"), "{why}");
    not_entered(&tab);
}

/// An Enter at the menu of `@` or `$` completes a name and sends nothing.
#[test]
fn a_last_word_that_opens_a_menu_is_sent() {
    for text in ["see @file", "use $skill", "see\n@file", "@file"] {
        let mut tab = CodexTab::new(FakeCodex::default());
        assert_eq!(tab.send(text), Answer::Sent(Draft::None), "{text:?}");
        assert_eq!(tab.codex.sent, [text]);
    }
}

#[test]
fn no_enter_while_a_menu_is_open() {
    let mut tab = CodexTab::new(FakeCodex {
        menu_stays: true,
        ..FakeCodex::default()
    });
    let why = reason(tab.send("hi"));
    assert!(why.contains("menu"), "{why}");
    not_entered(&tab);
}

/// More than 1000 letters are shown as `[Pasted Content N chars]`.
#[test]
fn a_long_message_is_known_by_its_mark() {
    for text in [
        "y".repeat(999),
        "y".repeat(1500),
        "中".repeat(1100),
        "a line\n".repeat(200),
    ] {
        for columns in [100, 20] {
            let mut tab = CodexTab::new(FakeCodex {
                columns,
                height: 30,
                ..FakeCodex::default()
            });
            if columns == 20 && text.chars().count() < 1000 {
                continue;
            }
            let answer = tab.send(&text);
            let chars = text.chars().count();
            assert_eq!(
                answer,
                Answer::Sent(Draft::None),
                "{columns} {chars} {}",
                tab.codex.screen()
            );
            assert_eq!(tab.codex.sent, [text.trim()]);
        }
    }
    let mut tab = CodexTab::new(FakeCodex {
        miscounts: 1,
        ..FakeCodex::default()
    });
    assert_eq!(tab.send(&"y".repeat(1500)), not(Why::NotShown));
    not_entered(&tab);
}

#[test]
fn of_a_message_taller_than_the_box_the_end_is_compared() {
    let text: String = (0..60).map(|n| format!("row {n}\n")).collect();
    let mut tab = CodexTab::new(FakeCodex::default());
    assert_eq!(tab.send(&text), Answer::Sent(Draft::None));
    assert_eq!(tab.codex.sent, [text.trim()]);
}

#[test]
fn the_box_is_read_without_colours_too() {
    let mut tab = CodexTab::new(FakeCodex {
        no_colors: true,
        ..FakeCodex::default()
    });
    assert_eq!(tab.send("one\n\nthree"), Answer::Sent(Draft::None));
    tab.codex.key(b"mine");
    assert_eq!(tab.send("hi"), not(Why::DraftThere));
    assert_eq!(tab.codex.text, "mine");
}

/// The placeholder is dim, a text is not, also with the cursor at its start.
#[test]
fn a_text_behind_the_cursor_is_a_draft() {
    for (text, no_colors) in [
        ("mine", false),
        ("\nmine", false),
        ("\n\nmine", true),
        ("Ask Codex to do anything", false),
    ] {
        let mut tab = CodexTab::new(FakeCodex {
            text: text.into(),
            at_start: true,
            no_colors,
            ..FakeCodex::default()
        });
        assert_eq!(tab.send("hi"), not(Why::DraftThere), "{text:?}");
        assert!(tab.writes.is_empty(), "{:?}", tab.writes);
    }
}

/// The status page or the list of models: the cursor is hidden.
#[test]
fn a_page_over_the_box_gets_nothing() {
    let mut tab = CodexTab::new(FakeCodex {
        page: true,
        ..FakeCodex::default()
    });
    assert_eq!(tab.send("hi"), not(Why::NoBox));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
}

#[test]
fn a_message_for_codex_reuses_the_shared_agent_target_rule() {
    let mut tab = CodexTab::new(FakeCodex::default());
    let message = Message {
        text: "hi".into(),
        paste: false,
        call: Call::default(),
        came: tab.time,
        whom: For::Agent(Program::Codex),
        met: Met::default(),
        guard: TurnGuard::default(),
    };
    assert_eq!(try_now(&mut tab, &message), Answer::Sent(Draft::None));
    assert_eq!(tab.codex.sent, ["hi"]);

    let mut tab = CodexTab::new(FakeCodex::default());
    let message = Message {
        text: "hi".into(),
        paste: false,
        call: Call::default(),
        came: tab.time,
        whom: For::Agent(Program::Agy),
        met: Met::default(),
        guard: TurnGuard::default(),
    };
    assert_eq!(try_now(&mut tab, &message), not(Why::Ended));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);

    let mut tab = CodexTab::new(FakeCodex::default());
    let until = tab.now() + Duration::from_secs(1);
    assert_eq!(
        outlived(&mut tab, For::Agent(Program::Codex), true, until),
        Ok(())
    );
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.job = 77;
    let until = tab.now() + Duration::from_secs(1);
    assert_eq!(
        outlived(&mut tab, For::Agent(Program::Codex), false, until),
        Err(Why::Ended)
    );
}

#[test]
fn codex_front_rules_refuse_shell_unknown_and_wrong_agent_but_allow_other() {
    for front in [
        agent::Front::Shell,
        agent::Front::Unknown,
        agent::Front::Agent(Program::Agy),
    ] {
        let mut tab = CodexTab::new(FakeCodex::default());
        tab.front = Some(front);
        let message = Message {
            text: "hi".into(),
            paste: false,
            call: Call::default(),
            came: tab.time,
            whom: For::Agent(Program::Codex),
            met: Met::default(),
            guard: TurnGuard::default(),
        };
        let expected_why = if matches!(front, agent::Front::Unknown) {
            Why::Slow
        } else {
            Why::Ended
        };
        assert_eq!(try_now(&mut tab, &message), not(expected_why), "{front:?}");
        assert!(tab.writes.is_empty(), "{front:?}: {:?}", tab.writes);
    }

    // Unrecognized non-shell foreground process sends when report, job, and box are valid.
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.front = Some(agent::Front::Other);
    let message = Message {
        text: "hi".into(),
        paste: false,
        call: Call::default(),
        came: tab.time,
        whom: For::Agent(Program::Codex),
        met: Met::default(),
        guard: TurnGuard::default(),
    };
    assert_eq!(try_now(&mut tab, &message), Answer::Sent(Draft::None));
    assert_eq!(tab.codex.sent, ["hi"]);

    // Without `status.job` (old `rustermd`), held texts (`For::Agent`) are
    // refused under `Front::Other`, while normal messages (`For::Anyone`) keep
    // `main`'s behavior and still send when the report and box are valid.
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.old_rustermd = true;
    tab.front = Some(agent::Front::Other);
    let message = Message {
        text: "hi".into(),
        paste: false,
        call: Call::default(),
        came: tab.time,
        whom: For::Agent(Program::Codex),
        met: Met::default(),
        guard: TurnGuard::default(),
    };
    assert_eq!(try_now(&mut tab, &message), not(Why::Ended));
    assert!(tab.writes.is_empty());

    let mut tab = CodexTab::new(FakeCodex::default());
    tab.old_rustermd = true;
    tab.front = Some(agent::Front::Other);
    assert_eq!(tab.send("normal old rustermd"), Answer::Sent(Draft::None));
    assert_eq!(tab.codex.sent, ["normal old rustermd"]);

    // Recognized Codex in front succeeds with and without `status.job`.
    for old_rustermd in [false, true] {
        let mut tab = CodexTab::new(FakeCodex::default());
        tab.in_front = true;
        tab.old_rustermd = old_rustermd;
        let message = Message {
            text: "hi".into(),
            paste: false,
            call: Call::default(),
            came: tab.time,
            whom: For::Agent(Program::Codex),
            met: Met::default(),
            guard: TurnGuard::default(),
        };
        assert_eq!(
            try_now(&mut tab, &message),
            Answer::Sent(Draft::None),
            "old_rustermd={old_rustermd}"
        );
        assert_eq!(tab.codex.sent, ["hi"]);
    }

    // When the box cannot be read under an unrecognized non-shell, it waits (`Why::NoBox`).
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.front = Some(agent::Front::Other);
    tab.screen = Some("\x1b[?2004h\x1b]7501;app=codex:state=idle\x07> ".into());
    assert_eq!(tab.send("hi"), not(Why::NoBox));
    assert!(tab.writes.is_empty());
}

#[test]
fn codex_fullscreen_view_up_down_esc_then_empty_box_sends_once() {
    let mut tab = CodexTab::new(FakeCodex {
        page: true,
        ..FakeCodex::default()
    });
    tab.user_key(b"\x1b[A");
    tab.user_key(b"\x1b[B");
    assert_eq!(tab.send("hi"), not(Why::NoBox));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);

    tab.user_key(b"\x1b");
    assert!(!tab.codex.page);
    // Right after Esc (other key), waits up to 1 s inside `rests` and sends once.
    assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
    assert_eq!(tab.codex.sent, ["hi"]);
}

#[test]
fn codex_deleted_text_and_up_down_history_behave_by_the_box() {
    // Typed and deleted back to empty box.
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.user_key(b"draft");
    for _ in 0..5 {
        tab.user_key(b"\x7f");
    }
    assert!(tab.codex.text.is_empty());
    assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
    assert_eq!(tab.codex.sent, ["hi"]);

    // Up and Down back to empty box.
    let mut tab = CodexTab::new(FakeCodex {
        history: vec!["old prompt".into()],
        ..FakeCodex::default()
    });
    tab.user_key(b"\x1b[A");
    assert_eq!(tab.codex.text, "old prompt");
    assert_eq!(tab.send("hi"), not(Why::DraftThere));
    assert!(tab.writes.is_empty());
    tab.user_key(b"\x1b[B");
    assert!(tab.codex.text.is_empty());
    assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
    assert_eq!(tab.codex.sent, ["hi"]);

    // Command letters in a full-screen view, then Esc.
    let mut tab = CodexTab::new(FakeCodex {
        page: true,
        ..FakeCodex::default()
    });
    tab.user_key(b"j");
    tab.user_key(b"k");
    assert_eq!(tab.send("hi"), not(Why::NoBox));
    tab.user_key(b"\x1b");
    tab.time += Duration::from_secs(1);
    assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
    assert_eq!(tab.codex.sent, ["hi"]);
}

#[test]
fn codex_menu_refuses_before_paste_and_digit_key_waits_10s() {
    let mut tab = CodexTab::new(FakeCodex {
        menu_stays: true,
        menu_takes_digit: true,
        ..FakeCodex::default()
    });
    // While the menu is open, nothing is typed.
    assert_eq!(tab.send("hi"), not(Why::Menu));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);

    // Dismiss the menu with `0`, `1` or `2` (never enters the box).
    tab.user_key(b"1");
    assert!(!tab.codex.menu_stays);
    assert!(tab.codex.text.is_empty());
    // Within 10 s: refused as NotDrawn, nothing typed.
    assert_eq!(tab.send("hi"), not(Why::NotDrawn));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
    // Still refused at 1 s.
    tab.time += Duration::from_secs(1);
    assert_eq!(tab.send("hi"), not(Why::NotDrawn));
    assert!(tab.writes.is_empty(), "{:?}", tab.writes);
    // At 10 s: sends once without Enter or Ctrl+C by the user.
    tab.time += Duration::from_secs(9);
    assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
    assert_eq!(tab.codex.sent, ["hi"]);
}

#[test]
fn codex_keys_in_time_and_late_letter_between_look_and_paste() {
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.user_key_not_drawn(b"x");
    assert_eq!(tab.send("hi"), not(Why::NotDrawn));
    assert!(tab.writes.is_empty());
    tab.time += Duration::from_secs(1);
    assert_eq!(tab.send("hi"), not(Why::NotDrawn));
    assert!(tab.writes.is_empty());
    tab.time += Duration::from_secs(9);
    assert_eq!(tab.send("hi"), Answer::Sent(Draft::None));
    assert_eq!(tab.codex.sent, ["hi"]);

    // Letter arriving between look and paste triggers TypedBehind and no Enter.
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.other_after = Some(1);
    tab.pending_key = Some(b"z".to_vec());
    assert_eq!(tab.send("hi"), not(Why::TypedBehind));
    assert_eq!(tab.writes.len(), 1);
    not_entered(&tab);
}

#[test]
fn codex_no_bracketed_paste_refuses_with_no_box() {
    let mut tab = CodexTab::new(FakeCodex::default());
    tab.no_paste = true;
    assert_eq!(tab.send("hi"), not(Why::NoBox));
    assert!(tab.writes.is_empty());
}
