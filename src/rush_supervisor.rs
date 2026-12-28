// Runs on the single RushBridge polling thread, never on the UI or PTY threads.
use super::*;
use crate::build_info::{ask_revision, limit, Late};
#[cfg(test)]
use crate::build_info::{revision, TEST_LIMIT};
use crate::old_rush::locked;
use serde_json::{json, Value};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ExitStatus};

/// How often the versions are compared.
const COMPARE: Duration = Duration::from_secs(30);
/// How soon a program that did not answer in time is asked again. The wait
/// doubles while it stays silent.
const ASK_AGAIN: Duration = Duration::from_secs(2);
/// How many waits are shorter than [`COMPARE`]: 2, 4, 8 and 16 s.
const SHORT_WAITS: u32 = 4;
/// How long one poll works on a handover. The next one goes on with the rest.
const STEP: Duration = Duration::from_secs(5);
/// How long a new daemon gets until it is ready. It waits as long for
/// `activate` before it ends itself.
const READY: Duration = Duration::from_secs(10);
/// How long nobody has the lock until its owner counts as ended. The daemon
/// gives another one back a moment later.
const FREE: Duration = Duration::from_secs(1);
/// How long a step is shown as "Update pending" while no daemon answers.
const PENDING: Duration = Duration::from_secs(30);
/// When a handover that was late is tried again, from the end of the last try.
/// The last wait repeats.
const PAUSES: [Duration; 3] = [
    Duration::from_secs(60),
    Duration::from_secs(600),
    Duration::from_secs(3600),
];

/// The time. A test puts it ahead with [`AHEAD`] in place of waiting.
fn now() -> Instant {
    #[cfg(test)]
    return Instant::now() + AHEAD.get();
    #[cfg(not(test))]
    Instant::now()
}
/// Whether the time of a step is over. With [`HELD`] it is over when that file
/// is there, and not before, so that a test does not depend on the machine.
fn over(until: Instant) -> bool {
    #[cfg(test)]
    if let Some(held) = HELD.with_borrow(Clone::clone) {
        return held.exists();
    }
    now() >= until
}
#[cfg(test)]
thread_local! {
    static AHEAD: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
    static HELD: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    /// A new daemon that answers that its state is wrong ends before the same
    /// look sees whether it has ended (#386).
    static ENDS_IN_THE_LOOK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Default)]
pub(super) struct Supervisor {
    pub(super) active_id: String,
    check: Option<Instant>,
    /// How long after `check` the next one comes.
    wait: Duration,
    /// How many times in a row a program did not answer in time.
    late: u32,
    state: String,
    /// The commit that failed. The record can be missing, on a full disk.
    failed: Option<String>,
    handover: Option<Handover>,
    /// The commit that was late, how many times, and when the last try ended.
    tries: Option<(String, usize, Instant)>,
}
/// Asks the daemon to do `op`, and returns its yes or no. Without an answer, or
/// with one that breaks off (`None`), it can have done it.
fn ask(dir: &Path, op: &str, pid: u32) -> Option<bool> {
    match rpc_roundtrip(dir, &json!({"op":op,"pid":pid})) {
        Ok(line) => serde_json::from_str::<Value>(&line)
            .ok()
            .map(|v| v["ok"] == true),
        // Nobody was there to take it.
        Err(err) => matches!(
            err.kind(),
            io::ErrorKind::NotFound
                | io::ErrorKind::ConnectionRefused
                | io::ErrorKind::PermissionDenied
        )
        .then_some(false),
    }
}
fn rpc(dir: &Path, op: &str, pid: u32) -> bool {
    ask(dir, op, pid) == Some(true)
}

