//! The report of a program that was only stopped is kept while the shell has
//! the terminal, and is used again when that program is in front again (#375).
//! The programs are stopped and continued by the job control of a real
//! interactive shell, and none of them reports again by itself.

#[path = "support/home.rs"]
mod home;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::daemon::{DaemonServer, SpawnSessionRequest};
use rusterm::daemon_client::DaemonClient;
use rusterm::terminal::{KeyboardFlags, SpawnOptions, State, Terminal};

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

fn bash(marks_prompt: bool) -> SpawnOptions {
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
    options
}

/// The line that defines `job <app> [state]`.
const JOB: &str = r#"job() { /bin/sh -c "$PROGRAM" job "$1" "${2:-working}"; }"#;

/// `fg` after a while, and without a word of output: the terminal has read all
/// it gets when the program has it again.
const QUIET_FG: &str = "sleep 1; fg >/dev/null 2>&1";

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
        let terminal = Terminal::spawn(bash(marks_prompt), || {}).expect("spawn");
        let shell = Self {
            terminal,
            marks: AtomicU32::new(0),
        };
        shell.line(JOB);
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

/// The one who asks for the status of a program that is back and silent makes
/// `rustermd` tell its subscribers. That must not happen while `rustermd`
/// holds what the telling needs.
#[test]
fn a_status_request_after_fg_is_answered() {
    let path = std::path::PathBuf::from(format!("/tmp/rt-st-{}.sock", std::process::id()));
    let server = DaemonServer::start(&path).expect("daemon");
    let client = Arc::new(DaemonClient::connect(&path).expect("client"));
    let request = SpawnSessionRequest::from_options("w".into(), bash(false), false);
    let id = client.spawn_session(request).expect("spawn").id;
    let line = |line: &str| {
        client
            .write_user(id, format!("{line}\r").as_bytes())
            .expect("write")
    };
    let app = || {
        let status = client.program_status(id).expect("status").status;
        status.and_then(|status| status.app)
    };
    let waits = |wanted: Option<&str>| {
        let deadline = Instant::now() + PATIENCE;
        while app().as_deref() != wanted {
            assert!(Instant::now() < deadline, "not {wanted:?}: {:?}", app());
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    line(JOB);
    line("job one");
    waits(Some("one"));
    client.write_user(id, CTRL_Z).expect("stop");
    waits(None);
    line(QUIET_FG);

    // On a thread of its own: a `rustermd` that hangs does not hold the test.
    let (answered, answers) = mpsc::channel();
    let asks = Arc::clone(&client);
    std::thread::spawn(move || loop {
        let back = asks.status().map(|status| {
            status.sessions.iter().any(|session| {
                let app = session
                    .status
                    .as_ref()
                    .and_then(|status| status.app.as_ref());
                app.is_some()
            })
        });
        let done = !matches!(back, Ok(false));
        if answered
            .send(back.map_err(|error| error.to_string()))
            .is_err()
            || done
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    });
    let deadline = Instant::now() + PATIENCE;
    let failed = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match answers.recv_timeout(left.min(Duration::from_secs(5))) {
            Ok(Ok(true)) => break None,
            Ok(Ok(false)) if !left.is_zero() => {}
            other => break Some(format!("{other:?}")),
        }
    };
    if let Some(failed) = failed {
        // Its shutdown would wait for the lock that hangs.
        std::mem::forget(server);
        panic!("no status after `fg`: {failed}");
    }
    server.shutdown();
}

/// Who only asks is not the one who is told: the caller can hold a lock that
/// the telling takes, and the window's thread does not wait for it.
#[test]
fn a_status_that_is_asked_for_is_told_on_another_thread() {
    let told = Arc::new(Mutex::new(Vec::<ThreadId>::new()));
    let tells = Arc::clone(&told);
    let terminal = Terminal::spawn_watched(
        bash(false),
        || {},
        |_| {},
        || {},
        move || tells.lock().unwrap().push(std::thread::current().id()),
    )
    .expect("spawn");
    let shell = Shell {
        terminal,
        marks: AtomicU32::new(0),
    };
    shell.line(JOB);
    shell.in_front();
    shell.start("one");
    shell.stop();
    shell.line(QUIET_FG);
    let before = told.lock().unwrap().len();
    shell.reports(working("one"));
    let deadline = Instant::now() + PATIENCE;
    while told.lock().unwrap().len() == before {
        assert!(Instant::now() < deadline, "nobody is told");
        std::thread::sleep(Duration::from_millis(10));
    }
    let asker = std::thread::current().id();
    assert!(!told.lock().unwrap().contains(&asker));
}

/// A file that tells a program to go on, in a folder of its own.
struct Gate(std::path::PathBuf);

impl Gate {
    fn new(name: &str) -> Self {
        let path = format!("/tmp/rt-gate-{}-{name}", std::process::id());
        let _ = std::fs::remove_file(&path);
        Self(path.into())
    }

    fn open(&self) {
        std::fs::write(&self.0, "").expect("gate");
    }

    /// The shell lines that wait for it. Its `sleep` does not have the
    /// terminal, as a helper of a program often does not.
    fn wait(&self) -> String {
        format!(
            "until [ -e {} ]; do sleep 0.02 </dev/null >/dev/null 2>&1; done",
            self.0.display()
        )
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Reports `working`, waits, and reports `then` if there is one.
fn script(shell: &Shell, name: &str, body: &str) -> std::path::PathBuf {
    let path = std::path::PathBuf::from(format!("/tmp/rt-st-{}-{name}.sh", std::process::id()));
    let say = "say() { printf \"\\033]7501;state=$1:app=one\\007\"; }\n";
    std::fs::write(&path, format!("{say}{body}\n")).expect("script");
    shell.line(&format!("SCRIPT={}", path.display()));
    path
}

/// What a program says after `bg` is newer than what was kept of it.
#[test]
fn what_a_program_reports_in_the_background_is_not_overwritten_at_fg() {
    for (then, after) in [("clear", None), ("done", Some(State::Done))] {
        let shell = Shell::new(true);
        let gate = Gate::new(then);
        let reads = Gate::new(&format!("{then}-reads"));
        let path = script(
            &shell,
            then,
            &format!(
                "say working; echo UP\n{}\nsay {then}; echo SAID\n\
                 {}\nread y; echo BACK-$y; read y",
                gate.wait(),
                reads.wait()
            ),
        );
        shell.line("/bin/sh $SCRIPT");
        shell.reports(working("one"));
        shell.keys(CTRL_Z);
        shell.reports(None);
        shell.in_front();
        shell.line("bg");
        shell.in_front();
        gate.open();
        shell.see("SAID");
        shell.line("fg");
        reads.open();
        shell.line("now");
        shell.see("BACK-now");
        assert_eq!(shell.report().map(|(state, _)| state), after, "{then}");
        std::fs::remove_file(path).expect("remove");
    }
}

/// The wrapper lives on; the program that reported has ended and said no more.
#[test]
fn a_program_that_has_ended_before_the_stop_does_not_report_again() {
    let shell = Shell::new(true);
    let gate = Gate::new("ended");
    let path = script(
        &shell,
        "ended",
        &format!("say working; echo UP\n{}", gate.wait()),
    );
    shell.line("/bin/sh -c '/bin/sh $1; echo AFTER-$((1+1)); read y; echo BACK-$y; read y' wrapper $SCRIPT");
    shell.reports(working("one"));
    gate.open();
    shell.see("AFTER-2");
    shell.stop();
    shell.line("fg");
    shell.line("now");
    shell.see("BACK-now");
    assert_eq!(shell.report(), None);
    std::fs::remove_file(path).expect("remove");
}

/// A helper without the terminal, such as `caffeinate` under Claude Code, ends
/// whenever it likes.
#[test]
fn a_helper_without_the_terminal_may_end_before_the_stop() {
    let shell = Shell::new(true);
    let path = script(
        &shell,
        "helper",
        "sleep 60 </dev/null >/dev/null 2>&1 &\n\
         sleep 0.2 </dev/null >/dev/null 2>&1\nsay working; echo UP\n\
         read x; kill $!; wait; echo GONE; read x",
    );
    shell.line("/bin/sh $SCRIPT");
    shell.reports(working("one"));
    shell.line("");
    shell.see("GONE");
    shell.stop();
    shell.line("fg");
    shell.reports(working("one"));
    std::fs::remove_file(path).expect("remove");
}

/// The keys of a program that was stopped are not the keys of the shell.
#[test]
fn the_keyboard_mode_of_a_stopped_program_ends_at_the_shell() {
    let shell = Shell::new(false);
    let path = script(&shell, "keys", "printf '\\033[>1u'; echo UP; read x");
    shell.line("/bin/sh $SCRIPT");
    shell.see("UP");
    let flags = || shell.terminal.snapshot().keyboard_flags;
    assert_ne!(flags(), KeyboardFlags::NONE);
    shell.keys(CTRL_Z);
    let deadline = Instant::now() + PATIENCE;
    while flags() != KeyboardFlags::NONE {
        assert!(Instant::now() < deadline, "{:?}", flags());
        std::thread::sleep(Duration::from_millis(10));
    }
    std::fs::remove_file(path).expect("remove");
}

/// `top` is setuid root: nothing can be read about its process. The job is
/// there all the same, and what was not read is not kept over a stop.
#[test]
fn a_program_of_root_in_front_keeps_its_report() {
    let shell = Shell::new(false);
    // With something kept of another program, each look asks about the job.
    shell.start("one");
    shell.stop();
    let path = script(
        &shell,
        "root",
        "printf '\\033]7501;state=working:app=root\\007\\033[>1u'; read x
         TERM=xterm exec /usr/bin/top -l 0 -s 1 -n 0",
    );
    shell.line("/bin/sh $SCRIPT");
    shell.reports(working("root"));
    let flags = || shell.terminal.snapshot().keyboard_flags;
    let before = flags();
    assert_ne!(before, KeyboardFlags::NONE);
    shell.line("");
    // Two samples: there was output, and so a look, after it was `top`.
    let deadline = Instant::now() + PATIENCE;
    let samples = || {
        let screen = shell.terminal.tail_lines(500).join("\n");
        screen.matches("Processes:").count()
    };
    while samples() < 2 {
        assert!(Instant::now() < deadline, "no top");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(shell.report(), working("root"));
    assert_eq!(flags(), before);
    shell.stop();
    shell.line("fg");
    let count = samples();
    while samples() < count + 2 {
        assert!(Instant::now() < deadline, "no top after fg");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(shell.report(), None);
    shell.keys(b"\x03");
    std::fs::remove_file(path).expect("remove");
}

/// A message to a shell is refused while a program still reports something.
#[test]
fn a_result_of_an_ended_program_goes_away_when_it_was_seen() {
    let shell = Shell::new(false);
    shell.line("job one done");
    shell.see("UP-one");
    shell.reports(Some((State::Done, "one".to_owned())));
    shell.line("quit");
    shell.in_front();
    shell.terminal.acknowledge_status();
    shell.in_front();
    shell.reports(None);
}

/// A program that runs `ps` or `top` for a moment, which are setuid root, is
/// still a program that can be read.
#[test]
fn a_process_of_root_beside_the_program_does_not_lose_the_report() {
    let shell = Shell::new(false);
    let path = script(
        &shell,
        "beside",
        "/usr/bin/top -l 0 -s 1 -n 0 </dev/null >/dev/null 2>&1 &
         sleep 1; printf '\\033]7501;state=working:app=lead\\007'; read x
         kill $!; wait $!; echo GONE-$((1+1)); read y",
    );
    shell.line("/bin/sh $SCRIPT");
    shell.reports(working("lead"));
    shell.line("");
    shell.see("GONE-2");
    shell.stop();
    shell.line("fg");
    shell.reports(working("lead"));
    shell.line("");
    std::fs::remove_file(path).expect("remove");
}

/// A job whose leader cannot be read is not followed, though a process beside
/// it can be: its report is not kept over a stop.
#[test]
fn a_report_is_not_kept_when_the_leader_cannot_be_read() {
    let shell = Shell::new(false);
    // The helper reports only when the leader is `top` already. It ignores ^C,
    // so it is ended by its id.
    let path = script(
        &shell,
        "leader",
        "(sleep 1; printf '\\033]7501;state=working:app=lead\\007'; exec sleep 30) &
         echo HELPER=$!.
         TERM=xterm exec /usr/bin/top -l 0 -s 1 -n 0",
    );
    shell.line("/bin/sh $SCRIPT");
    shell.reports(working("lead"));
    let screen = shell.terminal.tail_lines(500).join("\n");
    let helper: u32 = screen
        .split("HELPER=")
        .filter_map(|after| after.split_once('.')?.0.parse().ok())
        .next()
        .expect("the id of the helper");
    let samples = || {
        let screen = shell.terminal.tail_lines(500).join("\n");
        screen.matches("Processes:").count()
    };
    shell.stop();
    shell.line("fg");
    let count = samples();
    let deadline = Instant::now() + PATIENCE;
    while samples() < count + 2 {
        assert!(Instant::now() < deadline, "no top after fg");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(shell.report(), None);
    shell.keys(b"\x03");
    shell.in_front();
    shell.line(&format!("kill {helper}"));
    shell.in_front();
    std::fs::remove_file(path).expect("remove");
}
