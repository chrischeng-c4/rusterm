//! Data-table tests for the delivery state machine (`Stage`:
//! `Untouched -> Prepared -> InBox -> Entered`), recipient identity rules, and
//! exhaustive `Why` placement (#560 part 2a).

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::caller::Outcome;
use crate::control::Call;
use crate::deliver::fake_agy::FakeAgy;
use crate::deliver::fake_claude::FakeClaude;
use crate::deliver::fake_codex::FakeCodex;
use crate::deliver::{
    agent, final_look, on_its_way, recipient_for, try_now, Answer, Course, Draft, For, Handover,
    LastLook, Message, Met, ProcCheck, ProcIdentity, Recipient, Stage, Tab, TabContext, TurnGuard,
    Why, ENTER,
};
use crate::msg_queue::{is_retryable_delivery, is_unclear_delivery};
use crate::terminal::{program_status_from_vt, snapshot_from_vt, ExitStatus};
use crate::transport::Now;
use crate::Program;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueueNext {
    Wait,
    Fail,
    Hold,
    Delivered,
}

fn queue_next(answer: Answer) -> QueueNext {
    match answer {
        Answer::Sent(_) => QueueNext::Delivered,
        Answer::Not { .. } if is_unclear_delivery(answer) => QueueNext::Hold,
        Answer::Not { .. } if is_retryable_delivery(answer) => QueueNext::Wait,
        Answer::Not { .. } => QueueNext::Fail,
    }
}

fn make_msg(whom: For, text: &str, guard: TurnGuard) -> Message {
    Message {
        text: text.to_owned(),
        paste: false,
        call: Call::default(),
        came: Instant::now(),
        whom,
        met: Met::default(),
        guard,
    }
}

type LookHook = Box<dyn FnMut(&mut ScriptedTab, usize) -> Option<io::Result<()>>>;
type BeforeWriteHook = Box<dyn FnMut(&mut ScriptedTab, usize, &[u8]) -> Option<io::Error>>;
type AfterWriteHook = Box<dyn FnMut(&mut ScriptedTab, usize, &[u8])>;

/// Deterministic scripted `Tab` that brings each event at a named point (never
/// after a waiting time) and tracks both bytes written and recipient checks.
struct ScriptedTab {
    program: Program,
    claude: FakeClaude,
    agy: FakeAgy,
    codex: FakeCodex,
    codex_working: bool,
    time: Instant,
    typed: u64,
    looks: usize,
    writes: Vec<Vec<u8>>,
    /// Fired at `look` number N.
    on_look: Option<LookHook>,
    /// Fired before write number N (1-indexed).
    before_write: Option<BeforeWriteHook>,
    /// Fired after write number N (1-indexed).
    after_write: Option<AfterWriteHook>,
    /// Override raw screen text (e.g. for shell or custom state).
    raw_screen: Option<String>,
    /// Override `exit`.
    exit: Option<ExitStatus>,
    /// Override `at_prompt`.
    prompt: bool,
    /// Override `front()`.
    front: Option<agent::Front>,
    /// Override `front_job()`.
    job: Option<u32>,
    /// Initial foreground/shell process identity.
    proc: Option<ProcIdentity>,
    /// Outcome returned by `check_proc` / `check_shell_proc`.
    proc_check: ProcCheck,
    /// If set, switch `proc_check` to this value on check #N (1-indexed).
    proc_check_at: Option<(usize, ProcCheck)>,
    proc_checks: usize,
    /// Optional withdrawal flag toggled during pause/look.
    leave_on_look: Option<(usize, Arc<AtomicBool>)>,
    /// Keep user keys flag simulated by `InTurn` semantics.
    user_keys_kept: bool,
}

impl ScriptedTab {
    fn claude(claude: FakeClaude) -> Self {
        Self {
            program: Program::Claude,
            claude,
            agy: FakeAgy::default(),
            codex: FakeCodex::default(),
            codex_working: false,
            time: Instant::now(),
            typed: 1,
            looks: 0,
            writes: Vec::new(),
            on_look: None,
            before_write: None,
            after_write: None,
            raw_screen: None,
            exit: None,
            prompt: false,
            front: Some(agent::Front::Agent(Program::Claude)),
            job: Some(100),
            proc: Some(ProcIdentity {
                pid: 100,
                start_ns: 1_000,
            }),
            proc_check: ProcCheck::Same,
            proc_check_at: None,
            proc_checks: 0,
            leave_on_look: None,
            user_keys_kept: true,
        }
    }

