//! A handover from one Rush to the next in which something is late (#364). The
//! stand-ins wait for a file and not for a time, so nothing here makes load, and
//! only the step that is meant is late, however slow the machine is.
use super::*;

/// How long a test waits for something that has to come. A real supervisor asks
/// again after 30 s when a daemon was slow to answer.
const COMES: Duration = Duration::from_secs(100);

/// The runtime folder of a daemon `a`, with a program `b` that takes its place.
struct Handover {
    root: PathBuf,
    run: PathBuf,
    program: PathBuf,
    old: TelemetrySnapshot,
}

impl Handover {
    /// The daemon `a` runs and is not busy. `controls` are in place before.
    fn new(name: &str, controls: &[&str]) -> Self {
        let root = PathBuf::from(format!("/tmp/hv2-{name}-{}", std::process::id()));
        Self::in_folder(root.clone(), root.join("run"), controls)
    }

    fn in_folder(root: PathBuf, run: PathBuf, controls: &[&str]) -> Self {
        no_hurry();
        AHEAD.set(Duration::ZERO);
        for dir in [&root, &run] {
            let _ = fs::remove_dir_all(dir);
            DirBuilder::new().mode(0o700).create(dir).unwrap();
        }
        let previous = stand_in(&root, "a");
        // A name that the app takes for a rush.
        let program = root.join("rush-b");
        symlink(stand_in(&root, "b"), &program).unwrap();
        symlink(&previous, program.with_extension("previous")).unwrap();
        fs::write(program.with_extension("sha"), "b".repeat(40)).unwrap();
        let mut this = Self {
            root,
            run,
            program,
            old: TelemetrySnapshot::default(),
        };
        this.set("idle-a");
        this.set("idle-b");
        ensure_daemon(&this.run, &previous);
        let up = |this: &Self| this.status().ok;
        this.comes("the old daemon never answered", up);
        this.old = this.status();
        for control in controls {
            this.set(control);
        }
        this
    }

    fn set(&self, control: &str) {
        fs::write(self.run.join(control), "").unwrap();
    }

    fn unset(&self, control: &str) {
        fs::remove_file(self.run.join(control)).unwrap();
    }

    fn status(&self) -> TelemetrySnapshot {
        fetch_status(&self.run).unwrap_or_default()
    }

    /// The letter of the build that serves, or `-`.
    fn serves(&self) -> String {
        let build = self.status().build;
        build["build_id"].as_str().map_or("-", |id| &id[..1]).into()
    }

