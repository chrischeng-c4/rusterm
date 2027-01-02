//! Which passes walk the processes (#453): not for a transcript that only
//! grew, and at once for all that can change what a tab has.

use std::fs;
use std::io::Write;
use std::sync::atomic::AtomicI64;

use super::tests::{info, listed, scratch, slot, value};
use super::*;

/// How long a test looks for what must happen.
const LIMIT: Duration = Duration::from_secs(30);

/// The sessions folder, with a transcript beside it for `a` and for `b`.
struct World {
    base: PathBuf,
    /// Those that run, beside the shells 100 and 200.
    running: Arc<Mutex<Vec<(u32, u32)>>>,
    /// When the process 101 started, or 0 for one that has ended.
    started: Arc<AtomicI64>,
    scanner: Scanner,
    a: Slot,
    b: Slot,
}

impl World {
    fn new(label: &str) -> Self {
        let base = scratch(label);
        fs::create_dir_all(base.join("sessions")).unwrap();
        fs::create_dir_all(base.join("projects/p")).unwrap();
        let running = Arc::new(Mutex::new(vec![(101, 100)]));
        let table: Table = {
            let running = Arc::clone(&running);
            Arc::new(move || {
                let mut all = vec![(100, 1), (200, 1)];
                all.extend(running.lock().unwrap().iter());
                all
            })
        };
        let started = Arc::new(AtomicI64::new(1));
        let shells = listed(&[(1, 100, None), (2, 200, None)]);
        let mut scanner = Scanner::new(shells, table);
        scanner.set_dir(base.join("sessions"));
        scanner.set_names(Arc::new(|pid| {
            claude_session::process_name(pid)
                .or_else(|| matches!(pid, 100 | 200).then(|| b"zsh".to_vec()))
        }));
        let at = Arc::clone(&started);
        scanner.starts = Arc::new(move |pid| match pid {
            101 => Some(at.load(Ordering::SeqCst)).filter(|&start| start > 0),
            _ => Some(1),
        });
        // Only what changed makes these walk.
        scanner.rewalk = Duration::from_secs(600);
        let (a, b) = (slot(None), slot(None));
        scanner.register(1, Arc::clone(&a));
        scanner.register(2, Arc::clone(&b));
        let world = Self {
            base,
            running,
            started,
            scanner,
            a,
            b,
        };
        world.file(101, "a");
        world.say("a", r#"{"type":"assistant"}"#);
        world.say("b", r#"{"type":"assistant"}"#);
        world
    }

    fn file(&self, pid: u32, id: &str) {
        let path = self.base.join(format!("sessions/{pid}.json"));
        fs::write(path, format!(r#"{{"sessionId":"{id}"}}"#)).unwrap();
    }

    fn say(&self, id: &str, line: &str) {
        let path = self.base.join(format!("projects/p/{id}.jsonl"));
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(file, "{line}").unwrap();
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[test]
fn a_transcript_that_only_grows_makes_no_walk_before_the_period() {
    let world = World::new("walks-grows");
    world.scanner.scan();
    assert_eq!(value(&world.a), Some(info("a", None)));
    for _ in 0..3 {
        world.say("a", r#"{"type":"user"}"#);
        world.scanner.scan();
        world.say("a", r#"{"type":"assistant"}"#);
        world.scanner.periodic();
    }
    assert_eq!(world.scanner.walks(), 1);
}

#[test]
fn a_move_written_to_a_transcript_is_followed_at_once() {
    let world = World::new("walks-move");
    world.scanner.scan();
    world.say("a", r#"{"type":"continued-in","continuedInSessionId":"b"}"#);
    assert_eq!(world.scanner.scan(), vec![1]);
    assert_eq!(value(&world.a).map(|info| info.id), Some("b".to_owned()));
    assert_eq!(world.scanner.walks(), 2);
}

#[test]
fn a_claude_that_ended_and_left_its_file_is_seen_at_once() {
    let world = World::new("walks-ended");
    world.scanner.scan();
    world.running.lock().unwrap().clear();
    world.started.store(0, Ordering::SeqCst);
    assert_eq!(world.scanner.periodic(), vec![1]);
    assert_eq!(value(&world.a), None);
    // And only once.
    world.scanner.periodic();
    world.scanner.scan();
    assert_eq!(world.scanner.walks(), 2);
}

#[test]
fn another_process_with_the_id_of_a_claude_is_looked_at_again() {
    let world = World::new("walks-reused");
    world.scanner.scan();
    world.started.store(2, Ordering::SeqCst);
    world.scanner.scan();
    assert_eq!(world.scanner.walks(), 2);
    world.scanner.scan();
    assert_eq!(world.scanner.walks(), 2);
}

/// What only a walk can see, as a `claude attach`: a process that joins a tree
/// and writes no file. Each wake of a working agent must not push it back.
#[test]
fn a_new_process_is_seen_after_the_period_while_others_work() {
    let mut world = World::new("walks-period");
    let period = Duration::from_millis(400);
    world.scanner.rewalk = period;
    world.file(201, "b");
    // The period counts from the walk of the first scan.
    let first = Instant::now();
    world.scanner.scan();
    assert_eq!(value(&world.b), None);
    world.running.lock().unwrap().push((201, 200));
    let began = Instant::now();
    while value(&world.b).is_none() {
        assert!(began.elapsed() < LIMIT, "the wakes push it back");
        world.say("a", r#"{"type":"assistant"}"#);
        world.scanner.scan();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(first.elapsed() >= period, "seen before the period");
    assert_eq!(world.scanner.walks(), 2);
}

/// Asks as the timer does, with no wake, while the agent of `a` goes on, until
/// `done`. That has to be a period after `walked`, just before the last walk,
/// and not before.
fn seen_by_the_timer(world: &World, period: Duration, walked: Instant, done: impl Fn() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < LIMIT, "only a wake would see it");
        world.say("a", r#"{"type":"assistant"}"#);
        world.scanner.periodic();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(walked.elapsed() >= period, "seen before the period");
}

/// The wake of the tab came before the process was there, and none comes
/// after: a tab that is not shown wakes the window once.
#[test]
fn a_new_process_is_seen_by_the_timer_while_others_work() {
    let mut world = World::new("walks-timer-start");
    let period = Duration::from_millis(400);
    world.scanner.rewalk = period;
    world.file(201, "b");
    let first = Instant::now();
    world.scanner.scan();
    assert_eq!(value(&world.b), None);
    world.running.lock().unwrap().push((201, 200));
    seen_by_the_timer(&world, period, first, || value(&world.b).is_some());
    assert_eq!(world.scanner.walks(), 2);
}

/// As the end of a `claude attach`: what left the tree runs on and no file
/// changes, so the tab would resume the conversation that it no longer has.
#[test]
fn a_process_that_left_a_tree_is_seen_by_the_timer_while_others_work() {
    let mut world = World::new("walks-timer-end");
    let period = Duration::from_millis(400);
    world.scanner.rewalk = period;
    world.file(201, "b");
    world.running.lock().unwrap().push((201, 200));
    let first = Instant::now();
    world.scanner.scan();
    assert_eq!(value(&world.b), Some(info("b", None)));
    world.running.lock().unwrap().retain(|&(pid, _)| pid != 201);
    seen_by_the_timer(&world, period, first, || value(&world.b).is_none());
    assert_eq!(world.scanner.walks(), 2);
}