/// A daemon that a handover started. When it is dropped, it goes on by itself,
/// or is stopped if it cannot have admitted work.
struct Started {
    child: Child,
    idle: bool,
}
impl Started {
    fn new(dir: &Path, program: &Path, candidate: bool) -> Option<Self> {
        let mut command = Command::new(program);
        command
            .arg("--daemon")
            .args(candidate.then_some("--candidate"))
            .arg("--dir")
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::open_files::restore(&mut command);
        match command.spawn() {
            // Only a candidate waits for a word before it takes work.
            Ok(child) => Some(Self {
                child,
                idle: candidate,
            }),
            Err(err) => {
                eprintln!("{CLI}: cannot start {}: {err}", program.display());
                None
            }
        }
    }
    fn ended(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }
}
impl Drop for Started {
    fn drop(&mut self) {
        if self.idle {
            let _ = self.child.kill();
            let _ = self.child.wait();
        } else if self.ended().is_none() {
            // Wait for it on a thread of its own, so that it leaves no zombie.
            let pid = self.child.id() as libc::pid_t;
            thread::spawn(move || {
                // SAFETY: a child of this process that nobody else waits for.
                unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }
            });
        }
    }
}

/// One daemon takes the place of another (docs/rush-upgrade.md). This can take
/// many polls. Until it is over, nobody else may start a daemon.
struct Handover {
    program: PathBuf,
    old: String,
    new: String,
    old_pid: u32,
    /// When the step began.
    since: Instant,
    step: Step,
}
enum Step {
    /// The old daemon ends. `sure` when it said so, `free` since nobody has its
    /// lock, and `gone` since it was found to have ended.
    Ends {
        sure: bool,
        free: Option<Instant>,
        gone: Option<Instant>,
    },
    /// The new one gets ready. `no` is what is wrong with its last answer.
    Starts {
        daemon: Started,
        no: Option<&'static str>,
    },
    /// The old version starts again, because the new one was late or `failed`.
    Returns {
        daemon: Option<Started>,
        failed: Option<String>,
    },
}
/// What the end of a new daemon says against it. Another signal than that of a
/// crash comes from outside, for example when the Mac shuts down.
fn fault(status: ExitStatus) -> Option<String> {
    let own = match status.signal() {
        Some(signal) => matches!(
            signal,
            libc::SIGABRT
                | libc::SIGSEGV
                | libc::SIGBUS
                | libc::SIGILL
                | libc::SIGTRAP
                | libc::SIGFPE
                | libc::SIGSYS
        ),
        None => !status.success(),
    };
    own.then(|| status.to_string())
}
/// How a handover ended.
enum End {
    Synced,
    /// The old daemon goes on, or somebody else started one.
    NotNow,
    Late {
        restored: bool,
    },
    Failed {
        restored: bool,
    },
}
impl Handover {
    fn to(&mut self, step: Step) -> Option<End> {
        self.since = now();
        self.step = step;
        None
    }
    /// Starts the old version again.
    fn go_back(&mut self, dir: &Path, failed: Option<String>) -> Option<End> {
        self.note(dir, failed.as_deref(), false);
        // The new one has to be gone first: it holds the lock.
        self.to(Step::Returns {
            daemon: None,
            failed,
        });
        if let Step::Returns { daemon, .. } = &mut self.step {
            *daemon = Started::new(dir, &self.program.with_extension("previous"), false);
        }
        None
    }
    /// Writes down why the new one is not tried again. Older versions read the
    /// line up to the first comma.
    fn note(&self, dir: &Path, failed: Option<&str>, restored: bool) {
        let (new, old) = (&self.new, &self.old);
        if let Some(reason) = failed {
            let line =
                format!("Failed {new}, rollback {old}, restored={restored}, reason={reason}\n");
            let _ = fs::write(dir.join("upgrade-error"), line);
        }
    }
    /// Goes on with what is ready, or returns how it ended.
    fn look(&mut self, dir: &Path) -> Option<End> {
        let seen = fetch_status(dir).ok().filter(|s| s.ok);
        match &mut self.step {
            Step::Ends { sure, free, gone } => {
                // Somebody else serves. The old one can still answer while it ends.
                if seen.is_some_and(|s| s.daemon_pid != self.old_pid) {
                    return Some(End::NotNow);
                }
                // Its files go before its locks, so only its end counts.
                // SAFETY: signal 0 only asks whether the process is there.
                let there = unsafe { libc::kill(self.old_pid as libc::pid_t, 0) } == 0
                    || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
                // Its number can have gone to another process. Without the lock
                // file nobody knows, and then it can be the old one.
                *free = (dir.join("daemon.lock").exists() && !locked(dir))
                    .then(|| free.unwrap_or_else(Instant::now));
                if there && free.is_none_or(|t| t.elapsed() < FREE) {
                    // One that says yes to this was not told to stop, or did not agree.
                    let goes_on = !*sure && rpc(dir, "cancel_upgrade", self.old_pid);
                    return goes_on.then_some(End::NotNow);
                }
                // Nobody serves now, and the old version could.
                let gone = *gone.get_or_insert_with(now);
                // This can be long after the last look at the program.
                let ready = match ask_revision(&self.program) {
                    Err(Late) if !over(gone + limit(STEP)) => return None,
                    Ok(Some(commit)) if commit == self.new => {
                        Started::new(dir, &self.program, true)
                    }
                    _ => None,
                };
                match ready {
                    Some(daemon) => self.to(Step::Starts { daemon, no: None }),
                    // It was not tried, so nothing is known about it.
                    None => self.go_back(dir, None),
                }
            }
            Step::Starts { daemon, no } => {
                let id = daemon.child.id();
                let mine = |s: &TelemetrySnapshot| s.daemon_pid == id;
                #[cfg(test)]
                if ENDS_IN_THE_LOOK.get() && seen.as_ref().is_some_and(|s| mine(s) && !s.state_ok) {
                    let _ = daemon.child.wait();
                }
                // What it answered counts before its end: both can be in this look.
                let answer = seen.as_ref().filter(|s| mine(s));
                let fits =
                    |s: &TelemetrySnapshot| s.state_ok && s.build["build_id"] == self.new.as_str();
                if let Some(s) = answer.filter(|s| s.candidate) {
                    *no = (!fits(s)).then_some("its state or its commit is wrong");
                }
                if let Some(status) = daemon.ended() {
                    // It ends with 0 when nobody wants it in time, and when
                    // another daemon has the folder.
                    if seen.is_some_and(|s| !mine(&s)) {
                        return Some(End::NotNow);
                    }
                    let failed = fault(status).or_else(|| no.map(str::to_owned));
                    return self.go_back(dir, failed);
                }
                if let Some(s) = seen.filter(mine) {
                    let fits = fits(&s);
                    if !s.candidate {
                        daemon.idle = false;
                        return Some(if fits { End::Synced } else { End::NotNow });
                    }
                    if fits {
                        // From here on it can have work, unless it says no. Without
                        // an answer it is asked again only after a status that
                        // still calls it a candidate, never blindly.
                        let idle = std::mem::replace(&mut daemon.idle, false);
                        match ask(dir, "activate", s.daemon_pid) {
                            Some(true) => return Some(End::Synced),
                            Some(false) => daemon.idle = idle,
                            None => {}
                        }
                    }
                }
                if daemon.idle && over(self.since + limit(READY)) {
                    let failed = no.map(str::to_owned);
                    return self.go_back(dir, failed);
                }
                None
            }
            Step::Returns { daemon, failed } => {
                let ended = daemon.as_mut().is_none_or(|d| d.ended().is_some());
                if seen.is_none() && !ended {
                    return None;
                }
                let id = daemon.as_ref().map(|d| d.child.id());
                if failed.is_none() && seen.as_ref().is_some_and(|s| Some(s.daemon_pid) != id) {
                    return Some(End::NotNow);
                }
                let restored = seen.is_some_and(|s| s.build["build_id"] == self.old.as_str());
                let failed = failed.take();
                self.note(dir, failed.as_deref(), restored);
                Some(match failed {
                    Some(_) => End::Failed { restored },
                    None => End::Late { restored },
                })
            }
        }
    }
}
impl Supervisor {
    /// Whether a handover goes on with the next poll.
    pub(super) fn hands_over(&self) -> bool {
        self.handover.is_some()
    }
    pub(super) fn tick(&mut self, dir: &Path, program: &Path, s: &TelemetrySnapshot) -> String {
        if self.hands_over() {
            self.state = self.go_on(dir).into();
            return self.state.clone();
        }
        if !s.ok {
            return "Unavailable".into();
        }
        if s.build["protocol_version"] != 2 {
            return "Restart required".into();
        }
        if !s.state_ok {
            return "Mismatch".into();
        }
        if s.build["build_id"] == self.active_id.as_str()
            && self.check.is_some_and(|t| now() < t + self.wait)
        {
            return self.state.clone();
        }
        let id = s.build["build_id"].as_str().unwrap_or_default();
        let known = self.active_id == id && !self.state.is_empty();
        if self.active_id != id {
            self.late = 0;
        }
        self.active_id = id.into();
        self.check = Some(now());
        match self.check_build(dir, program, s) {
            Ok(state) => {
                self.state = state.into();
                self.wait = COMPARE;
                self.late = 0;
            }
            // No answer is no state: what was known about this daemon still
            // holds, until all the short waits have passed without one.
            Err(Late) => {
                if !known || self.late == SHORT_WAITS {
                    self.state = "Unavailable".into();
                }
                self.wait = (ASK_AGAIN * 2u32.pow(self.late)).min(COMPARE);
                self.late = (self.late + 1).min(SHORT_WAITS);
            }
        }
        self.state.clone()
    }
    /// The state of the daemon, or `Late` when a program did not say in time
    /// which version it is.
    fn check_build(
        &mut self,
        dir: &Path,
        program: &Path,
        s: &TelemetrySnapshot,
    ) -> Result<&'static str, Late> {
        let Some(old) = s.build["build_id"].as_str() else {
            return Ok("Restart required");
        };
        let Some(new) = ask_revision(program)? else {
            return Ok("Unavailable");
        };
        let manifest = fs::read_to_string(program.with_extension("sha")).ok();
        let expected = manifest
            .as_deref()
            .map(str::trim)
            .or(option_env!(crate::names::var!("RUSH_SHA")));
        if expected.is_some_and(|id| id != new) || !s.state_ok {
            return Ok("Mismatch");
        }
        if old == new {
            return Ok(if new.ends_with("-dirty") {
                "Mismatch"
            } else {
                "Synced"
            });
        }
        // Versions up to 0.8.1 gave no reason, and wrote the same when it was only late.
        if self.failed.as_ref() == Some(&new)
            || fs::read_to_string(dir.join("upgrade-error"))
                .is_ok_and(|s| s.starts_with(&format!("Failed {new},")) && s.contains(", reason="))
        {
            return Ok("Mismatch");
        }
        let previous = program.with_extension("previous");
        if expected.is_none()
            || new.ends_with("-dirty")
            || s.build["state_schema_version"] != 1
            || ask_revision(&previous)?.as_deref() != Some(old)
        {
            return Ok("Restart required");
        }
        if self.tries.as_ref().is_some_and(|(commit, n, ended)| {
            *commit == new && now() < *ended + PAUSES[(*n).min(PAUSES.len()) - 1]
        }) {
            return Ok("Update pending");
        }
        let cancel = || rpc(dir, "cancel_upgrade", s.daemon_pid);
        match ask(dir, "prepare_upgrade", s.daemon_pid) {
            Some(true) => {}
            Some(false) => return Ok("Update pending"),
            // It can be prepared, and takes no work then.
            None => {
                cancel();
                return Ok("Update pending");
            }
        }
        let still = ask_revision(program);
        if still.as_ref().map(Option::as_ref) != Ok(Some(&new)) {
            cancel();
            still?;
            return Ok("Update pending");
        }
        let stops = ask(dir, "shutdown_for_upgrade", s.daemon_pid);
        if stops == Some(false) {
            cancel();
            return Ok("Update pending");
        }
        self.handover = Some(Handover {
            program: program.into(),
            old: old.into(),
            new,
            old_pid: s.daemon_pid,
            since: now(),
            step: Step::Ends {
                sure: stops.is_some(),
                free: None,
                gone: None,
            },
        });
        Ok(self.go_on(dir))
    }
    /// Works on the handover for the time of one poll, and returns the state.
    fn go_on(&mut self, dir: &Path) -> &'static str {
        let Some(mut handover) = self.handover.take() else {
            return "Unavailable";
        };
        let until = now() + limit(STEP);
        let end = loop {
            if let Some(end) = handover.look(dir) {
                break end;
            }
            if over(until) {
                let back = matches!(handover.step, Step::Returns { .. });
                let long = now() >= handover.since + PENDING;
                self.handover = Some(handover);
                return if back || long {
                    "Unavailable"
                } else {
                    "Update pending"
                };
            }
            thread::sleep(Duration::from_millis(25));
        };
        self.check = Some(now());
        self.wait = COMPARE;
        let new = handover.new.clone();
        match end {
            End::Synced => {
                self.active_id = new;
                self.tries = None;
                "Synced"
            }
            End::NotNow => "Update pending",
            End::Late { restored } => {
                eprintln!("{CLI}: the handover to rush {new} was late, and is tried again");
                let before = self.tries.take().filter(|(commit, ..)| *commit == new);
                self.tries = Some((new, before.map_or(0, |(_, n, _)| n) + 1, now()));
                if restored {
                    "Update pending"
                } else {
                    "Unavailable"
                }
            }
            End::Failed { restored } => {
                self.failed = Some(new);
                if restored {
                    "Mismatch"
                } else {
                    "Unavailable"
                }
            }
        }
    }
}
/// Starts a daemon and waits until it answers.
#[cfg(test)]
fn start(dir: &Path, path: &Path, sha: &str, candidate: bool) -> bool {
    let mut daemon = Started::new(dir, path, candidate).unwrap();
    daemon.idle = false;
    let until = now() + limit(STEP);
    while !over(until) && daemon.ended().is_none() {
        if fetch_status(dir)
            .is_ok_and(|s| s.daemon_pid == daemon.child.id() && s.build["build_id"] == sha)
        {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }
    false
}
#[cfg(test)]
#[path = "rush_handover_tests.rs"]
mod handover_tests;

#[cfg(test)]
#[test]
fn legacy_never_shuts_down() {
    let s = TelemetrySnapshot {
        ok: true,
        ..Default::default()
    };
    assert_eq!(
        Supervisor::default().tick(Path::new("/nonexistent"), Path::new("/missing"), &s),
        "Restart required"
    );
}

#[cfg(test)]
#[test]
#[ignore = "Requires two distinct, clean Rush v2 binaries"]
fn real_upgrade_and_rollback() {
    let old = PathBuf::from(std::env::var_os("TEST_RUSH_OLD").unwrap());
    let new = PathBuf::from(std::env::var_os("TEST_RUSH_NEW").unwrap());
    check_handoff(&old, &new, Duration::from_millis(10300));
}

/// These tests are about the order of a handover, not about how fast a stand-in
/// gets to run: the limits only end a test that hangs.
#[cfg(test)]
fn no_hurry() {
    HELD.set(None);
    TEST_LIMIT.set(Some(Duration::from_secs(60)));
}

/// Exercise the same supervisor paths on CI without downloading an external build.
#[cfg(test)]
#[test]
fn protocol_handoff_and_rollback() {
    no_hurry();
    let dir = PathBuf::from(format!("/tmp/hv1-bin-{}", std::process::id()));
    DirBuilder::new().mode(0o700).create(&dir).unwrap();
    check_handoff(&stand_in(&dir, "a"), &stand_in(&dir, "b"), Duration::ZERO);
    fs::remove_dir_all(dir).unwrap();
}

/// A rush that does not answer in time says nothing about its version. The app
/// keeps what it knew and asks again soon, not after the usual 30 s.
#[cfg(test)]
#[test]
fn a_rush_that_answers_late_changes_no_state_and_is_asked_again_soon() {
    let dir = PathBuf::from(format!("/tmp/hv1-late-{}", std::process::id()));
    DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let (old, new) = (stand_in(&dir, "a"), stand_in(&dir, "b"));
    let previous = new.with_extension("previous");
    symlink(old, &previous).unwrap();
    fs::write(new.with_extension("sha"), "b".repeat(40)).unwrap();
    // No daemon is there, so an update that is ready stays pending.
    let running = TelemetrySnapshot {
        ok: true,
        state_ok: true,
        build: json!({"build_id":"a".repeat(40),"protocol_version":2,"state_schema_version":1}),
        ..Default::default()
    };
    let usual = || TEST_LIMIT.set(None);

    no_hurry();
    let mut supervisor = Supervisor::default();
    assert_eq!(supervisor.tick(&dir, &new, &running), "Update pending");
    assert_eq!(supervisor.wait, COMPARE);
    for (program, wait) in [(&new, 2), (&previous, 4)] {
        fs::write(beside(program, ".late"), "").unwrap();
        supervisor.check = None;
        usual();
        let state = supervisor.tick(&dir, &new, &running);
        assert_eq!(state, "Update pending", "{} is late", program.display());
        assert_eq!(supervisor.wait, Duration::from_secs(wait));
        fs::remove_file(beside(program, ".late")).unwrap();
        no_hurry();
    }

    // One that never answers is not there for the app: what was known is old
    // after half a minute. An answer in time begins the count again.
    supervisor.check = None;
    assert_eq!(supervisor.tick(&dir, &new, &running), "Update pending");
    fs::write(beside(&new, ".late"), "").unwrap();
    TEST_LIMIT.set(Some(Duration::from_millis(50)));
    for (state, wait) in [
        ("Update pending", 2),
        ("Update pending", 4),
        ("Update pending", 8),
        ("Update pending", 16),
        ("Unavailable", 30),
        ("Unavailable", 30),
    ] {
        supervisor.check = None;
        assert_eq!(supervisor.tick(&dir, &new, &running), state);
        assert_eq!(supervisor.wait, Duration::from_secs(wait));
    }
    // Another daemon was never asked, so its waits begin again.
    let mut other = running.clone();
    other.build["build_id"] = json!("c".repeat(40));
    assert_eq!(supervisor.tick(&dir, &new, &other), "Unavailable");
    assert_eq!(supervisor.wait, ASK_AGAIN);
    fs::remove_file(beside(&new, ".late")).unwrap();

    // Late at the first question: nothing is known yet.
    let mut supervisor = Supervisor::default();
    fs::write(beside(&new, ".late"), "").unwrap();
    usual();
    assert_eq!(supervisor.tick(&dir, &new, &running), "Unavailable");
    fs::remove_file(beside(&new, ".late")).unwrap();
    no_hurry();
    supervisor.check = Instant::now().checked_sub(Duration::from_secs(3));
    assert_eq!(supervisor.tick(&dir, &new, &running), "Update pending");
    fs::remove_dir_all(dir).unwrap();
}

/// The daemon takes no more work once it is prepared. When the new rush is late
/// then, the app has to let the daemon go on.
#[cfg(test)]
#[test]
fn a_rush_that_is_late_after_the_daemon_is_prepared_lets_it_go_on() {
    no_hurry();
    let dir = PathBuf::from(format!("/tmp/hv1-prepared-{}", std::process::id()));
    DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let run = dir.join("run");
    DirBuilder::new().mode(0o700).create(&run).unwrap();
    let (old, new) = (stand_in(&dir, "a"), stand_in(&dir, "b"));
    symlink(&old, new.with_extension("previous")).unwrap();
    fs::write(new.with_extension("sha"), "b".repeat(40)).unwrap();
    assert!(start(&run, &old, &"a".repeat(40), false));
    let running = fetch_status(&run).unwrap();
    // The daemon makes this file when it is prepared, before it says so.
    let name = beside(&new, ".late")
        .into_os_string()
        .into_string()
        .unwrap();
    fs::write(run.join("late-when-prepared"), name).unwrap();

    let mut supervisor = Supervisor::default();
    let until = Instant::now() + Duration::from_secs(60);
    // An answer that is late for another reason ends a turn before that point.
    while !beside(&new, ".was-late").exists() {
        assert!(Instant::now() < until, "never late after the preparation");
        let _ = fs::remove_file(beside(&new, ".late"));
        TEST_LIMIT.set(Some(Duration::from_secs(2)));
        supervisor.check = None;
        supervisor.tick(&run, &new, &running);
    }
    no_hurry();
    // Only a daemon that is still prepared ends for an update.
    let ends = rpc(&run, "shutdown_for_upgrade", running.daemon_pid);
    // This private runtime is created exclusively by the test.
    unsafe {
        libc::kill(running.daemon_pid as _, libc::SIGTERM);
    }
    assert!(!ends, "the daemon still waits for the update");
    assert_eq!(supervisor.state, "Update pending");
    assert!(supervisor.wait < COMPARE);
    fs::remove_dir_all(dir).unwrap();
}

/// The path of a program with `end` behind it.
#[cfg(test)]
fn beside(program: &Path, end: &str) -> PathBuf {
    let mut path = program.as_os_str().to_owned();
    path.push(end);
    path.into()
}

/// A program below `dir` that answers as the Rush of the commit `name` * 40,
/// and too late while there is a file `<program>.late`. It then leaves a file
/// `<program>.was-late`.
#[cfg(test)]
fn stand_in(dir: &Path, name: &str) -> PathBuf {
    let fixture = dir.join("daemon.py");
    fs::write(&fixture, include_str!("../tests/fixtures/rush_daemon.py")).unwrap();
    let exe = dir.join(name);
    let sha = name.repeat(40);
    let info = json!({"git_sha":sha,"version":"0.2.0","dirty":false});
    fs::write(
        &exe,
        format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  [ -e "$0.late" ] && {{ : > "$0.was-late"; exec sleep 5; }}
  echo '{info}'
  exit 0
fi
exec /usr/bin/python3 -I '{}' {sha} "$@"
"#,
            fixture.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    exe
}

/// The copies that the app makes (docs/bundled-rush.md) hand the daemon over:
/// to a new version, and back to the one before.
#[cfg(test)]
#[test]
fn the_copies_of_the_app_hand_the_daemon_over_and_back() {
    no_hurry();
    let dir = PathBuf::from(format!("/tmp/hv1-copies-{}", std::process::id()));
    DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let runtime = dir.join("run");
    DirBuilder::new().mode(0o700).create(&runtime).unwrap();
    let copy = |name: &str| {
        let bytes = fs::read(stand_in(&dir, name)).unwrap();
        let commit = name.repeat(40);
        let bin = dir.join("bin");
        crate::app_rush::install_bytes(&bytes, &bin, &commit, None, &ask_revision).unwrap()
    };
    let status = || fetch_status(&runtime).unwrap();
    assert!(start(&runtime, &copy("a"), &"a".repeat(40), false));
    for name in ["b", "a"] {
        let program = copy(name);
        let before = status();
        let mut supervisor = Supervisor::default();
        // The stand-in is busy when it is asked the first time.
        assert_eq!(
            supervisor.tick(&runtime, &program, &before),
            "Update pending",
            "to {name}"
        );
        supervisor.check = None;
        assert_eq!(
            supervisor.tick(&runtime, &program, &before),
            "Synced",
            "to {name}"
        );
        assert_eq!(status().build["build_id"], name.repeat(40));
    }
    // This private runtime is created exclusively by the test.
    unsafe {
        libc::kill(status().daemon_pid as _, libc::SIGTERM);
    }
    fs::remove_dir_all(dir).unwrap();
}

/// Rush 0.9.1 and older hand over only after 10 s in which no command ran, so
/// their first answer is "busy". From 0.9.2 on only a held or awaited slot and
/// a request on its way are, and the first look can be past "Update pending".
#[cfg(test)]
fn waits_for_quiet(rush: &Path) -> bool {
    let out = Command::new(rush)
        .args(["--version", "--json"])
        .output()
        .unwrap();
    let info: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let version = info["version"].as_str().unwrap();
    let parts: Vec<u32> = version.split('.').map(|n| n.parse().unwrap()).collect();
    parts < vec![0, 9, 2]
}

#[cfg(test)]
fn check_handoff(old: &Path, new: &Path, delay: Duration) {
    let old_id = revision(old).unwrap();
    let id = revision(new).unwrap();
    assert_ne!(old_id, id);
    for fail in [true, false] {
        let dir = PathBuf::from(format!(
            "/tmp/hv1-{}-{fail}-{}",
            std::process::id(),
            delay.as_millis()
        ));
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let program = dir.join("rush");
        symlink(old, dir.join("rush.previous")).unwrap();
        if fail {
            let info = Command::new(new)
                .args(["--version", "--json"])
                .output()
                .unwrap();
            fs::write(
                &program,
                format!(
                    "#!/bin/sh\n[ \"$1\" = --version ] || exit 1\necho '{}'\n",
                    String::from_utf8(info.stdout).unwrap().trim()
                ),
            )
            .unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        } else {
            symlink(new, &program).unwrap();
        }
        fs::write(dir.join("rush.sha"), &id).unwrap();
        assert!(start(&dir, old, &old_id, false));
        set_gate(&dir, 17).unwrap();
        let before = fetch_status(&dir).unwrap();
        let mut probe = Supervisor::default();
        assert_eq!(
            probe.tick(&dir, &program, &TelemetrySnapshot::default()),
            "Unavailable"
        );
        let mut invalid = before.clone();
        invalid.state_ok = false;
        assert_eq!(probe.tick(&dir, &program, &invalid), "Mismatch");
        fs::write(dir.join("rush.sha"), &old_id).unwrap();
        assert_eq!(probe.tick(&dir, &program, &before), "Mismatch");
        fs::write(dir.join("rush.sha"), &id).unwrap();
        let mut sup = Supervisor::default();
        let mut status = sup.tick(&dir, &program, &before);
        if waits_for_quiet(old) {
            assert_eq!(status, "Update pending");
            thread::sleep(delay);
            sup.check = None;
            status = sup.tick(&dir, &program, &before);
        } else {
            let until = Instant::now() + Duration::from_secs(30);
            while status == "Update pending" && Instant::now() < until {
                thread::sleep(Duration::from_millis(100));
                sup.check = None;
                status = sup.tick(&dir, &program, &before);
            }
        }
        let after = fetch_status(&dir).unwrap();
        // This private runtime is created exclusively by the test.
        unsafe {
            libc::kill(after.daemon_pid as _, libc::SIGTERM);
        }
        assert_eq!(status, if fail { "Mismatch" } else { "Synced" });
        assert_ne!(before.daemon_pid, after.daemon_pid);
        assert_eq!(Supervisor::default().tick(&dir, &program, &after), status);
        assert_eq!(
            after.build["build_id"],
            if fail { old_id.as_str() } else { id.as_str() }
        );
        assert_eq!(after.gate_limit, 17);
        assert!(!after.candidate);
        for _ in 0..100 {
            if !dir.join("daemon.pid").exists() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