    fn comes(&self, what: &str, mut ready: impl FnMut(&Self) -> bool) {
        let until = Instant::now() + COMES;
        while !ready(self) {
            assert!(Instant::now() < until, "{what}; starts: {}", self.starts());
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// What one poll of the bridge does, with the time for the next comparison.
    fn poll(&self, supervisor: &mut Supervisor) -> String {
        let seen = self.status();
        supervisor.check = None;
        supervisor.tick(&self.run, &self.program, &seen)
    }

    /// Polls until the state is `state`.
    fn until(&self, supervisor: &mut Supervisor, state: &str) {
        let until = Instant::now() + COMES;
        loop {
            let found = self.poll(supervisor);
            if found == state {
                return;
            }
            assert!(
                Instant::now() < until,
                "{found}, not {state}; starts: {}; record: {:?}",
                self.starts(),
                self.record()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Polls until `control` holds a stand-in back. Only this is late: every
    /// other step has the time that it needs. Returns the last state.
    fn until_held(&self, supervisor: &mut Supervisor, control: &str) -> String {
        let held = self.run.join(format!("held-{control}"));
        HELD.set(Some(held.clone()));
        // An answer that never comes. One that is slow is asked for again.
        TEST_LIMIT.set(Some(Duration::from_secs(2)));
        let until = Instant::now() + COMES;
        loop {
            let state = self.poll(supervisor);
            if held.exists() {
                return state;
            }
            assert!(
                Instant::now() < until,
                "{control} holds nobody; {state}; starts: {}",
                self.starts()
            );
        }
    }

    fn record(&self) -> Option<String> {
        fs::read_to_string(self.run.join("upgrade-error")).ok()
    }

    /// The daemons that were started, for example `a plain, b candidate`.
    fn starts(&self) -> String {
        let log = fs::read_to_string(self.run.join("starts.log")).unwrap_or_default();
        log.lines().collect::<Vec<_>>().join(", ")
    }
}

impl Drop for Handover {
    fn drop(&mut self) {
        no_hurry();
        // What waits ends when the files that hold it are gone.
        for entry in fs::read_dir(&self.run).into_iter().flatten().flatten() {
            let name = entry.file_name().into_string().unwrap_or_default();
            if name.ends_with("-a") || name.ends_with("-b") {
                let _ = fs::remove_file(entry.path());
            }
        }
        let pid = self.status().daemon_pid;
        if pid > 1 {
            // SAFETY: a daemon that only this test started, in a folder of its own.
            unsafe { libc::kill(pid as _, libc::SIGTERM) };
        }
        for dir in [&self.run, &self.root] {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

#[test]
fn an_old_daemon_that_ends_late_is_waited_for() {
    let handover = Handover::new("old-end", &["slow-end-a"]);
    let mut supervisor = Supervisor::default();
    for _ in 0..2 {
        let state = handover.until_held(&mut supervisor, "slow-end-a");
        assert_eq!(state, "Update pending");
        assert_eq!(handover.record(), None);
    }
    assert_eq!(handover.starts(), "a plain", "it still holds the lock");
    no_hurry();
    handover.unset("slow-end-a");
    handover.until(&mut supervisor, "Synced");
    assert_eq!(handover.starts(), "a plain, b candidate");
    assert_eq!(handover.serves(), "b");
}

/// macOS does not always tell a client that the other end is gone (#280). Such
/// a status question gets no answer, and the next one does. The other limits
/// here are the long ones of `no_hurry`, but the new daemon of the test waits
/// only 10 s for `activate`, so the question has to be asked again before that.
#[test]
fn a_status_question_without_an_answer_is_asked_again_in_the_same_poll() {
    let handover = Handover::new("lost", &["lose-status-b"]);
    let mut supervisor = Supervisor::default();
    assert_eq!(
        handover.poll(&mut supervisor),
        "Synced",
        "starts: {}",
        handover.starts()
    );
    assert!(handover.run.join("held-lose-status-b").exists());
    assert_eq!(handover.starts(), "a plain, b candidate");
    assert_eq!(handover.serves(), "b");
}

/// The number of a process that ended can go to another one, which lives on.
#[test]
fn an_old_daemon_whose_number_went_to_another_process_has_ended() {
    let handover = Handover::new("number", &[]);
    let mut other = Command::new("/bin/sleep").arg("300").spawn().unwrap();
    let number = other.id().to_string();
    fs::write(handover.run.join("other-pid-a"), number).unwrap();
    handover.until(&mut Supervisor::default(), "Synced");
    assert!(other.try_wait().unwrap().is_none());
    other.kill().unwrap();
    other.wait().unwrap();
    assert_eq!(handover.starts(), "a plain, b candidate");
}

/// The daemon removes `daemon.pid` a moment before it gives its locks back.
#[test]
fn the_new_daemon_starts_only_when_the_locks_are_free() {
    let handover = Handover::new("unlock", &["slow-unlock-a"]);
    let mut supervisor = Supervisor::default();
    let state = handover.until_held(&mut supervisor, "slow-unlock-a");
    assert_eq!(state, "Update pending");
    assert_eq!(handover.starts(), "a plain");
    no_hurry();
    handover.unset("slow-unlock-a");
    handover.until(&mut supervisor, "Synced");
    assert_eq!(handover.starts(), "a plain, b candidate");
    assert_eq!(handover.record(), None);
}

/// It never got the request to become active, so it can be stopped. The old one
/// serves meanwhile, and the next start of the app tries again.
#[test]
fn a_new_daemon_that_is_ready_late_is_tried_again_after_the_next_start() {
    let handover = Handover::new("candidate", &["slow-start-b"]);
    let mut supervisor = Supervisor::default();
    handover.until_held(&mut supervisor, "slow-start-b");
    handover.comes("the old daemon never came back", |h| {
        h.poll(&mut supervisor);
        h.serves() == "a"
    });
    handover.until(&mut supervisor, "Update pending");
    assert_eq!(handover.starts(), "a plain, b candidate, a plain");
    assert_eq!(handover.record(), None, "late is no failure");
    no_hurry();
    handover.unset("slow-start-b");
    handover.until(&mut Supervisor::default(), "Synced");
    assert_eq!(handover.serves(), "b");
}

#[test]
fn a_new_daemon_that_gave_up_by_itself_is_tried_again_after_the_next_start() {
    let handover = Handover::new("gave-up", &["exit-0-b"]);
    let mut supervisor = Supervisor::default();
    handover.until(&mut supervisor, "Update pending");
    assert_eq!(handover.starts(), "a plain, b candidate, a plain");
    assert_eq!(handover.serves(), "a");
    assert_eq!(handover.record(), None, "late is no failure");
    handover.unset("exit-0-b");
    handover.until(&mut Supervisor::default(), "Synced");
    assert_eq!(handover.serves(), "b");
}

/// It has become active and does not say so in time. It can have work already.
#[test]
fn a_new_daemon_that_may_be_active_is_not_stopped() {
    let handover = Handover::new("active", &["mute-active-b"]);
    let mut supervisor = Supervisor::default();
    let state = handover.until_held(&mut supervisor, "mute-active-b");
    assert_eq!(state, "Update pending");
    assert_eq!(handover.starts(), "a plain, b candidate");
    no_hurry();
    handover.unset("mute-active-b");
    // It answers a second `activate` with no, as the real one.
    handover.until(&mut supervisor, "Synced");
    assert_eq!(handover.starts(), "a plain, b candidate");
    assert_eq!(handover.record(), None);
}

#[test]
fn an_old_daemon_that_stops_and_does_not_say_so_gets_a_successor() {
    let handover = Handover::new("mute-stop", &["mute-shutdown_for_upgrade-a"]);
    let mut supervisor = Supervisor::default();
    handover.until_held(&mut supervisor, "mute-shutdown_for_upgrade-a");
    no_hurry();
    handover.until(&mut supervisor, "Synced");
    assert_eq!(handover.starts(), "a plain, b candidate");
}

#[test]
fn an_old_daemon_that_never_got_the_stop_goes_on() {
    let handover = Handover::new("drop-stop", &["drop-shutdown_for_upgrade-a"]);
    let mut supervisor = Supervisor::default();
    let state = handover.until_held(&mut supervisor, "drop-shutdown_for_upgrade-a");
    assert_eq!(state, "Update pending");
    no_hurry();
    assert_eq!(handover.status().daemon_pid, handover.old.daemon_pid);
    assert_eq!(handover.starts(), "a plain");
    handover.unset("drop-shutdown_for_upgrade-a");
    handover.until(&mut supervisor, "Synced");
    assert_eq!(handover.starts(), "a plain, b candidate");
}

/// A daemon that is prepared takes no work for 10 s.
#[test]
fn an_old_daemon_that_is_prepared_and_does_not_say_so_is_let_go() {
    let handover = Handover::new("mute-prepare", &["mute-prepare_upgrade-a"]);
    let mut supervisor = Supervisor::default();
    let state = handover.until_held(&mut supervisor, "mute-prepare_upgrade-a");
    assert_eq!(state, "Update pending");
    no_hurry();
    let pid = handover.old.daemon_pid;
    let ends = rpc(&handover.run, "shutdown_for_upgrade", pid);
    assert!(!ends, "the daemon still waits for the update");
}

/// Half an answer is not a no. It can have work, so nobody stops it.
#[test]
fn a_new_daemon_whose_answer_breaks_off_is_not_stopped() {
    let handover = Handover::new("half", &["half-active-b", "mute-active-b"]);
    let mut supervisor = Supervisor::default();
    let state = handover.until_held(&mut supervisor, "mute-active-b");
    assert_eq!(state, "Update pending");
    assert_eq!(handover.starts(), "a plain, b candidate");
    no_hurry();
    handover.unset("half-active-b");
    handover.unset("mute-active-b");
    handover.until(&mut supervisor, "Synced");
    assert_eq!(handover.starts(), "a plain, b candidate");
}

/// Without the file nobody can say who has the lock, and the old one lives.
#[test]
fn an_old_daemon_whose_lock_file_is_gone_is_still_waited_for() {
    let handover = Handover::new("no-lock", &["slow-end-a"]);
    let mut supervisor = Supervisor::default();
    handover.until_held(&mut supervisor, "slow-end-a");
    fs::remove_file(handover.run.join("daemon.lock")).unwrap();
    // Each of them waits 2 s for an answer, so one that is started shows up.
    for _ in 0..5 {
        assert_eq!(handover.poll(&mut supervisor), "Update pending");
    }
    assert_eq!(handover.starts(), "a plain");
    no_hurry();
    handover.unset("slow-end-a");
    handover.until(&mut supervisor, "Synced");
    assert_eq!(handover.starts(), "a plain, b candidate");
}

/// A no to `activate` says nothing about the Rush. It has no work, so it is
/// stopped, and tried again later.
#[test]
fn a_new_daemon_that_refuses_to_become_active_is_only_late() {
    let handover = Handover::new("refuses", &["refuse-active-b"]);
    let mut supervisor = Supervisor::default();
    handover.until_held(&mut supervisor, "refuse-active-b");
    no_hurry();
    handover.until(&mut supervisor, "Update pending");
    handover.comes("the old daemon never came back", |h| {
        h.poll(&mut supervisor);
        h.serves() == "a"
    });
    assert_eq!(handover.record(), None);
    handover.unset("refuse-active-b");
    AHEAD.set(Duration::from_secs(61));
    handover.until(&mut supervisor, "Synced");
    let starts = "a plain, b candidate, a plain, b candidate";
    assert_eq!(handover.starts(), starts);
}

/// Whatever ends it then, it was not wanted because of what it said about
/// itself. It ends with 0 when nobody wants it.
#[test]
fn a_new_daemon_that_is_broken_has_failed_however_it_ends() {
    for controls in [&["bad-state-b"][..], &["bad-state-b", "killed-b"]] {
        let handover = Handover::new("gives-up", controls);
        let mut supervisor = Supervisor::default();
        // Nobody stops it: the time of a step is never over.
        HELD.set(Some(handover.root.join("never")));
        handover.until(&mut supervisor, "Mismatch");
        let record = handover.record().unwrap();
        assert!(record.contains(", reason=its state"), "{record}");
        assert_eq!(handover.starts(), "a plain, b candidate, a plain");
    }
}

/// It says that it is broken and ends before the look is over, so both are in
/// one look (#386). Nothing about this end speaks against it.
#[test]
fn an_answer_counts_before_the_end_that_the_same_look_sees() {
    let handover = Handover::new("same-look", &["bad-state-b", "killed-b"]);
    let mut supervisor = Supervisor::default();
    // Nobody stops it: the time of a step is never over, so one poll does all.
    HELD.set(Some(handover.root.join("never")));
    ENDS_IN_THE_LOOK.set(true);
    let state = handover.poll(&mut supervisor);
    ENDS_IN_THE_LOOK.set(false);
    assert_eq!(state, "Mismatch", "record: {:?}", handover.record());
    let record = handover.record().unwrap();
    assert!(record.contains(", reason=its state"), "{record}");
    assert_eq!(handover.starts(), "a plain, b candidate, a plain");
}

/// The Mac shuts down, or somebody ends it. The Rush is not to blame.
#[test]
fn a_new_daemon_that_is_ended_from_outside_is_only_late() {
    let handover = Handover::new("killed", &["killed-b"]);
    let mut supervisor = Supervisor::default();
    handover.comes("the old daemon never came back", |h| {
        h.poll(&mut supervisor);
        h.starts() == "a plain, b candidate, a plain" && h.serves() == "a"
    });
    assert_eq!(handover.poll(&mut supervisor), "Update pending");
    assert_eq!(handover.record(), None);
    handover.unset("killed-b");
    AHEAD.set(Duration::from_secs(61));
    handover.until(&mut supervisor, "Synced");
}

/// Without a real crash, because macOS keeps a report of each.
#[test]
fn only_a_crash_or_an_exit_code_speaks_against_a_new_daemon() {
    let fault = |raw| super::fault(ExitStatus::from_raw(raw));
    for signal in [
        libc::SIGABRT,
        libc::SIGSEGV,
        libc::SIGBUS,
        libc::SIGILL,
        libc::SIGTRAP,
        libc::SIGFPE,
        libc::SIGSYS,
    ] {
        assert!(fault(signal).is_some(), "{signal}");
    }
    for signal in [
        libc::SIGTERM,
        libc::SIGKILL,
        libc::SIGHUP,
        libc::SIGINT,
        libc::SIGXCPU,
    ] {
        assert_eq!(fault(signal), None, "{signal}");
    }
    assert_eq!(fault(1 << 8).as_deref(), Some("exit status: 1"));
    assert_eq!(fault(0), None);
}

/// The old one is gone and could serve, so nobody waits long for a program that
/// does not say its version. The step before can have taken any time.
#[test]
fn a_new_rush_that_does_not_say_its_version_lets_the_old_one_come_back_soon() {
    let handover = Handover::new("version", &["slow-end-a"]);
    let mut supervisor = Supervisor::default();
    handover.until_held(&mut supervisor, "slow-end-a");
    let late = handover.program.with_file_name("rush-b.late");
    fs::write(&late, "").unwrap();
    // The time to ask is over after the first late answer. Each poll looks once
    // from then on, so the number of polls says how long it waits.
    let was_late = handover.program.with_file_name("rush-b.was-late");
    HELD.set(Some(was_late.clone()));
    handover.unset("slow-end-a");
    while !was_late.exists() {
        handover.poll(&mut supervisor);
    }
    handover.poll(&mut supervisor);
    handover.comes("the old daemon was not started", |h| {
        h.starts() == "a plain, a plain"
    });
    fs::remove_file(&late).unwrap();
    no_hurry();
    AHEAD.set(Duration::from_secs(61));
    handover.until(&mut supervisor, "Synced");
    assert_eq!(handover.record(), None);
}

/// The old one can take long to end. What was wanted then is no longer there,
/// and this says nothing about it.
#[test]
fn a_rush_that_is_installed_during_a_handover_gets_one_of_its_own() {
    let handover = Handover::new("installed", &["slow-end-a"]);
    let mut supervisor = Supervisor::default();
    handover.until_held(&mut supervisor, "slow-end-a");
    no_hurry();
    fs::remove_file(&handover.program).unwrap();
    symlink(stand_in(&handover.root, "c"), &handover.program).unwrap();
    fs::write(handover.program.with_extension("sha"), "c".repeat(40)).unwrap();
    handover.set("idle-c");
    handover.unset("slow-end-a");
    handover.comes("the old daemon never came back", |h| {
        h.poll(&mut supervisor);
        h.serves() == "a"
    });
    AHEAD.set(Duration::from_secs(61));
    handover.until(&mut supervisor, "Synced");
    assert_eq!(handover.record(), None);
    assert_eq!(handover.starts(), "a plain, a plain, c candidate");
}

/// The new Rush is broken, so this stays, also when the old one is slow to
/// come back.
#[test]
fn a_failure_stays_one_when_the_old_daemon_comes_back_late() {
    let handover = Handover::new("late-back", &["exit-1-b", "slow-start-a"]);
    let mut supervisor = Supervisor::default();
    let state = handover.until_held(&mut supervisor, "slow-start-a");
    assert_eq!(state, "Unavailable");
    let record = handover.record().unwrap();
    assert!(record.starts_with(&format!("Failed {},", "b".repeat(40))));
    no_hurry();
    handover.unset("slow-start-a");
    handover.until(&mut supervisor, "Mismatch");
    assert_eq!(handover.serves(), "a");
    assert_eq!(handover.starts(), "a plain, b candidate, a plain");
}

#[test]
fn a_new_daemon_that_is_broken_is_not_tried_again() {
    for broken in ["exit-1-b", "bad-state-b"] {
        let handover = Handover::new(broken, &[broken]);
        let mut supervisor = Supervisor::default();
        // Its time is over when it has given its answer, which is a no.
        HELD.set(Some(handover.run.join(format!("held-{broken}"))));
        handover.until(&mut supervisor, "Mismatch");
        no_hurry();
        handover.unset(broken);
        for supervisor in [&mut supervisor, &mut Supervisor::default()] {
            assert_eq!(handover.poll(supervisor), "Mismatch", "{broken}");
        }
        assert_eq!(handover.starts(), "a plain, b candidate, a plain");
        assert_eq!(handover.serves(), "a");
        let record = handover.record().unwrap();
        let ends = format!("rollback {}, restored=true, reason=", "a".repeat(40));
        assert!(record.contains(&ends), "{record}");
    }
}

/// Nothing says when an old daemon that hangs will end.
#[test]
fn an_old_daemon_that_hangs_is_unavailable_after_half_a_minute() {
    let handover = Handover::new("hangs", &["slow-end-a"]);
    let mut supervisor = Supervisor::default();
    let state = handover.until_held(&mut supervisor, "slow-end-a");
    assert_eq!(state, "Update pending");
    AHEAD.set(Duration::from_secs(31));
    let state = handover.until_held(&mut supervisor, "slow-end-a");
    assert_eq!(state, "Unavailable");
    no_hurry();
    handover.unset("slow-end-a");
    handover.until(&mut supervisor, "Synced");
    assert_eq!(handover.starts(), "a plain, b candidate");
}

/// 1 minute, 10 minutes and then an hour after the end of the try before.
#[test]
fn a_late_handover_is_tried_again_after_longer_and_longer_waits() {
    let handover = Handover::new("again", &["exit-0-b"]);
    let mut supervisor = Supervisor::default();
    let tries = || handover.starts().matches("b candidate").count();
    handover.until(&mut supervisor, "Update pending");
    assert_eq!(tries(), 1);
    for (n, minutes) in [(1, 1), (2, 10), (3, 60), (4, 60)] {
        let wait = Duration::from_secs(minutes * 60);
        let ended = AHEAD.get();
        AHEAD.set(ended + wait / 2);
        assert_eq!(handover.poll(&mut supervisor), "Update pending");
        assert_eq!(tries(), n, "{minutes} min are not over");
        AHEAD.set(ended + wait + Duration::from_secs(1));
        handover.until(&mut supervisor, "Update pending");
        assert_eq!(tries(), n + 1, "after {minutes} min");
        assert_eq!(handover.serves(), "a");
    }
    handover.unset("exit-0-b");
    AHEAD.set(AHEAD.get() + Duration::from_secs(3601));
    handover.until(&mut supervisor, "Synced");
}

/// Versions up to 0.8.1 wrote the same line for late and for failed.
#[test]
fn a_record_without_a_reason_does_not_count() {
    for broken in [false, true] {
        let handover = Handover::new("no-reason", &[]);
        let (new, old) = ("b".repeat(40), "a".repeat(40));
        let line = format!("Failed {new}, rollback {old}, restored=true\n");
        fs::write(handover.run.join("upgrade-error"), line).unwrap();
        if !broken {
            handover.until(&mut Supervisor::default(), "Synced");
            continue;
        }
        handover.set("exit-1-b");
        handover.until(&mut Supervisor::default(), "Mismatch");
        assert!(handover.record().unwrap().contains("reason="));
        // Now it is known, and stays.
        handover.unset("exit-1-b");
        assert_eq!(handover.poll(&mut Supervisor::default()), "Mismatch");
        assert_eq!(handover.starts(), "a plain, b candidate, a plain");
    }
}

/// After a restart of the Mac the wanted Rush starts directly.
#[test]
fn a_daemon_that_works_and_is_the_wanted_one_is_synced_whatever_the_record_says() {
    let handover = Handover::new("works", &[]);
    handover.until(&mut Supervisor::default(), "Synced");
    let (new, old) = ("b".repeat(40), "a".repeat(40));
    let line = format!("Failed {new}, rollback {old}, restored=false, reason=exit status: 1\n");
    fs::write(handover.run.join("upgrade-error"), line).unwrap();
    assert_eq!(handover.poll(&mut Supervisor::default()), "Synced");
}

/// Another program can start a daemon in the folder when the old one is gone.
#[test]
fn a_daemon_of_somebody_else_ends_the_handover() {
    somebody_else_starts_one("other", None);
}

/// The same when the number of the old one belongs to a process that lives.
#[test]
fn a_daemon_of_somebody_else_ends_the_handover_when_the_number_is_used_again() {
    let mut other = Command::new("/bin/sleep").arg("300").spawn().unwrap();
    somebody_else_starts_one("other-number", Some(other.id()));
    other.kill().unwrap();
    other.wait().unwrap();
}

fn somebody_else_starts_one(name: &str, number: Option<u32>) {
    let handover = Handover::new(name, &["slow-end-a"]);
    if let Some(number) = number {
        fs::write(handover.run.join("other-pid-a"), number.to_string()).unwrap();
    }
    let mut supervisor = Supervisor::default();
    handover.until_held(&mut supervisor, "slow-end-a");
    no_hurry();
    handover.unset("slow-end-a");
    handover.comes("the old daemon never ended", |h| {
        !crate::old_rush::locked(&h.run)
    });
    ensure_daemon(&handover.run, &stand_in(&handover.root, "c"));
    handover.comes("the other daemon never came", |h| h.serves() == "c");
    handover.until(&mut supervisor, "Restart required");
    assert_eq!(handover.starts(), "a plain, c plain");
    assert_eq!(handover.record(), None);
}

/// The repair starts a daemon where none answers. During a handover that goes
/// on for longer than one poll, it would take the place of the next one. The old
/// daemon has no socket any more, or the repair would take it for a working one.
#[test]
fn the_repair_starts_no_daemon_during_a_long_handover() {
    let handover = Handover::new("repair", &["slow-unlock-a"]);
    let (told, states) = std::sync::mpsc::channel();
    let bridge = RushBridge::start_with(
        handover.program.clone(),
        RushDirs::under(&handover.run),
        Duration::from_millis(50),
        move |snapshot| {
            let _ = told.send(snapshot.sync_state);
        },
    )
    .unwrap();
    handover.comes("the old daemon was not told to stop", |h| {
        h.run.join("held-slow-unlock-a").exists()
    });
    // More than the time that one poll works on it.
    thread::sleep(Duration::from_secs(7));
    assert_eq!(handover.starts(), "a plain");
    handover.unset("slow-unlock-a");
    handover.comes("the new daemon never came", |h| h.serves() == "b");
    let until = Instant::now() + COMES;
    while states.recv_timeout(until - Instant::now()).unwrap() != "Synced" {}
    drop(bridge);
    assert_eq!(handover.starts(), "a plain, b candidate");
}

/// A handover that hangs holds up nobody: not a new tab, not the status for the
/// window, and not the stop of all tabs, which leaves no new daemon behind.
#[test]
fn nobody_waits_for_a_handover_that_hangs() {
    use crate::daemon::{DaemonState, SpawnSessionRequest, STOP_LIMIT};
    use crate::home::Alone;
    let run = default_dirs().unwrap().daemon;
    for control in ["slow-end-a", "slow-start-b"] {
        let root = PathBuf::from(format!("/tmp/hv2-{control}-{}", std::process::id()));
        let handover = Handover::in_folder(root, run.clone(), &[control]);
        let state = Arc::new(DaemonState::new());
        let new_tab = || {
            let mut options = SpawnOptions::new(&handover.program, "/").args(["--version"]);
            options.alone();
            let request = SpawnSessionRequest::from_options("ws".into(), options, false);
            let asked = Instant::now();
            state.spawn_session(request).unwrap();
            asked.elapsed()
        };
        new_tab();
        let held = format!("held-{control}");
        handover.comes("the handover never began", |h| h.run.join(&held).exists());
        // It hangs for as long as the file is there, so whoever waits for it
        // comes back only after the 300 s of the stand-in.
        assert!(new_tab() < STOP_LIMIT, "{control}: a tab waited");
        state.telemetry_snapshot();
        let asked = Instant::now();
        state.shutdown();
        assert!(asked.elapsed() < STOP_LIMIT, "{control}: the stop waited");
        handover.unset(control);
        // The old one ends, or was started again. The new one was stopped.
        handover.comes("a new daemon was left behind", |h| {
            !crate::old_rush::locked(&h.run) || h.serves() == "a"
        });
        assert!(!handover.starts().contains("b plain"));
    }
}
