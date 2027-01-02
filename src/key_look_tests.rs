use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::home::Alone as _;
use crate::key_look::{listed, sample, verdict, Sample, Used, Verdict};
use crate::terminal::{SpawnOptions, Terminal};

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn job(unread: usize, members: &[(i32, u64, u64)]) -> Sample {
    let members = members.iter().map(|&(pid, ran, ready)| Used {
        pid,
        ran: ms(ran),
        ready: ms(ready),
        born: ms(1),
    });
    Sample {
        members: members.collect(),
        unread,
        taken: ms(0),
    }
}

fn of(before: &Sample, after: &Sample) -> Verdict {
    verdict(before, after, ms(400)).expect("a verdict")
}

/// A second look that follows the first one at once says nothing of the time
/// before them.
#[test]
fn a_time_too_short_to_judge_has_no_verdict() {
    let one = job(0, &[(5, 0, 0)]);
    assert!(verdict(&one, &one, ms(3)).is_none());
    assert!(verdict(&one, &one, ms(50)).is_some());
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

/// One that was there at the first look and was not seen then, as a job that
/// was stopped: what it used before is not known.
#[test]
fn an_older_process_that_was_not_seen_gives_no_verdict() {
    let mut before = job(0, &[(5, 0, 0)]);
    before.taken = ms(10);
    let after = job(0, &[(5, 0, 0), (6, 1000, 1000)]);
    assert!(verdict(&before, &after, ms(400)).is_none());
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
    let found = verdict(&before, &after, began.elapsed()).expect("a verdict");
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
    let terminal = start(script);
    terminal.write(b"x\r").expect("write");
    sleep(ms(100));
    let before = sample(terminal.pid()).expect("a sample");
    let began = Instant::now();
    // How soon it has used this much depends on what else the Mac does, so
    // the look goes on until it has (#487).
    loop {
        sleep(ms(100));
        let after = sample(terminal.pid()).expect("a sample");
        let found = verdict(&before, &after, began.elapsed()).expect("a verdict");
        // And at this rate: a tenth of the time since the first look.
        if found.ran >= ms(100) && found.ran * 10 >= began.elapsed() {
            break;
        }
        assert!(began.elapsed() < ms(30_000), "ran {:?}", found.ran);
    }
}

#[test]
fn a_job_that_comes_to_the_front_again_gives_no_verdict() {
    // It works while it is behind, and the shell brings it to the front later.
    let script = "set -m; /usr/bin/perl -e 'my $e = time + 2; 1 while time < $e; sleep 30' & \
        sleep 3; echo ready; read x; sleep 0.4; fg";
    let terminal = start(script);
    terminal.write(b"x\r").expect("write");
    sleep(ms(100));
    let before = sample(terminal.pid()).expect("a sample");
    let began = Instant::now();
    sleep(ms(600));
    let after = sample(terminal.pid()).expect("a sample");
    assert!(after.members.len() > 1, "the job is in front again");
    let found = verdict(&before, &after, began.elapsed());
    let found = found.map(|v| (v.was, v.ran));
    assert_eq!(found, None);
}

/// A shell is the leader of its own group, so it is listed there too.
#[test]
fn the_program_is_counted_once() {
    let terminal = start("echo ready; sleep 30; :");
    let found = sample(terminal.pid()).expect("a sample");
    let program = terminal.pid() as i32;
    let times = found.members.iter().filter(|m| m.pid == program).count();
    assert_eq!(times, 1);
}

/// A list that is cut off, or that there is none of, is not the job.
#[test]
fn a_job_that_is_not_listed_in_full_gives_nothing() {
    let terminal = start("echo ready; sleep 30; :");
    let group = terminal.pid() as i32;
    assert!(listed(group, 16).is_some_and(|all| all.len() > 1));
    assert_eq!(listed(group, 1), None);
    // Above the largest id of a process.
    assert_eq!(listed(1_000_000, 16), None);
}

/// macOS itself holds back a program of the background class: it gets the two
/// slow processors only, and part of their time. No other load is made.
#[test]
fn a_program_that_is_held_back_has_its_wait_counted() {
    let script = "echo ready; read x; exec taskpolicy -b /bin/sh -c 'while :; do :; done'";
    let terminal = start(script);
    terminal.write(b"x\r").expect("write");
    sleep(ms(100));
    let before = sample(terminal.pid()).expect("a sample");
    let began = Instant::now();
    // Only a Mac with slow processors holds it back while nothing else runs. A
    // virtual one has one kind of processor.
    let held_back = processor_kinds() > 1;
    // Held back and beside other tests it may not run at all for a while, so
    // the look goes on until it has (#487).
    loop {
        sleep(ms(600));
        let after = sample(terminal.pid()).expect("a sample");
        let found = verdict(&before, &after, began.elapsed()).expect("a verdict");
        // It can run at any moment, so it runs or waits for most of the time,
        // whatever else the Mac does. A wrong unit of the times shows here.
        let counted = found.ran + found.waited;
        if found.ran > Duration::ZERO
            && (!held_back || found.waited >= ms(5) && counted * 10 >= began.elapsed())
        {
            break;
        }
        assert!(
            began.elapsed() < ms(30_000),
            "ran {:?}, waited {:?}",
            found.ran,
            found.waited
        );
    }
}

fn processor_kinds() -> u32 {
    let mut kinds: u32 = 0;
    let mut size = std::mem::size_of::<u32>();
    // SAFETY: the name ends with a zero, and the size given is that of `kinds`.
    let asked = unsafe {
        libc::sysctlbyname(
            c"hw.nperflevels".as_ptr(),
            std::ptr::from_mut(&mut kinds).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if asked == 0 {
        kinds
    } else {
        1
    }
}

/// `top` runs as the system, as `sudo` does: what it used is not known, so
/// nothing is said of the job, and not that the shell did nothing.
#[test]
fn a_job_with_a_program_of_another_user_gives_no_sample() {
    let terminal = start("echo ready; /usr/bin/top -l 0 -s 30 >/dev/null; :");
    let end = Instant::now() + Duration::from_secs(30);
    while sample(terminal.pid()).is_some() {
        assert!(Instant::now() < end, "a sample without the other program");
        sleep(ms(20));
    }
}