    fn agy(agy: FakeAgy) -> Self {
        Self {
            program: Program::Agy,
            claude: FakeClaude::default(),
            agy,
            codex: FakeCodex::default(),
            codex_working: false,
            time: Instant::now(),
            typed: 1,
            looks: 0,
            writes: Vec::new(),
            on_look: None,
            before_write: None,
            after_write: None,
            raw_screen: None,
            exit: None,
            prompt: false,
            front: Some(agent::Front::Agent(Program::Agy)),
            job: Some(100),
            proc: Some(ProcIdentity {
                pid: 100,
                start_ns: 1_000,
            }),
            proc_check: ProcCheck::Same,
            proc_check_at: None,
            proc_checks: 0,
            leave_on_look: None,
            user_keys_kept: true,
        }
    }

    fn codex(codex: FakeCodex) -> Self {
        Self {
            program: Program::Codex,
            claude: FakeClaude::default(),
            agy: FakeAgy::default(),
            codex,
            codex_working: false,
            time: Instant::now(),
            typed: 1,
            looks: 0,
            writes: Vec::new(),
            on_look: None,
            before_write: None,
            after_write: None,
            raw_screen: None,
            exit: None,
            prompt: false,
            front: Some(agent::Front::Agent(Program::Codex)),
            job: Some(100),
            proc: Some(ProcIdentity {
                pid: 100,
                start_ns: 1_000,
            }),
            proc_check: ProcCheck::Same,
            proc_check_at: None,
            proc_checks: 0,
            leave_on_look: None,
            user_keys_kept: true,
        }
    }

    fn shell() -> Self {
        Self {
            program: Program::Shell,
            claude: FakeClaude::default(),
            agy: FakeAgy::default(),
            codex: FakeCodex::default(),
            codex_working: false,
            time: Instant::now(),
            typed: 1,
            looks: 0,
            writes: Vec::new(),
            on_look: None,
            before_write: None,
            after_write: None,
            raw_screen: Some("$ ".to_owned()),
            exit: None,
            prompt: true,
            front: Some(agent::Front::Shell),
            job: Some(0),
            proc: Some(ProcIdentity {
                pid: 10,
                start_ns: 500,
            }),
            proc_check: ProcCheck::Same,
            proc_check_at: None,
            proc_checks: 0,
            leave_on_look: None,
            user_keys_kept: true,
        }
    }

    fn screen_string(&self) -> String {
        if let Some(raw) = &self.raw_screen {
            return raw.clone();
        }
        match self.program {
            Program::Claude => self.claude.screen(),
            Program::Agy => self.agy.screen(),
            Program::Codex if self.codex_working => {
                self.codex.screen().replace("state=idle", "state=working")
            }
            Program::Codex => self.codex.screen(),
            Program::Shell => "$ ".to_owned(),
        }
    }

    fn first_byte_count(&self, needle: &str) -> usize {
        self.writes
            .iter()
            .filter(|w| String::from_utf8_lossy(w).contains(needle))
            .count()
    }
}

