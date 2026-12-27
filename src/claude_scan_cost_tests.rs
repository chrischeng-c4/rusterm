//! What the `claude scan` thread costs (#453). Ignored: they measure, on the
//! processes of this Mac and made-up session files and transcripts. Start one
//! at a time, with `--ignored --nocapture`.

use std::fs;
use std::process::{Child, Command, Stdio};
use std::time::UNIX_EPOCH;

use super::*;
use crate::home::Alone;
use crate::thread_cost;

/// The tabs of the window in the issue.
const TABS: usize = 33;
/// Those of them that run Claude Code.
const CLAUDES: usize = 8;
/// Those of them that are at work.
const AT_WORK: usize = 5;

struct Sleepers(Vec<Child>);

impl Drop for Sleepers {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct World {
    base: PathBuf,
    sleepers: Sleepers,
    transcripts: Vec<PathBuf>,
}

fn world(label: &str) -> World {
    let base = super::tests::scratch(label);
    let sessions = base.join("sessions");
    let project = base.join("projects/the-project");
    fs::create_dir_all(&sessions).unwrap();
    fs::create_dir_all(&project).unwrap();
    for other in 0..100 {
        fs::create_dir_all(base.join(format!("projects/other-{other}"))).unwrap();
    }
    let sleepers = Sleepers(
        (0..TABS)
            .map(|_| {
                Command::new("/bin/sleep")
                    .arg("300")
                    .alone()
                    .stdin(Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect(),
    );
    let now = UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
    let line = "{\"type\":\"assistant\",\"message\":{\"content\":\"made up\"}}\n";
    let transcripts = sleepers.0[..CLAUDES]
        .iter()
        .enumerate()
        .map(|(at, child)| {
            let pid = child.id();
            let file = serde_json::json!({
                "pid": pid, "sessionId": format!("made-up-{at}"), "startedAt": now,
                "entrypoint": "cli",
            });
            fs::write(sessions.join(format!("{pid}.json")), file.to_string()).unwrap();
            let path = project.join(format!("made-up-{at}.jsonl"));
            fs::write(&path, line.repeat(2000)).unwrap();
            path
        })
        .collect();
    World {
        base,
        sleepers,
        transcripts,
    }
}

impl World {
    fn shells(&self) -> Shells {
        let shells: HashMap<SessionId, Shell> = (1..)
            .zip(&self.sleepers.0)
            .map(|(id, child)| {
                (
                    id,
                    Shell {
                        pid: child.id(),
                        ended: false,
                    },
                )
            })
            .collect();
        Arc::new(move || Some(shells.clone()))
    }

    fn register(&self, scanner: &Scanner) -> Vec<Slot> {
        (1..=TABS as u64)
            .map(|id| {
                let slot = Slot::default();
                scanner.register_in(id, Arc::clone(&slot), Some(self.base.join("sessions")));
                slot
            })
            .collect()
    }

    fn say(&self, at: usize) {
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&self.transcripts[at])
            .unwrap();
        writeln!(file, "{{\"type\":\"assistant\",\"message\":{{}}}}").unwrap();
    }
}

/// `woken` is whether the tabs of those at work ask for passes, as a tab that
/// is shown does. Without it only the timer does.
fn run(label: &str, at_work: bool, woken: bool) {
    let world = world(label);
    let walks = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&walks);
    let table: Table = Arc::new(move || {
        counted.fetch_add(1, Ordering::SeqCst);
        claude_session::list_pid_ppid()
    });
    let scan = ScanLoop::start_with(PERIOD, world.shells(), table, |_| {}).unwrap();
    let _slots = world.register(scan.scanner());
    scan.request();
    std::thread::sleep(Duration::from_secs(8));
    let before = thread_cost::of_threads("claude scan");
    let walked = walks.load(Ordering::SeqCst);
    let began = Instant::now();
    let time = Duration::from_secs(30);
    let mut round = 0;
    while began.elapsed() < time {
        if at_work {
            (0..AT_WORK).for_each(|at| world.say(at));
            if woken {
                scan.request();
            }
        }
        round += 1;
        std::thread::sleep(Duration::from_millis(200));
    }
    let after = thread_cost::of_threads("claude scan");
    let secs = began.elapsed().as_secs_f64();
    let walked = walks.load(Ordering::SeqCst) - walked;
    println!(
        "claude scan, {label}: user {:.1} ms, system {:.1} ms per minute, {:.0} walks a minute ({round} rounds)",
        (after.0 - before.0).as_secs_f64() * 1000.0 * 60.0 / secs,
        (after.1 - before.1).as_secs_f64() * 1000.0 * 60.0 / secs,
        walked as f64 * 60.0 / secs,
    );
}

#[test]
#[ignore = "a measurement"]
fn cost_with_nobody_at_work() {
    run("cost-idle", false, false);
}

#[test]
#[ignore = "a measurement"]
fn cost_with_five_at_work() {
    run("cost-busy", true, true);
}

#[test]
#[ignore = "a measurement"]
fn cost_with_five_at_work_and_no_wake() {
    run("cost-busy-unwoken", true, false);
}

#[test]
#[ignore = "a measurement"]
fn cost_of_the_parts_of_a_pass() {
    let world = world("cost-parts");
    let scanner = Arc::new(Scanner::new(
        world.shells(),
        Arc::new(claude_session::list_pid_ppid),
    ));
    let _slots = world.register(&scanner);
    scanner.scan();
    let tabs = scanner.tabs();
    let table = claude_session::list_pid_ppid();
    let dir = world.base.join("sessions");
    let mut files = Files::default();
    let pid = world.sleepers.0[0].id();
    let parts = [
        ("processes in the table", None),
        (
            "process table",
            Some(thread_cost::one(50, || {
                claude_session::list_pid_ppid();
            })),
        ),
        (
            "children of the table",
            Some(thread_cost::one(50, || {
                Children::of(&table);
            })),
        ),
        (
            "stamp of the session files",
            Some(thread_cost::one(50, || {
                Scanner::stamp(&tabs);
            })),
        ),
        (
            "session files (kept)",
            Some(thread_cost::one(50, || {
                Folder::load_with(&dir, &mut files);
            })),
        ),
        (
            "arguments of one process",
            Some(thread_cost::one(50, || {
                claude_session::process_args(pid);
            })),
        ),
        (
            "start of one process",
            Some(thread_cost::one(50, || {
                claude_session::process_start(pid);
            })),
        ),
        (
            "a whole pass with a walk",
            Some(thread_cost::one(30, || {
                let state = scanner.state();
                scanner.pass(state, None);
            })),
        ),
        (
            "a periodic pass that finds nothing changed",
            Some(thread_cost::one(30, || {
                scanner.periodic();
            })),
        ),
    ];
    println!("{} processes of this user", table.len());
    for (name, time) in parts {
        if let Some(time) = time {
            println!("{name}: {} µs", time.as_micros());
        }
    }
}
