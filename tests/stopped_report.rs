//! The report of a program that was only stopped is kept while the shell has
//! the terminal, and is used again when that program is in front again (#375).
//! The programs are stopped and continued by the job control of a real
//! interactive shell, and none of them reports again by itself.

#[path = "support/home.rs"]
mod home;

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::terminal::{SpawnOptions, State, Terminal};

/// Far above what a test needs, so a loaded machine does not fail it.
const PATIENCE: Duration = Duration::from_secs(20);
const CTRL_Z: &[u8] = b"\x1a";

/// The program: it reports once, then reads lines. `again` makes it report
/// another state.
const PROGRAM: &str = r#"say() { printf "\033]7501;state=$1:app=$2\007"; }
say "$2" "$1"; echo "UP-$1"
while read -r line; do
  case $line in
    again) say blocked "$1"; echo "AGAIN-$1";;
    quit) exit;;
  esac
done"#;

struct Shell {
    terminal: Terminal,
    marks: AtomicU32,
}

type Report = Option<(State, String)>;

fn working(app: &str) -> Report {
    Some((State::Working, app.to_owned()))
}

impl Shell {
    /// `marks_prompt`: the shell says where its prompt is, with OSC 133.
    fn new(marks_prompt: bool) -> Self {
        let prompt = if marks_prompt {
            r"\[\e]133;A\a\]$ \[\e]133;B\a\]"
        } else {
            "$ "
        };
        let mut options = SpawnOptions::new("/bin/bash", "/")
            .args(["--norc", "--noprofile", "-i"])
            .env("PATH", "/usr/bin:/bin")
            .env("PS1", prompt)
            .env("HISTFILE", "/dev/null")
            .env("PROGRAM", PROGRAM);
        options.alone();
        let terminal = Terminal::spawn(options, || {}).expect("spawn");
        let shell = Self {
            terminal,
            marks: AtomicU32::new(0),
        };
        shell.line(r#"job() { /bin/sh -c "$PROGRAM" job "$1" "${2:-working}"; }"#);
        shell.in_front();
        shell
    }

    fn keys(&self, bytes: &[u8]) {
        self.terminal.write(bytes).expect("write");
    }

    fn line(&self, line: &str) {
        self.keys(format!("{line}\r").as_bytes());
    }

    fn see(&self, text: &str) {
        let deadline = Instant::now() + PATIENCE;
        while !self.terminal.tail_lines(500).join("\n").contains(text) {
            let screen = self.terminal.tail_lines(500).join("\n");
            assert!(Instant::now() < deadline, "no {text}: {screen}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The shell has run a line, so it has the terminal.
    fn in_front(&self) {
        let n = self.marks.fetch_add(1, Ordering::Relaxed);
        self.line(&format!("echo at-$(({n}+0))."));
        self.see(&format!("at-{n}."));
    }

    fn report(&self) -> Report {
        let status = self.terminal.program_status()?;
        Some((status.state, status.app.unwrap_or_default()))
    }

    fn reports(&self, wanted: Report) {
        let deadline = Instant::now() + PATIENCE;
        while self.report() != wanted {
            assert!(
                Instant::now() < deadline,
                "reports {:?}, not {wanted:?}: {}",
                self.report(),
                self.terminal.tail_lines(500).join("\n")
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Starts `job <app>` and waits for its report.
    fn start(&self, app: &str) {
        self.line(&format!("job {app}"));
        self.see(&format!("UP-{app}"));
        self.reports(working(app));
    }

    fn stop(&self) {
        self.keys(CTRL_Z);
        self.reports(None);
        self.in_front();
    }
}

#[test]
fn a_stopped_program_has_its_report_again_after_fg() {
    for marks_prompt in [false, true] {
        let shell = Shell::new(marks_prompt);
        shell.start("one");
        shell.stop();
        shell.line("fg");
        shell.reports(working("one"));
        // What it reports now replaces what was kept.
        shell.line("again");
        shell.see("AGAIN-one");
        let blocked = Some((State::Blocked, "one".to_owned()));
        shell.reports(blocked.clone());
        shell.stop();
        shell.line("fg");
        shell.reports(blocked);
    }
}

#[test]
fn each_of_two_stopped_programs_has_its_own_report() {
    for marks_prompt in [false, true] {
        let shell = Shell::new(marks_prompt);
        shell.start("one");
        shell.stop();
        shell.start("two");
        shell.stop();
        shell.line("fg %1");
        shell.reports(working("one"));
        shell.stop();
        shell.line("fg %2");
        shell.reports(working("two"));
        shell.line("again");
        shell.reports(Some((State::Blocked, "two".to_owned())));
        shell.stop();
        shell.line("fg %1");
        shell.reports(working("one"));
    }
}

#[test]
fn a_program_beside_a_stopped_one_does_not_get_its_report() {
    let shell = Shell::new(true);
    shell.start("one");
    shell.stop();
    // One that reports nothing.
    shell.line("/bin/sh -c 'echo QUIET; read x'");
    shell.see("QUIET");
    assert_eq!(shell.report(), None);
    shell.line("");
    shell.in_front();
    // One that reports and ends.
    shell.start("two");
    shell.line("quit");
    shell.reports(None);
    shell.in_front();
    shell.line("fg %1");
    shell.reports(working("one"));
}

/// A result stays in the list and the next program replaces it there.
#[test]
fn a_stopped_program_with_a_result_has_it_again_after_fg() {
    let shell = Shell::new(true);
    shell.line("job one done");
    let done = Some((State::Done, "one".to_owned()));
    shell.reports(done.clone());
    shell.keys(CTRL_Z);
    shell.see("Stopped");
    shell.in_front();
    shell.start("two");
    shell.line("quit");
    shell.in_front();
    shell.line("fg %1");
    shell.reports(done);
}

#[test]
fn a_program_that_was_killed_while_it_was_stopped_leaves_no_report() {
    let shell = Shell::new(true);
    shell.start("one");
    shell.stop();
    shell.line("kill -9 %1; wait");
    shell.in_front();
    shell.line("/bin/sh -c 'echo QUIET; read x'");
    shell.see("QUIET");
    assert_eq!(shell.report(), None);
}

/// Its wrapper lives on, so the group does too.
#[test]
fn a_program_that_was_killed_under_its_wrapper_leaves_no_report() {
    let shell = Shell::new(true);
    shell.line(concat!(
        "/bin/sh -c '/bin/sh -c \"printf \\\"\\033]7501;state=working:app=one\\007\\\"; ",
        "echo pid=\\$\\$.; exec sleep 60\"; echo AFTER; read x'"
    ));
    shell.reports(working("one"));
    shell.see("pid=");
    let screen = shell.terminal.tail_lines(500).join("\n");
    let pid: i32 = screen
        .split("pid=")
        .skip(1)
        .find_map(|rest| rest.split_once('.')?.0.parse().ok())
        .expect("the program");
    shell.stop();
    // SAFETY: a process that this test started.
    unsafe { libc::kill(pid, libc::SIGKILL) };
    shell.line("fg");
    shell.see("AFTER");
    assert_eq!(shell.report(), None);
}
