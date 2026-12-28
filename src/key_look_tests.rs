use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::home::Alone as _;
use crate::key_look::{sample, verdict, Sample, Used, Verdict};
use crate::terminal::{SpawnOptions, Terminal};

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn job(unread: usize, members: &[(i32, u64, u64)]) -> Sample {
    let members = members.iter().map(|&(pid, ran, ready)| Used {
        pid,
        ran: ms(ran),
        ready: ms(ready),
    });
    Sample {
        members: members.collect(),
        unread,
    }
}

fn of(before: &Sample, after: &Sample) -> Verdict {
    verdict(before, after, ms(400))
}

#[test]
fn input_that_waits_was_not_read() {
    let found = of(&job(1, &[(5, 0, 0)]), &job(0, &[(5, 300, 300)]));
    assert_eq!(found.was, "not read");
    assert_eq!((found.ran, found.waited), (ms(300), ms(0)));
}

#[test]
fn a_job_that_used_the_processor_ran() {
    let found = of(&job(0, &[(5, 100, 150)]), &job(0, &[(5, 400, 500)]));
    assert_eq!(found.was, "ran");
    assert_eq!((found.ran, found.waited), (ms(300), ms(50)));
}

#[test]
fn a_job_that_was_in_the_line_more_than_on_it_waited() {
    let found = of(&job(0, &[(5, 0, 0)]), &job(0, &[(5, 100, 350)]));
    assert_eq!(found.was, "waited");
    assert_eq!((found.ran, found.waited), (ms(100), ms(250)));
}

#[test]
fn a_job_that_used_little_did_nothing() {
    let found = of(&job(0, &[(5, 10, 10)]), &job(0, &[(5, 60, 90)]));
    assert_eq!(found.was, "idle");
}

/// The programs of one job count together. One that began in between counts
/// with all that it used, and one that ended does not count.
#[test]
fn the_programs_of_a_job_are_added_up() {
    let before = job(0, &[(5, 100, 100), (6, 50, 50)]);
    let after = job(0, &[(5, 200, 200), (7, 150, 160)]);
    let found = of(&before, &after);
    assert_eq!((found.ran, found.waited), (ms(250), ms(10)));
}

fn start(script: &str) -> Terminal {
    let mut options = SpawnOptions::new("/bin/sh", "/").args(["-c", script]);
    options
        .env
        .push(("PATH".into(), "/usr/bin:/bin:/usr/sbin".into()));
    options.alone();
    let terminal = Terminal::spawn(options, || {}).expect("a program");
    let end = Instant::now() + Duration::from_secs(30);
    while !terminal.snapshot().text().contains("ready") {
        assert!(Instant::now() < end, "not ready");
        sleep(ms(10));
    }
    terminal
}

/// Types `x` and Enter, and looks twice.
fn looked(script: &str) -> (Sample, Verdict) {
    let terminal = start(script);
    terminal.write(b"x\r").expect("write");
    sleep(ms(100));
    let before = sample(terminal.pid()).expect("a sample");
    let began = Instant::now();
    sleep(ms(600));
    let after = sample(terminal.pid()).expect("a sample");
    let found = verdict(&before, &after, began.elapsed());
    (before, found)
}

#[test]
fn a_program_that_does_not_read_is_found() {
    let (before, found) = looked("stty raw -echo; echo ready; sleep 30");
    assert_eq!(before.unread, 2);
    assert_eq!(found.was, "not read");
}

#[test]
fn a_program_that_sleeps_is_found() {
    let (before, found) = looked("echo ready; read x; sleep 30");
    assert_eq!(before.unread, 0);
    assert_eq!(found.was, "idle", "ran {:?}", found.ran);
}

/// A shell with job control gives each job a group of its own.
#[test]
fn a_program_that_works_is_found_also_as_a_job_of_a_shell() {
    let script = "set -m; echo ready; read x; /bin/sh -c 'while :; do :; done'";
    let (_, found) = looked(script);
    assert!(found.ran >= ms(100), "ran {:?}", found.ran);
}

/// macOS itself holds back a program of the background class: it gets the two
/// slow processors only, and part of their time. No other load is made.
#[test]
fn a_program_that_is_held_back_has_its_wait_counted() {
    let script = "echo ready; read x; exec taskpolicy -b /bin/sh -c 'while :; do :; done'";
    let (_, found) = looked(script);
    assert!(found.ran > Duration::ZERO, "it ran");
    assert!(found.waited >= ms(5), "waited {:?}", found.waited);
}

#[test]
fn a_program_of_another_user_gives_no_sample() {
    assert!(sample(1).is_none());
}