impl Tab for ScriptedTab {
    fn look(&mut self) -> io::Result<Now> {
        self.looks += 1;
        let look_no = self.looks;
        if let Some((at, flag)) = &self.leave_on_look {
            if look_no == *at {
                flag.store(true, Ordering::SeqCst);
            }
        }
        if let Some(mut cb) = self.on_look.take() {
            let res = cb(self, look_no);
            self.on_look = Some(cb);
            if let Some(Err(err)) = res {
                return Err(err);
            }
        }
        let vt = self.screen_string();
        let (cols, rows) = match self.program {
            Program::Claude => (self.claude.columns as u16, self.claude.rows as u16),
            Program::Agy => (self.agy.columns as u16, 60),
            Program::Codex => (self.codex.columns as u16, 60),
            Program::Shell => (80, 24),
        };
        let screen = snapshot_from_vt(cols, rows, vt.as_bytes());
        let mut status = program_status_from_vt(vt.as_bytes());
        if let Some(status) = status.as_mut() {
            status.job = self.job;
        }
        Ok(Now {
            screen: Arc::new(screen),
            exit: self.exit,
            status,
            typed: self.typed,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let next_no = self.writes.len() + 1;
        if let Some(mut cb) = self.before_write.take() {
            let err = cb(self, next_no, bytes);
            self.before_write = Some(cb);
            if let Some(err) = err {
                if !matches!(err.kind(), io::ErrorKind::Interrupted) || err.get_ref().is_some() {
                    self.writes.push(bytes.to_vec());
                    self.user_keys_kept = false;
                }
                return Err(err);
            }
        }
        self.writes.push(bytes.to_vec());
        self.typed += 1;
        match self.program {
            Program::Claude => self.claude.key(bytes),
            Program::Agy => self.agy.key(bytes),
            Program::Codex => self.codex.key(bytes),
            Program::Shell => {}
        }
        if let Some(mut cb) = self.after_write.take() {
            cb(self, next_no, bytes);
            self.after_write = Some(cb);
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
        false
    }

    fn at_prompt(&mut self) -> bool {
        self.prompt
    }

    fn to_bottom(&mut self) {}

    fn front_job(&mut self) -> Option<u32> {
        self.job
    }

    fn front(&mut self) -> agent::Front {
        self.front.unwrap_or(agent::Front::Unknown)
    }

    fn recipient_proc(&mut self) -> Option<ProcIdentity> {
        self.proc
    }

    fn shell_proc(&mut self) -> Option<ProcIdentity> {
        self.proc
    }

    fn check_proc(&mut self, _expected: ProcIdentity) -> ProcCheck {
        self.proc_checks += 1;
        if let Some((at, next)) = self.proc_check_at {
            if self.proc_checks == at {
                return next;
            }
        }
        self.proc_check
    }

    fn check_shell_proc(&mut self, expected: ProcIdentity) -> ProcCheck {
        self.check_proc(expected)
    }
}

/// Table 1: every `(Stage, Why, stashed)` pair maps directly to queue action,
/// retryability, hold flag, and sender outcome.
#[test]
fn state_result_table_is_driven_by_stage() {
    let rows: &[(Stage, Why, bool, QueueNext, Outcome)] = &[
        // Untouched, transient reasons -> Wait, user keys kept.
        (
            Stage::Untouched,
            Why::Question,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::TwoDrafts,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::ShellMode,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::NoBox,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::HalfWritten,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::Menu,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::Typing,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::NotDrawn,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::Full,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::HasDraft,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::DraftThere,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::Slow,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::ScrolledUp,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::Working,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        // Untouched, final reasons -> Fail (never Hold), user keys kept.
        (
            Stage::Untouched,
            Why::NoText,
            false,
            QueueNext::Fail,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::CommandLines,
            false,
            QueueNext::Fail,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::Gone,
            false,
            QueueNext::Fail,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::NoAnswer,
            false,
            QueueNext::Fail,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::Ended,
            false,
            QueueNext::Fail,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::NotReported(Program::Codex),
            false,
            QueueNext::Fail,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::NotReported(Program::Agy),
            false,
            QueueNext::Fail,
            Outcome::NotDone,
        ),
        (
            Stage::Untouched,
            Why::UnknownJob,
            false,
            QueueNext::Fail,
            Outcome::NotDone,
        ),
        // Prepared, proven clean -> behaves as Untouched.
        (
            Stage::Prepared { clean: true },
            Why::Working,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        (
            Stage::Prepared { clean: true },
            Why::Question,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        (
            Stage::Prepared { clean: true },
            Why::Slow,
            false,
            QueueNext::Wait,
            Outcome::NotDone,
        ),
        // Prepared, NOT clean -> Fail then Hold, never retried.
        (
            Stage::Prepared { clean: false },
            Why::NoStash,
            true,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::Prepared { clean: false },
            Why::TakesNothing,
            false,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::Prepared { clean: false },
            Why::KeepsBlank,
            false,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::Prepared { clean: false },
            Why::LostFirst,
            false,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::Prepared { clean: false },
            Why::QuestionFirst,
            false,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::Prepared { clean: false },
            Why::OtherFirst,
            false,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::Prepared { clean: false },
            Why::OtherInput,
            true,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::Prepared { clean: false },
            Why::EndedBlank,
            false,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::Prepared { clean: false },
            Why::Slow,
            true,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::Prepared { clean: false },
            Why::NoAnswer,
            true,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::Prepared { clean: false },
            Why::Ended,
            true,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        // InBox -> Fail then Hold, NEVER typed again.
        (
            Stage::InBox,
            Why::NotShown,
            false,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::InBox,
            Why::NotRead,
            false,
            QueueNext::Hold,
            Outcome::Unknown,
        ),
        (
            Stage::InBox,
            Why::NotReady,
            false,
            QueueNext::Hold,
            Outcome::Unknown,
        ),
        (
            Stage::InBox,
            Why::QuestionCame,
            false,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::InBox,
            Why::QuestionBehind,
            false,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::InBox,
            Why::ShellBehind,
            false,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::InBox,
            Why::MenuBehind,
            false,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::InBox,
            Why::TypedBehind,
            false,
            QueueNext::Hold,
            Outcome::Unknown,
        ),
        (
            Stage::InBox,
            Why::EndedTyped,
            false,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::InBox,
            Why::Ended,
            false,
            QueueNext::Hold,
            Outcome::NotDone,
        ),
        (
            Stage::InBox,
            Why::Unknown,
            false,
            QueueNext::Hold,
            Outcome::Unknown,
        ),
        // Entered (not seen empty) -> Fail then Hold, outcome Unknown.
        (
            Stage::Entered,
            Why::StillThere,
            false,
            QueueNext::Hold,
            Outcome::Unknown,
        ),
        (
            Stage::Entered,
            Why::Unknown,
            false,
            QueueNext::Hold,
            Outcome::Unknown,
        ),
    ];

    for &(stage, why, stashed, expected_next, expected_outcome) in rows {
        let answer = Answer::Not {
            stage,
            why,
            stashed,
        };
        assert!(
            why.allowed_stages().contains(&stage),
            "{why:?} is not allowed in {stage:?}"
        );
        assert_eq!(
            queue_next(answer),
            expected_next,
            "queue_next mismatch for ({stage:?}, {why:?}, stashed={stashed})"
        );
        assert_eq!(
            answer.passes(),
            expected_next == QueueNext::Wait
                || matches!(why, Why::NotReported(_) | Why::UnknownJob),
            "passes mismatch for ({stage:?}, {why:?}, stashed={stashed})"
        );
        let (_, outcome) = answer.not_sent().expect("not_sent");
        assert_eq!(
            outcome, expected_outcome,
            "outcome mismatch for ({stage:?}, {why:?}, stashed={stashed})"
        );
    }

    // Entered, box seen empty -> Delivered.
    assert_eq!(queue_next(Answer::Sent(Draft::None)), QueueNext::Delivered);
    assert_eq!(
        queue_next(Answer::Sent(Draft::Restored)),
        QueueNext::Delivered
    );
}

/// Every `Why` variant appears in at least one valid `Stage` in `allowed_stages`.
#[test]
fn every_why_variant_has_an_allowed_stage() {
    let all = [
        Why::Question,
        Why::TwoDrafts,
        Why::ShellMode,
        Why::NoBox,
        Why::HalfWritten,
        Why::Menu,
        Why::Typing,
        Why::NotDrawn,
        Why::Full,
        Why::NoText,
        Why::NoStash,
        Why::TakesNothing,
        Why::KeepsBlank,
        Why::Slow,
        Why::QuestionFirst,
        Why::OtherFirst,
        Why::LostFirst,
        Why::HasDraft,
        Why::DraftThere,
        Why::NotShown,
        Why::NotRead,
        Why::NotReady,
        Why::QuestionCame,
        Why::QuestionBehind,
        Why::ShellBehind,
        Why::MenuBehind,
        Why::NotReported(Program::Agy),
        Why::NotReported(Program::Codex),
        Why::UnknownJob,
        Why::CommandLines,
        Why::OtherInput,
        Why::TypedBehind,
        Why::StillThere,
        Why::Ended,
        Why::EndedTyped,
        Why::EndedBlank,
        Why::Gone,
        Why::NoAnswer,
        Why::ScrolledUp,
        Why::Working,
        Why::Unknown,
    ];
    for why in all {
        assert!(
            !why.allowed_stages().is_empty(),
            "{why:?} must have at least one allowed stage"
        );
    }
}

/// Table 2 (Events × Stage): scripted events injected at named points for
/// Claude Code, `agy`, Codex, and Shell. Checks all four outputs:
/// bytes written, result (`Stage` / `Why` / `Outcome`), queue action, and
/// whether waiting user keys are kept.
#[test]
fn events_table_across_agents_and_shell() {
    // 1. Transient look failure in Untouched -> Wait, 0 bytes, user keys kept.
    for program in [
        Program::Claude,
        Program::Agy,
        Program::Codex,
        Program::Shell,
    ] {
        let mut tab = match program {
            Program::Claude => ScriptedTab::claude(FakeClaude::default()),
            Program::Agy => ScriptedTab::agy(FakeAgy::default()),
            Program::Codex => ScriptedTab::codex(FakeCodex::default()),
            Program::Shell => ScriptedTab::shell(),
        };
        tab.on_look = Some(Box::new(|_, look| {
            (look == 1).then(|| Err(io::Error::new(io::ErrorKind::TimedOut, "temp")))
        }));
        let msg = make_msg(
            match program {
                Program::Claude => For::Claude,
                Program::Agy => For::Agent(Program::Agy),
                Program::Codex => For::Agent(Program::Codex),
                Program::Shell => For::Anyone,
            },
            "hello",
            TurnGuard::default(),
        );
        let answer = try_now(&mut tab, &msg);
        assert!(tab.writes.is_empty(), "{program:?}: {:?}", tab.writes);
        assert_eq!(answer.stage(), Stage::Untouched, "{program:?}: {answer:?}");
        assert_eq!(
            queue_next(answer),
            QueueNext::Wait,
            "{program:?}: {answer:?}"
        );
        assert!(tab.user_keys_kept, "{program:?}");
    }

    // 2. `rustermd` gone in Untouched -> Not sent (`Why::NoAnswer`), 0 bytes.
    for program in [
        Program::Claude,
        Program::Agy,
        Program::Codex,
        Program::Shell,
    ] {
        let mut tab = match program {
            Program::Claude => ScriptedTab::claude(FakeClaude::default()),
            Program::Agy => ScriptedTab::agy(FakeAgy::default()),
            Program::Codex => ScriptedTab::codex(FakeCodex::default()),
            Program::Shell => ScriptedTab::shell(),
        };
        tab.on_look = Some(Box::new(|_, _| {
            Some(Err(io::Error::from(io::ErrorKind::BrokenPipe)))
        }));
        let msg = make_msg(
            match program {
                Program::Claude => For::Claude,
                Program::Agy => For::Agent(Program::Agy),
                Program::Codex => For::Agent(Program::Codex),
                Program::Shell => For::Anyone,
            },
            "hello",
            TurnGuard::default(),
        );
        let answer = try_now(&mut tab, &msg);
        assert!(tab.writes.is_empty(), "{program:?}");
        assert_eq!(
            answer,
            Answer::Not {
                stage: Stage::Untouched,
                why: Why::NoAnswer,
                stashed: false,
            },
            "{program:?}"
        );
        assert_eq!(queue_next(answer), QueueNext::Fail, "{program:?}");
    }

    // 3. Recipient replaced between looks and right before Enter:
    //    never types into a replaced process, and never sends Enter after paste.
    for program in [Program::Claude, Program::Agy, Program::Codex] {
        // Replaced before first byte -> Untouched, Why::Ended, 0 bytes.
        let mut tab = match program {
            Program::Claude => ScriptedTab::claude(FakeClaude::default()),
            Program::Agy => ScriptedTab::agy(FakeAgy::default()),
            Program::Codex => ScriptedTab::codex(FakeCodex::default()),
            Program::Shell => unreachable!(),
        };
        tab.proc_check_at = Some((1, ProcCheck::Ended));
        let msg = make_msg(
            match program {
                Program::Claude => For::Claude,
                Program::Agy => For::Agent(Program::Agy),
                Program::Codex => For::Agent(Program::Codex),
                Program::Shell => unreachable!(),
            },
            "hello",
            TurnGuard::default(),
        );
        let answer = try_now(&mut tab, &msg);
        assert!(tab.writes.is_empty(), "{program:?}: {:?}", tab.writes);
        assert_eq!(
            answer,
            Answer::Not {
                stage: Stage::Untouched,
                why: Why::Ended,
                stashed: false,
            },
            "{program:?}"
        );
        assert_eq!(queue_next(answer), QueueNext::Fail, "{program:?}");
        assert!(tab.user_keys_kept, "{program:?}");

        // Replaced AFTER paste, RIGHT BEFORE Enter -> InBox, Why::EndedTyped,
        // NO Enter written, queue holds (never typed twice!).
        let mut tab = match program {
            Program::Claude => ScriptedTab::claude(FakeClaude::default()),
            Program::Agy => ScriptedTab::agy(FakeAgy::default()),
            Program::Codex => ScriptedTab::codex(FakeCodex::default()),
            Program::Shell => unreachable!(),
        };
        tab.after_write = Some(Box::new(|t, write_no, _| {
            if write_no == 1 {
                t.proc_check = ProcCheck::Ended;
            }
        }));
        let msg = make_msg(
            match program {
                Program::Claude => For::Claude,
                Program::Agy => For::Agent(Program::Agy),
                Program::Codex => For::Agent(Program::Codex),
                Program::Shell => unreachable!(),
            },
            "hello",
            TurnGuard::default(),
        );
        let answer = try_now(&mut tab, &msg);
        assert_eq!(
            tab.first_byte_count("hello"),
            1,
            "{program:?}: answer={answer:?} writes={:?}",
            tab.writes
        );
        assert!(
            !tab.writes.iter().any(|w| w == ENTER),
            "{program:?}: Enter must not be pressed after recipient replacement"
        );
        assert_eq!(
            answer,
            Answer::Not {
                stage: Stage::InBox,
                why: Why::EndedTyped,
                stashed: false,
            },
            "{program:?}"
        );
        assert_eq!(queue_next(answer), QueueNext::Hold, "{program:?}");
        assert!(!answer.passes(), "{program:?}: InBox must never retry");
    }

    // 4. Withdrawal before Call::begin() wins (Untouched, Why::Gone, 0 bytes);
    //    withdrawal after Call::begin() is too late (Delivered).
    for program in [Program::Claude, Program::Agy, Program::Codex] {
        let mut tab = match program {
            Program::Claude => ScriptedTab::claude(FakeClaude::default()),
            Program::Agy => ScriptedTab::agy(FakeAgy::default()),
            Program::Codex => ScriptedTab::codex(FakeCodex::default()),
            Program::Shell => unreachable!(),
        };
        let msg = make_msg(
            match program {
                Program::Claude => For::Claude,
                Program::Agy => For::Agent(Program::Agy),
                Program::Codex => For::Agent(Program::Codex),
                Program::Shell => unreachable!(),
            },
            "hello",
            TurnGuard::default(),
        );
        tab.leave_on_look = Some((1, Arc::clone(&msg.call.gone)));
        let answer = try_now(&mut tab, &msg);
        assert!(tab.writes.is_empty(), "{program:?}");
        assert_eq!(
            answer,
            Answer::Not {
                stage: Stage::Untouched,
                why: Why::Gone,
                stashed: false,
            },
            "{program:?}"
        );

        let mut tab = match program {
            Program::Claude => ScriptedTab::claude(FakeClaude::default()),
            Program::Agy => ScriptedTab::agy(FakeAgy::default()),
            Program::Codex => ScriptedTab::codex(FakeCodex::default()),
            Program::Shell => unreachable!(),
        };
        let msg = make_msg(
            match program {
                Program::Claude => For::Claude,
                Program::Agy => For::Agent(Program::Agy),
                Program::Codex => For::Agent(Program::Codex),
                Program::Shell => unreachable!(),
            },
            "hello",
            TurnGuard::default(),
        );
        let gone_flag = Arc::clone(&msg.call.gone);
        tab.after_write = Some(Box::new(move |_, write_no, _| {
            if write_no == 1 {
                gone_flag.store(true, Ordering::SeqCst);
            }
        }));
        let answer = try_now(&mut tab, &msg);
        assert_eq!(answer, Answer::Sent(Draft::None), "{program:?}");
        assert_eq!(tab.first_byte_count("hello"), 1, "{program:?}");
    }

    // 5. Enter on its way when tab closes -> Entered, Why::Unknown, Outcome::Unknown.
    for program in [
        Program::Claude,
        Program::Agy,
        Program::Codex,
        Program::Shell,
    ] {
        let mut tab = match program {
            Program::Claude => ScriptedTab::claude(FakeClaude::default()),
            Program::Agy => ScriptedTab::agy(FakeAgy::default()),
            Program::Codex => ScriptedTab::codex(FakeCodex::default()),
            Program::Shell => ScriptedTab::shell(),
        };
        tab.before_write = Some(Box::new(|_, _, bytes| (bytes == ENTER).then(on_its_way)));
        let msg = make_msg(
            match program {
                Program::Claude => For::Claude,
                Program::Agy => For::Agent(Program::Agy),
                Program::Codex => For::Agent(Program::Codex),
                Program::Shell => For::Anyone,
            },
            "hello",
            TurnGuard::default(),
        );
        let answer = try_now(&mut tab, &msg);
        assert_eq!(
            answer,
            Answer::Not {
                stage: Stage::Entered,
                why: Why::Unknown,
                stashed: false,
            },
            "{program:?}"
        );
        assert_eq!(queue_next(answer), QueueNext::Hold, "{program:?}");
        assert_eq!(
            answer.not_sent().unwrap().1,
            Outcome::Unknown,
            "{program:?}"
        );
        assert!(!answer.passes(), "{program:?}");
    }

    // 6. Tab closed cleanly between paste and Enter -> InBox, Why::EndedTyped,
    //    Outcome::NotDone, queue Holds (never typed again).
    for program in [
        Program::Claude,
        Program::Agy,
        Program::Codex,
        Program::Shell,
    ] {
        let mut tab = match program {
            Program::Claude => ScriptedTab::claude(FakeClaude::default()),
            Program::Agy => ScriptedTab::agy(FakeAgy::default()),
            Program::Codex => ScriptedTab::codex(FakeCodex::default()),
            Program::Shell => ScriptedTab::shell(),
        };
        tab.before_write = Some(Box::new(|_, _, bytes| {
            (bytes == ENTER).then(|| io::Error::from(io::ErrorKind::Interrupted))
        }));
        let msg = make_msg(
            match program {
                Program::Claude => For::Claude,
                Program::Agy => For::Agent(Program::Agy),
                Program::Codex => For::Agent(Program::Codex),
                Program::Shell => For::Anyone,
            },
            "hello",
            TurnGuard::default(),
        );
        let answer = try_now(&mut tab, &msg);
        assert_eq!(
            answer,
            Answer::Not {
                stage: Stage::InBox,
                why: Why::EndedTyped,
                stashed: false,
            },
            "{program:?}"
        );
        assert_eq!(queue_next(answer), QueueNext::Hold, "{program:?}");
        assert_eq!(
            answer.not_sent().unwrap().1,
            Outcome::NotDone,
            "{program:?}"
        );
        assert!(!answer.passes(), "{program:?}");
    }

    // 7. Turn began in Untouched: queued waits (`Why::Working`), direct (`tab send`) goes as today.
    for program in [Program::Claude, Program::Agy, Program::Codex] {
        let mut tab_q = match program {
            Program::Claude => {
                let mut c = FakeClaude::default();
                c.working = true;
                ScriptedTab::claude(c)
            }
            Program::Agy => {
                let mut a = FakeAgy::default();
                a.working = true;
                ScriptedTab::agy(a)
            }
            Program::Codex => {
                let mut t = ScriptedTab::codex(FakeCodex::default());
                t.codex_working = true;
                t
            }
            Program::Shell => unreachable!(),
        };
        let whom = match program {
            Program::Claude => For::Claude,
            Program::Agy => For::Agent(Program::Agy),
            Program::Codex => For::Agent(Program::Codex),
            Program::Shell => unreachable!(),
        };
        let queued = make_msg(
            whom,
            "hello",
            TurnGuard::from_handover(Handover::new_normal(crate::turn_over::TurnMarks::new())),
        );
        let ans_q = try_now(&mut tab_q, &queued);
        assert!(tab_q.writes.is_empty(), "{program:?}");
        assert_eq!(
            ans_q,
            Answer::Not {
                stage: Stage::Untouched,
                why: Why::Working,
                stashed: false,
            },
            "{program:?}"
        );
        assert_eq!(queue_next(ans_q), QueueNext::Wait, "{program:?}");

        let mut tab_d = match program {
            Program::Claude => {
                let mut c = FakeClaude::default();
                c.working = true;
                ScriptedTab::claude(c)
            }
            Program::Agy => {
                let mut a = FakeAgy::default();
                a.working = true;
                ScriptedTab::agy(a)
            }
            Program::Codex => {
                let mut t = ScriptedTab::codex(FakeCodex::default());
                t.codex_working = true;
                t
            }
            Program::Shell => unreachable!(),
        };
        let direct = make_msg(whom, "hello", TurnGuard::default());
        assert_eq!(try_now(&mut tab_d, &direct), Answer::Sent(Draft::None));
    }

    // 8. Turn began in InBox (behind the paste) -> Enter is still pressed
    //    when recipient, exact text, and no question all hold.
    for program in [Program::Claude, Program::Agy, Program::Codex] {
        let mut tab = match program {
            Program::Claude => ScriptedTab::claude(FakeClaude::default()),
            Program::Agy => ScriptedTab::agy(FakeAgy::default()),
            Program::Codex => ScriptedTab::codex(FakeCodex::default()),
            Program::Shell => unreachable!(),
        };
        tab.after_write = Some(Box::new(|t, write_no, _| {
            if write_no == 1 {
                t.claude.working = true;
                t.agy.working = true;
                t.codex_working = true;
            }
        }));
        let whom = match program {
            Program::Claude => For::Claude,
            Program::Agy => For::Agent(Program::Agy),
            Program::Codex => For::Agent(Program::Codex),
            Program::Shell => unreachable!(),
        };
        let msg = make_msg(
            whom,
            "hello",
            TurnGuard::from_handover(Handover::new_normal(crate::turn_over::TurnMarks::new())),
        );
        assert_eq!(
            try_now(&mut tab, &msg),
            Answer::Sent(Draft::None),
            "{program:?}"
        );
        assert_eq!(tab.first_byte_count("hello"), 1, "{program:?}");
    }

    // 9. Pairs that cannot happen by construction:
    //    - `Prepared` cannot occur for `agy`, `codex`, or `shell` (no Ctrl+S stash or blank probe).
    //    - `InBox` / `Entered` can never occur for `NoText`, `CommandLines`, or `Gone`.
    //    - `final_look` checks `is_gone()` only while `course.is_untouched()`.
    let mut tab = ScriptedTab::claude(FakeClaude::default());
    let msg = make_msg(For::Claude, "hello", TurnGuard::default());
    let mut course = Course::default();
    let vt = tab.screen_string();
    let now = Now {
        screen: Arc::new(snapshot_from_vt(80, 24, vt.as_bytes())),
        exit: None,
        status: program_status_from_vt(vt.as_bytes()),
        typed: 1,
    };
    let recipient = Recipient::Agent {
        program: Program::Claude,
        proc: tab.proc,
    };
    msg.call.gone.store(true, Ordering::SeqCst);
    assert_eq!(
        final_look(
            &mut tab,
            &msg,
            &now,
            recipient,
            LastLook::BeforeFirstByte {
                expected_writes: 1,
                from_queue: false,
            },
            &mut course,
        ),
        Err(Why::Gone)
    );
    // Once in `InBox`, withdrawal is too late.
    let mut course = Course {
        typed: true,
        ..Course::default()
    };
    assert_eq!(
        final_look(
            &mut tab,
            &msg,
            &now,
            recipient,
            LastLook::BeforeEnter { expected_writes: 1 },
            &mut course,
        ),
        Ok(())
    );
}

/// Tests the single recipient-selection decision table across all 5 rows.
#[test]
fn recipient_for_follows_first_match_table() {
    // Row 1: shell in front or prompt ready always returns For::Anyone even with stale report/session/record.
    assert_eq!(
        recipient_for(TabContext {
            at_shell: true,
            reported_agent: Some(Program::Codex),
            has_claude_session: true,
            recorded_agent: Some(Program::Agy),
        }),
        For::Anyone
    );
    // Row 2: live report names an agent -> that agent (wins over session file and recorded tab program).
    for (agent, expected) in [
        (Program::Claude, For::Claude),
        (Program::Agy, For::Agent(Program::Agy)),
        (Program::Codex, For::Agent(Program::Codex)),
    ] {
        assert_eq!(
            recipient_for(TabContext {
                at_shell: false,
                reported_agent: Some(agent),
                has_claude_session: true,
                recorded_agent: Some(Program::Shell),
            }),
            expected
        );
    }
    // Row 3: Claude session file -> For::Claude (wins over recorded Shell).
    assert_eq!(
        recipient_for(TabContext {
            at_shell: false,
            reported_agent: None,
            has_claude_session: true,
            recorded_agent: None,
        }),
        For::Claude
    );
    // Row 4: recorded agent -> that agent.
    assert_eq!(
        recipient_for(TabContext {
            at_shell: false,
            reported_agent: None,
            has_claude_session: false,
            recorded_agent: Some(Program::Agy),
        }),
        For::Agent(Program::Agy)
    );
    // Row 5: none -> For::Anyone.
    assert_eq!(
        recipient_for(TabContext {
            at_shell: false,
            reported_agent: None,
            has_claude_session: false,
            recorded_agent: None,
        }),
        For::Anyone
    );
}
