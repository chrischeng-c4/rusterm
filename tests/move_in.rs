//! The move without a window (docs/rename.md, 4.1 to 4.3.1, 4.7, 4.9, 4.10).
//! Every test has its own home, sockets, process table, clock and stand-in
//! background program: nothing of the Mac's installation is looked at and no
//! process is signalled.

#[path = "support/home.rs"]
mod home;
#[path = "support/start_host.rs"]
mod start_host;

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use home::Alone;
use rusterm::move_in::*;
use rusterm::names;
use rusterm::old_install::{Old, Process, Processes};
use rusterm::old_rush::{OldRush, Stopped};
use serde_json::{json, Value};

const PROFILE: &str = "0123456789abcdef0123456789abcdef";

fn own_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions.
    unsafe { libc::geteuid() }
}

/// The stand-in background program is a thread of this test, so the other end
/// of its socket is this process. No signal is ever sent: `Signals` is a fake.
fn hangard_pid() -> u32 {
    std::process::id()
}

/// Above every process id of macOS.
const fn made(pid: u32) -> u32 {
    200_000 + pid
}

// ----- the world ------------------------------------------------------------

/// What a signal or the hangup of the stop does to a process.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ends {
    AtOnce,
    /// After this long on the clock of the test.
    After(Duration),
    /// Only on `SIGKILL`.
    OnKill,
    Never,
}

/// How the background program takes `Shutdown`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OnStop {
    Accept,
    /// It stops, and its answer is lost.
    NoAnswer,
    /// The request does not arrive: nothing stops.
    Lost,
    Refuse,
}

#[derive(Default)]
struct World {
    processes: Vec<Process>,
    args: HashMap<u32, Vec<String>>,
    programs: HashMap<u32, PathBuf>,
    ends: HashMap<u32, Ends>,
    /// Ends that wait for the clock.
    pending: Vec<(Duration, u32)>,
    unreadable: bool,
    elapsed: Duration,
    killed: Vec<u32>,
    stops_received: usize,
    /// `move.json` as it was when `Shutdown` arrived.
    at_stop: Option<Value>,
    sessions: Vec<Value>,
    layout: Vec<Value>,
    on_stop: Option<OnStop>,
    /// The number of questions that get no answer.
    silent: usize,
    free: u64,
    rush_stops: usize,
    /// The write, sync or rename that fails, counted from now.
    fail_in: Option<usize>,
    /// Why the old rush daemon stays.
    rush_left: Option<String>,
    /// The folder that the stop of the old rush daemon names.
    rush_source: Option<PathBuf>,
    /// The first write after the next stop of the rush daemon fails.
    fail_after_rush_stop: bool,
    /// Run at each sleep of the clock.
    on_sleep: Option<Box<dyn FnMut() + Send>>,
}

impl World {
    fn add(&mut self, pid: u32, ppid: u32, args: &[&str]) -> &mut Process {
        self.args
            .insert(pid, args.iter().map(|a| (*a).to_owned()).collect());
        self.programs.insert(pid, PathBuf::from(args[0]));
        self.processes.retain(|p| p.pid != pid);
        self.processes.push(Process {
            pid,
            ppid,
            pgid: pid,
            sid: pid,
            uid: own_uid(),
            foreground: 0,
            started_us: 1_000_000 + u64::from(pid),
            name: Path::new(args[0])
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        });
        self.processes.last_mut().unwrap()
    }

    fn of(&mut self, pid: u32) -> &mut Process {
        self.processes.iter_mut().find(|p| p.pid == pid).unwrap()
    }

    fn end(&mut self, pid: u32) {
        self.processes.retain(|p| p.pid != pid);
    }

    fn lives(&self, pid: u32) -> bool {
        self.processes.iter().any(|p| p.pid == pid)
    }
}

type Shared = Arc<Mutex<World>>;

struct Machinery(Shared, PathBuf);

impl Machinery {
    fn world(&self) -> MutexGuard<'_, World> {
        self.0.lock().unwrap()
    }
}

impl Processes for Machinery {
    fn list(&self) -> Option<Vec<Process>> {
        let world = self.world();
        (!world.unreadable).then(|| world.processes.clone())
    }
    fn args(&self, pid: u32) -> Option<Vec<String>> {
        self.world().args.get(&pid).cloned()
    }
    fn program(&self, pid: u32) -> Option<PathBuf> {
        self.world().programs.get(&pid).cloned()
    }
    fn pause(&self, time: Duration) {
        self.sleep(time);
    }
}

impl Machine for Machinery {
    fn cwd(&self, _pid: u32) -> Option<PathBuf> {
        Some(self.1.clone())
    }
}

impl Signals for Machinery {
    fn kill(&self, pid: u32) -> io::Result<()> {
        let mut world = self.world();
        world.killed.push(pid);
        if world.ends.get(&pid) != Some(&Ends::Never) {
            world.end(pid);
        }
        Ok(())
    }
}

impl Clock for Machinery {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
    fn sleep(&self, duration: Duration) {
        let hook = {
            let mut world = self.world();
            world.elapsed += duration;
            let now = world.elapsed;
            let due: Vec<u32> = world
                .pending
                .iter()
                .filter(|(at, _)| *at <= now)
                .map(|&(_, pid)| pid)
                .collect();
            world.pending.retain(|(at, _)| *at > now);
            for pid in due {
                world.end(pid);
            }
            world.on_sleep.take()
        };
        if let Some(mut hook) = hook {
            hook();
            self.world().on_sleep = Some(hook);
        }
    }
}

impl Disk for Machinery {
    fn free(&self, _path: &Path) -> Option<u64> {
        Some(self.world().free)
    }
    fn same_volume(&self, _a: &Path, _b: &Path) -> bool {
        true
    }
}

// ----- the scene ------------------------------------------------------------

type Hook = Box<dyn FnMut(&Sim) -> bool + Send>;

#[derive(Clone)]
struct Sim {
    root: PathBuf,
    /// Removes `root` with the last one that has it. The thread that listens
    /// never ends, so it has none.
    _scratch: Option<Arc<Scratch>>,
    world: Shared,
    hooks: Arc<Mutex<Vec<(Step, Edge, Hook)>>>,
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn conversation(n: u32) -> String {
    format!("{n:08}-0000-4000-8000-000000000000")
}

/// The program of the tab with session `n`, and its `claude` in front.
const fn shell(n: u32) -> u32 {
    made(n * 10)
}
const fn claude(n: u32) -> u32 {
    made(n * 10 + 1)
}

impl Sim {
    /// Two workspaces. `first`: a tab with `claude` (conversation 1), a plain
    /// shell, and a pinned tab with `claude` (3). `second`: a saved id (4)
    /// without a running `claude`.
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/mvin-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("s")).unwrap();
        fs::create_dir_all(root.join("home/work")).unwrap();
        let sim = Self {
            _scratch: Some(Arc::new(Scratch(root.clone()))),
            root,
            world: Arc::default(),
            hooks: Arc::default(),
        };
        {
            let mut world = sim.world();
            world.free = u64::MAX;
            // The table of a Mac is never empty.
            world.add(1, 0, &["/sbin/launchd"]).uid = 0;
            let program = sim.hangar_program();
            world.add(hangard_pid(), 1, &[&program, "daemon", "serve"]);
        }
        let folder = sim.work();
        let tab = |id: &str, conv: Option<u32>, pinned: bool| {
            let mut tab = json!({ "tab_id": id, "folder": folder, "pinned": pinned });
            if let Some(conv) = conv {
                tab["claude_session_id"] = conversation(conv).into();
                tab["session_name"] = format!("name-{id}").into();
            }
            tab
        };
        let document = json!({
            "version": 1, "selected": 0, "font_size": 15.0,
            "workspaces": [
                { "name": "first", "folder": folder, "selected": 2, "pinned": true,
                  "tabs": [tab("a", Some(1), false), tab("b", None, false), tab("c", Some(3), true)] },
                { "name": "second", "folder": folder, "selected": 0,
                  "tabs": [tab("d", Some(4), false)] },
            ]
        });
        write(
            &sim.old_file(),
            serde_json::to_vec_pretty(&document).unwrap(),
        );
        sim.run_tab(1, "first", "a", Some(1));
        sim.run_tab(2, "first", "b", None);
        sim.run_tab(3, "first", "c", Some(3));
        sim.run_tab(4, "second", "d", None);
        sim.transcript(4);
        sim.listen();
        sim
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }
    fn home(&self) -> PathBuf {
        self.root.join("home")
    }
    fn work(&self) -> String {
        self.home().join("work").to_string_lossy().into_owned()
    }
    fn support(&self, name: &str) -> PathBuf {
        self.home().join("Library/Application Support").join(name)
    }
    fn old_file(&self) -> PathBuf {
        self.support("hangar").join("workspaces.json")
    }
    fn aside(&self) -> PathBuf {
        self.support("hangar")
            .join("workspaces.json.moved-to-rusterm")
    }
    fn data(&self) -> PathBuf {
        self.support("rusterm")
    }
    fn new_file(&self) -> PathBuf {
        self.data().join("workspaces.json")
    }
    fn state(&self) -> Value {
        read_json(&self.data().join("move.json"))
    }
    fn socket(&self) -> PathBuf {
        self.root
            .join("s")
            .join(format!("hangar-pty-{}.sock", own_uid()))
    }
    fn hangar_program(&self) -> String {
        format!(
            "{}/Applications/Hangar.app/Contents/MacOS/hangar",
            self.home().display()
        )
    }

    fn transcript_path(&self, config: &Path, id: &str) -> PathBuf {
        let project: String = self
            .work()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        config
            .join("projects")
            .join(project)
            .join(format!("{id}.jsonl"))
    }

    fn transcript(&self, conv: u32) {
        let config = self.home().join(".claude");
        write(
            &self.transcript_path(&config, &conversation(conv)),
            "{\"type\":\"user\",\"message\":{\"content\":\"hi\"}}\n",
        );
    }

    fn session_file(&self, pid: u32) -> PathBuf {
        self.home().join(format!(".claude/sessions/{pid}.json"))
    }

    /// A tab of the background program, with `claude` in front when `conv`.
    fn run_tab(&self, n: u32, workspace: &str, tab_id: &str, conv: Option<u32>) {
        let folder = self.work();
        {
            let mut world = self.world();
            world.add(shell(n), hangard_pid(), &["/bin/zsh"]);
            if let Some(conv) = conv {
                world.of(shell(n)).foreground = claude(n);
                let process = world.add(claude(n), shell(n), &["/usr/local/bin/claude"]);
                process.sid = shell(n);
                world.of(claude(n)).foreground = claude(n);
                drop(world);
                write(
                    &self.session_file(claude(n)),
                    json!({ "pid": claude(n), "sessionId": conversation(conv), "cwd": folder })
                        .to_string(),
                );
                self.transcript(conv);
                world = self.world();
            }
            world.sessions.push(json!({
                "id": n, "workspace": workspace, "tab_id": tab_id, "folder": folder,
                "branch": null, "fallback": null, "pid": shell(n), "exit": null,
                "status": null, "user_input_seq": 0
            }));
            let slot = json!({ "tab_id": tab_id, "folder": folder, "live": n });
            match world.layout.iter_mut().find(|w| w["name"] == workspace) {
                Some(found) => found["tabs"].as_array_mut().unwrap().push(slot),
                None => world.layout.push(
                    json!({ "name": workspace, "folder": null, "selected": 0, "tabs": [slot] }),
                ),
            }
        }
    }

    fn listen(&self) {
        let _ = fs::remove_file(self.socket());
        let listener = UnixListener::bind(self.socket()).unwrap();
        let sim = Self {
            _scratch: None,
            ..self.clone()
        };
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let mut line = String::new();
                let _ = BufReader::new(&stream).read_line(&mut line);
                if line.contains(r#""op":"status""#) {
                    let mut world = sim.world();
                    if !world.lives(hangard_pid()) {
                        continue;
                    }
                    if world.silent > 0 {
                        world.silent -= 1;
                        held.push(stream);
                        continue;
                    }
                    let status = json!({
                        "kind": "status", "protocol_version": 1, "daemon_pid": hangard_pid(),
                        "uptime_secs": 1, "sessions": world.sessions,
                        "layout": { "selected": 0, "workspaces": world.layout }
                    });
                    let _ = writeln!(stream, "{status}");
                } else if line.contains(r#""op":"shutdown""#) {
                    let at_stop = fs::read(sim.data().join("move.json"))
                        .ok()
                        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
                    let mut world = sim.world();
                    world.stops_received += 1;
                    world.at_stop = at_stop;
                    let how = world.on_stop.unwrap_or(OnStop::Accept);
                    match how {
                        OnStop::Refuse => {
                            let _ = writeln!(stream, r#"{{"kind":"error","message":"no"}}"#);
                        }
                        OnStop::Lost => {}
                        OnStop::Accept | OnStop::NoAnswer => {
                            if how == OnStop::Accept {
                                let _ = writeln!(stream, r#"{{"kind":"shutdown_ack"}}"#);
                            }
                            drop(world);
                            sim.hang_up();
                            break;
                        }
                    }
                }
            }
        });
    }

    /// The background program ends and its terminals close.
    fn hang_up(&self) {
        let mut world = self.world();
        let listed: Vec<u32> = world.processes.iter().map(|p| p.pid).collect();
        for pid in listed {
            // Only what has a terminal of a tab, and the program itself.
            let in_a_tab = world.processes.iter().any(|p| {
                p.pid == pid && (p.ppid == hangard_pid() || (p.sid != p.pid && p.sid >= made(0)))
            });
            if pid != hangard_pid() && !in_a_tab {
                continue;
            }
            match world.ends.get(&pid).copied().unwrap_or(Ends::AtOnce) {
                Ends::AtOnce => {
                    world.end(pid);
                    let _ = fs::remove_file(self.session_file(pid));
                }
                Ends::After(wait) => {
                    let at = world.elapsed + wait;
                    world.pending.push((at, pid));
                }
                Ends::OnKill | Ends::Never => {}
            }
        }
        let _ = fs::remove_file(self.socket());
    }

    fn at(&self, step: Step, edge: Edge, hook: impl FnMut(&Sim) -> bool + Send + 'static) {
        self.hooks
            .lock()
            .unwrap()
            .push((step, edge, Box::new(hook)));
    }

    fn env(&self) -> Env {
        let old = Old::new(
            &names::NEW,
            &names::OLD,
            false,
            &self.home(),
            &self.root.join("s"),
            own_uid(),
        )
        .unwrap();
        let machine = Arc::new(Machinery(self.world.clone(), self.home().join("work")));
        let rush = self.world.clone();
        let sim = self.clone();
        Env {
            old,
            home: self.home(),
            data: self.data(),
            program: "rusterm".into(),
            daemon_socket: self.root.join("s/new-pty.sock"),
            control_socket: self.root.join("s/new-ctl.sock"),
            tmp: self.root.join("s"),
            machine: machine.clone(),
            signals: machine.clone(),
            clock: machine.clone(),
            disk: machine,
            stop_rush: Arc::new(move || {
                let mut world = rush.lock().unwrap();
                world.rush_stops += 1;
                if std::mem::take(&mut world.fail_after_rush_stop) {
                    world.fail_in = Some(0);
                }
                let stopped = world
                    .rush_left
                    .clone()
                    .map_or(Stopped::Stopped, Stopped::LeftRunning);
                OldRush::restore(stopped, world.rush_source.clone())
            }),
            stops: Arc::new(move |step, edge| {
                let mut hooks = std::mem::take(&mut *sim.hooks.lock().unwrap());
                let mut go = true;
                for (at, side, hook) in &mut hooks {
                    if (*at, *side) == (step, edge) {
                        go &= hook(&sim);
                    }
                }
                sim.hooks.lock().unwrap().extend(hooks);
                go
            }),
            fault: {
                let world = self.world.clone();
                Arc::new(move || {
                    let mut world = world.lock().unwrap();
                    match world.fail_in {
                        Some(0) => {
                            world.fail_in = None;
                            Err(io::Error::other("the disk says no"))
                        }
                        Some(n) => {
                            world.fail_in = Some(n - 1);
                            Ok(())
                        }
                        None => Ok(()),
                    }
                })
            },
            answer_wait: Duration::from_millis(100),
            answer_limit: Duration::from_secs(5),
        }
    }

    fn mover(&self) -> Mover {
        open_released(self).expect("the lock is free")
    }

    /// An old window is opened, and writes a file when there is none.
    fn open_hangar(&self) {
        let program = self.hangar_program();
        self.world().add(made(9000), 1, &[&program]);
        if !self.old_file().exists() {
            write(
                &self.old_file(),
                json!({ "version": 1, "selected": 0, "workspaces": [] }).to_string(),
            );
        }
    }

    fn close_hangar(&self) {
        self.world().end(made(9000));
    }
}

/// Opens a move whose lock was released. While another test of this program
/// starts a child, that child has a copy of every open file until it runs its
/// own program. So a lock that was just released can look held for a moment.
fn open_released(sim: &Sim) -> Result<Mover, OpenError> {
    let mut opened = Mover::open(sim.env());
    for _ in 0..200 {
        if !matches!(opened, Err(OpenError::Busy { .. })) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
        opened = Mover::open(sim.env());
    }
    opened
}

fn silent(_: Progress) {}

/// Presses the button of each screen until there is none.
fn drive(mover: &mut Mover) -> Screen {
    let mut screen = mover.start(&mut silent);
    for _ in 0..4 {
        screen = match screen {
            Screen::Found {
                window: Window::Closed,
                ..
            }
            | Screen::FoundNoTabs { window_open: false } => mover.check(&mut silent),
            Screen::Confirm(_) => mover.confirm(&mut silent),
            other => return other,
        };
    }
    screen
}

fn moved(screen: &Screen) {
    assert!(matches!(screen, Screen::Moved(_)), "{screen:?}");
}

/// Every workspace, tab, pin, order, name and id of the old document is in the
/// new one.
fn assert_all_kept(sim: &Sim, before: &[u8]) {
    let old: Value = serde_json::from_slice(before).unwrap();
    let new = read_json(&sim.new_file());
    assert_eq!(new["version"], 2);
    assert_eq!(new["font_size"], old["font_size"]);
    let spaces = old["workspaces"].as_array().unwrap();
    for (w, space) in spaces.iter().enumerate() {
        let now = &new["workspaces"][w];
        for key in ["name", "folder", "selected", "pinned"] {
            assert_eq!(now[key].as_bool(), space[key].as_bool(), "{key}");
            assert_eq!(now[key].as_str(), space[key].as_str(), "{key}");
            assert_eq!(now[key].as_u64(), space[key].as_u64(), "{key}");
        }
        for (t, tab) in space["tabs"].as_array().unwrap().iter().enumerate() {
            let now = &now["tabs"][t];
            assert_eq!(now["tab_id"], tab["tab_id"]);
            assert_eq!(now["folder"], tab["folder"]);
            assert_eq!(
                now["pinned"].as_bool().unwrap_or(false),
                tab["pinned"].as_bool().unwrap_or(false)
            );
            assert_eq!(now["session_name"], tab["session_name"]);
            assert_eq!(now["waiting_claude_session_id"], tab["claude_session_id"]);
        }
    }
}

/// The bytes of the old file are still there, under one of its names.
fn assert_old_bytes_kept(sim: &Sim, before: &[u8]) {
    let kept = [sim.old_file(), sim.aside()]
        .iter()
        .any(|path| fs::read(path).is_ok_and(|bytes| bytes == before));
    assert!(kept, "the old file is gone or changed");
}

// ----- the normal move ------------------------------------------------------

/// It asks with the old names as the current ones. The commands of the program
/// are not run here: with the new names they would look at the real home folder
/// and the real sockets of whoever runs the tests.
#[test]
fn with_old_values_nothing_is_found() {
    let env = Env::of_this_mac(
        &names::OLD,
        &names::OLD,
        false,
        Path::new("/nonexistent"),
        Path::new("/nonexistent"),
        own_uid(),
    );
    assert!(env.is_none());
}

#[test]
fn the_move_keeps_everything_and_stops_nothing_before_the_confirmation() {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    let mut mover = sim.mover();
    assert_eq!(
        mover.start(&mut silent),
        Screen::Found {
            tabs: 4,
            window: Window::Closed
        }
    );
    let Screen::Confirm(confirm) = mover.check(&mut silent) else {
        panic!("no dialog");
    };
    assert_eq!(confirm.tabs, 4);
    assert!(!confirm.changed);
    assert_eq!(sim.world().stops_received, 0);
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
    assert!(!sim.new_file().exists());

    moved(&mover.confirm(&mut silent));
    assert_all_kept(&sim, &before);
    assert_eq!(fs::read(sim.aside()).unwrap(), before);
    assert!(!sim.old_file().exists());
    let world = sim.world();
    assert_eq!(world.stops_received, 1);
    assert_eq!(world.rush_stops, 1);
    assert!(world.killed.is_empty());
    drop(world);
    assert_eq!(sim.state()["step"], "done");
}

#[test]
fn an_old_rush_daemon_that_stays_is_said_and_does_not_stop_the_move() {
    let sim = Sim::new();
    sim.world().rush_left = Some("busy".into());
    let Screen::Moved(report) = drive(&mut sim.mover()) else {
        panic!("not moved");
    };
    assert_eq!(report.rush_left.as_deref(), Some("busy"));
}

#[test]
fn cancel_changes_nothing() {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    let mut mover = sim.mover();
    mover.start(&mut silent);
    mover.check(&mut silent);
    mover.cancel();
    assert_eq!(sim.world().stops_received, 0);
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
    assert_eq!(sim.state()["step"], "idle");
}

#[test]
fn an_open_window_is_said_and_keeps_the_button_off() {
    let sim = Sim::new();
    sim.open_hangar();
    let mut mover = sim.mover();
    assert_eq!(
        mover.start(&mut silent),
        Screen::Found {
            tabs: 4,
            window: Window::Open
        }
    );
    assert!(matches!(mover.check(&mut silent), Screen::Found { .. }));
    assert_eq!(sim.world().stops_received, 0);
}

#[test]
fn a_late_answer_is_asked_again() {
    let sim = Sim::new();
    sim.world().silent = 3;
    let mut mover = sim.mover();
    assert!(matches!(mover.start(&mut silent), Screen::Found { .. }));
    sim.world().silent = 3;
    assert!(matches!(mover.check(&mut silent), Screen::Confirm(_)));
    sim.at(Step::LastCheck, Edge::Before, |sim| {
        sim.world().silent = 3;
        true
    });
    moved(&mover.confirm(&mut silent));
}

#[test]
fn a_program_that_never_answers_is_not_no_tabs() {
    let sim = Sim::new();
    sim.world().silent = usize::MAX;
    let mut env = sim.env();
    env.answer_limit = Duration::from_millis(300);
    let mut mover = Mover::open(env).unwrap();
    assert_eq!(mover.start(&mut silent), Screen::CannotReach);
    assert_eq!(sim.world().stops_received, 0);
}

#[test]
fn a_session_without_a_tab_becomes_a_new_tab_and_a_tab_without_a_session_stays() {
    let sim = Sim::new();
    sim.run_tab(5, "second", "new", Some(5));
    {
        // Tab `d` has no live session any more.
        let mut world = sim.world();
        world.sessions.retain(|s| s["id"] != 4);
        world.layout[1]["tabs"].as_array_mut().unwrap().remove(0);
        world.end(shell(4));
    }
    let before = fs::read(sim.old_file()).unwrap();
    let mut mover = sim.mover();
    moved(&drive(&mut mover));
    assert_all_kept(&sim, &before);
    let new = read_json(&sim.new_file());
    let added = &new["workspaces"][1]["tabs"][1];
    assert_eq!(added["claude_session_id"], conversation(5));
    assert_eq!(added["waiting_claude_session_id"], conversation(5));
    let kept = &new["workspaces"][1]["tabs"][0];
    assert_eq!(kept["waiting_claude_session_id"], conversation(4));
}

#[test]
fn an_id_that_the_check_replaces_keeps_the_old_one_waiting() {
    let sim = Sim::new();
    sim.transcript(7);
    write(
        &sim.session_file(claude(1)),
        json!({ "pid": claude(1), "sessionId": conversation(7) }).to_string(),
    );
    let mut mover = sim.mover();
    moved(&drive(&mut mover));
    let tab = &read_json(&sim.new_file())["workspaces"][0]["tabs"][0];
    assert_eq!(tab["claude_session_id"], conversation(7));
    assert_eq!(tab["waiting_claude_session_id"], conversation(1));
}

#[test]
fn a_command_with_the_id_of_a_killed_claude_does_not_bring_its_conversation() {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    sim.transcript(7);
    // The Claude that wrote the file is gone, and a later process has its id.
    write(
        &sim.session_file(claude(1)),
        json!({
            "pid": claude(1),
            "sessionId": conversation(7),
            "procStart": "Wed Nov 15 06:13:20 2023",
        })
        .to_string(),
    );
    sim.world().of(claude(1)).started_us = 1_800_000_000_000_000;
    let mut mover = sim.mover();
    moved(&drive(&mut mover));
    assert_all_kept(&sim, &before);
    let new = fs::read_to_string(sim.new_file()).unwrap();
    assert!(!new.contains(&conversation(7)), "{new}");
}

#[test]
fn a_claude_whose_file_has_its_start_brings_its_conversation() {
    let sim = Sim::new();
    sim.transcript(7);
    let started = 1_700_000_000_000_000;
    sim.world().of(claude(1)).started_us = started;
    write(
        &sim.session_file(claude(1)),
        json!({
            "pid": claude(1),
            "sessionId": conversation(7),
            "procStart": rusterm::old_install::ps_time(started),
        })
        .to_string(),
    );
    let mut mover = sim.mover();
    moved(&drive(&mut mover));
    let tab = &read_json(&sim.new_file())["workspaces"][0]["tabs"][0];
    assert_eq!(tab["claude_session_id"], conversation(7));
}

// ----- interruptions --------------------------------------------------------

const STEPS: [Step; 10] = [
    Step::CopyFile,
    Step::Check,
    Step::Confirm,
    Step::CopyProfiles,
    Step::SetAside,
    Step::LastCheck,
    Step::StopSend,
    Step::StopWait,
    Step::StopRush,
    Step::Commit,
];

/// Ends the move at the point, then starts again as a new process would.
fn interrupted(step: Step, edge: Edge, open_in_between: bool) {
    let what = format!("{} {edge:?}, Hangar opened: {open_in_between}", step.name());
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    let done = Arc::new(AtomicUsize::new(0));
    let count = done.clone();
    sim.at(step, edge, move |_| {
        count.fetch_add(1, Ordering::SeqCst) > 0
    });
    drive(&mut sim.mover());
    assert_eq!(done.load(Ordering::SeqCst), 1, "{what}: not reached");
    assert_old_bytes_kept(&sim, &before);

    if open_in_between && !sim.new_file().exists() {
        sim.open_hangar();
        let screen = sim.mover().start(&mut silent);
        assert!(
            !matches!(screen, Screen::Moved(_) | Screen::Normal),
            "{what}: went on beside a window: {screen:?}"
        );
        sim.close_hangar();
    }

    let mut screen = drive(&mut sim.mover());
    if screen == (Screen::HangarOpened { tabs: 0 }) {
        screen = sim.mover().start(&mut silent);
    }
    assert!(
        matches!(screen, Screen::Moved(_) | Screen::Normal),
        "{what}: {screen:?}"
    );
    assert!(sim.world().killed.is_empty(), "{what}");
    assert!(sim.world().stops_received <= 1, "{what}");
    assert_all_kept(&sim, &before);
    // The bytes of the old file are under its set-aside name or in `original/`.
    let in_original = fs::read_dir(sim.data().join("original"))
        .unwrap()
        .any(|entry| fs::read(entry.unwrap().path()).unwrap() == before);
    assert!(in_original, "{what}");
}

#[test]
fn an_interruption_before_each_step_loses_nothing() {
    for step in STEPS {
        interrupted(step, Edge::Before, false);
    }
}

#[test]
fn an_interruption_after_each_step_loses_nothing() {
    for step in STEPS {
        interrupted(step, Edge::After, false);
    }
}

#[test]
fn an_interruption_with_the_old_app_opened_in_between_loses_nothing() {
    for step in STEPS {
        interrupted(step, Edge::Before, true);
        interrupted(step, Edge::After, true);
    }
}

#[test]
fn an_interrupted_restore_is_finished() {
    for edge in [Edge::Before, Edge::After] {
        let sim = Sim::new();
        let before = fs::read(sim.old_file()).unwrap();
        sim.at(Step::LastCheck, Edge::Before, |sim| {
            sim.run_tab(5, "second", "new", None);
            true
        });
        sim.at(Step::Restore, edge, |_| false);
        drive(&mut sim.mover());
        sim.hooks.lock().unwrap().clear();
        sim.mover().start(&mut silent);
        assert_eq!(fs::read(sim.old_file()).unwrap(), before, "{edge:?}");
        assert_eq!(sim.world().stops_received, 0);
    }
}

// ----- the last check (step 9a) ----------------------------------------------

/// Runs the move with a change just before the last check.
fn changed_at_the_last_check(
    change: impl FnMut(&Sim) -> bool + Send + 'static,
) -> (Sim, Screen, Vec<u8>) {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    sim.at(Step::LastCheck, Edge::Before, change);
    let mut mover = sim.mover();
    mover.start(&mut silent);
    mover.check(&mut silent);
    let screen = mover.confirm(&mut silent);
    assert_eq!(sim.world().stops_received, 0);
    assert!(!sim.new_file().exists());
    (sim, screen, before)
}

#[test]
fn a_window_at_the_last_check_keeps_the_file_aside_until_it_ends() {
    let (sim, screen, before) = changed_at_the_last_check(|sim| {
        sim.open_hangar();
        true
    });
    assert_eq!(
        screen,
        Screen::Found {
            tabs: 4,
            window: Window::Open
        }
    );
    assert_eq!(fs::read(sim.aside()).unwrap(), before);
    sim.close_hangar();
    sim.hooks.lock().unwrap().clear();
    let screen = sim.mover().start(&mut silent);
    assert!(matches!(screen, Screen::Found { .. }), "{screen:?}");
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
    // The file that the window wrote is kept beside it.
    let other = fs::read_dir(sim.support("hangar"))
        .unwrap()
        .flatten()
        .any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("workspaces.json.hangar-")
        });
    assert!(other);
}

#[test]
fn another_hangard_at_the_last_check_restores_the_file() {
    let (sim, screen, before) = changed_at_the_last_check(|sim| {
        sim.world().of(hangard_pid()).started_us += 1_000_000;
        true
    });
    assert!(matches!(screen, Screen::Found { .. }), "{screen:?}");
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
}

#[test]
fn a_changed_session_at_the_last_check_restores_the_file() {
    let (sim, screen, before) = changed_at_the_last_check(|sim| {
        sim.run_tab(5, "second", "new", None);
        true
    });
    let Screen::Confirm(confirm) = screen else {
        panic!("{screen:?}");
    };
    assert!(confirm.changed);
    assert_eq!(confirm.tabs, 5);
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
}

#[test]
fn a_changed_id_at_the_last_check_restores_the_file() {
    let (sim, screen, before) = changed_at_the_last_check(|sim| {
        sim.transcript(7);
        write(
            &sim.session_file(claude(1)),
            json!({ "pid": claude(1), "sessionId": conversation(7) }).to_string(),
        );
        true
    });
    assert!(matches!(screen, Screen::Confirm(c) if c.changed));
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
}

#[test]
fn no_answer_at_the_last_check_restores_the_file() {
    let (sim, screen, before) = changed_at_the_last_check(|sim| {
        sim.world().silent = usize::MAX;
        true
    });
    assert!(matches!(screen, Screen::FailedBefore { .. }), "{screen:?}");
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
}

#[test]
fn an_unreadable_process_table_restores_nothing() {
    let (sim, screen, before) = changed_at_the_last_check(|sim| {
        sim.world().unreadable = true;
        true
    });
    assert!(matches!(screen, Screen::FailedBefore { .. }), "{screen:?}");
    assert!(!sim.old_file().exists());
    assert_eq!(fs::read(sim.aside()).unwrap(), before);
}

#[test]
fn a_lost_set_aside_file_is_restored_from_the_copy() {
    let (sim, _, before) = changed_at_the_last_check(|sim| {
        fs::write(sim.aside(), "other").unwrap();
        sim.run_tab(5, "second", "new", None);
        true
    });
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
}

#[test]
fn a_set_aside_name_that_exists_gets_a_number() {
    let sim = Sim::new();
    write(&sim.aside(), "of an earlier move");
    let before = fs::read(sim.old_file()).unwrap();
    moved(&drive(&mut sim.mover()));
    assert_eq!(
        fs::read_to_string(sim.aside()).unwrap(),
        "of an earlier move"
    );
    let second = sim
        .support("hangar")
        .join("workspaces.json.moved-to-rusterm.2");
    assert_eq!(fs::read(second).unwrap(), before);
}

// ----- the stop (step 9b) ----------------------------------------------------

#[test]
fn the_processes_are_on_the_disk_before_the_stop_is_sent() {
    let sim = Sim::new();
    moved(&drive(&mut sim.mover()));
    let state = sim.world().at_stop.clone().expect("move.json at the stop");
    assert_eq!(state["step"], "stop_send");
    let pids: BTreeSet<u64> = state["processes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["pid"].as_u64().unwrap())
        .collect();
    let all = [
        hangard_pid(),
        shell(1),
        claude(1),
        shell(2),
        shell(3),
        claude(3),
        shell(4),
    ];
    assert_eq!(pids, all.into_iter().map(u64::from).collect());
    let first = &state["processes"][0];
    for key in ["pid", "started_us", "started", "kind", "tab", "wait_only"] {
        assert!(!first[key].is_null() || key == "tab", "{key}");
    }
}

#[test]
fn a_failed_write_sends_no_stop() {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    sim.at(Step::StopSend, Edge::Before, |sim| {
        fs::set_permissions(sim.data(), fs::Permissions::from_mode(0o500)).unwrap();
        true
    });
    let screen = drive(&mut sim.mover());
    fs::set_permissions(sim.data(), fs::Permissions::from_mode(0o700)).unwrap();
    // The file is back and `idle` cannot be written: the tabs were not moved.
    assert!(matches!(screen, Screen::FailedBefore { .. }), "{screen:?}");
    assert_eq!(sim.world().stops_received, 0);
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
}

#[test]
fn a_refused_stop_restores_the_file() {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    sim.world().on_stop = Some(OnStop::Refuse);
    let screen = drive(&mut sim.mover());
    assert!(matches!(screen, Screen::FailedBefore { .. }), "{screen:?}");
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
    assert!(sim.world().killed.is_empty());
}

#[test]
fn nothing_is_signalled_before_the_stop_is_accepted() {
    let sim = Sim::new();
    sim.world().on_stop = Some(OnStop::Lost);
    let screen = drive(&mut sim.mover());
    assert_eq!(screen, Screen::StillStopping);
    assert!(sim.world().killed.is_empty());
    // After a crash in the wait the bytes were out: it may be stopping, so the
    // file stays aside and nobody is signalled.
    let before = fs::read(sim.aside()).unwrap();
    let screen = sim.mover().start(&mut silent);
    assert_eq!(screen, Screen::StillStopping);
    assert!(sim.world().killed.is_empty());
    assert!(!sim.old_file().exists());
    assert_eq!(fs::read(sim.aside()).unwrap(), before);
}

#[test]
fn a_lost_answer_still_ends_the_tabs_when_hangard_is_gone() {
    let sim = Sim::new();
    sim.world().on_stop = Some(OnStop::NoAnswer);
    sim.world().ends.insert(shell(2), Ends::OnKill);
    moved(&drive(&mut sim.mover()));
    assert_eq!(sim.world().killed, [shell(2)]);
}

#[test]
fn a_gone_hangard_is_not_the_end_of_the_tabs() {
    let sim = Sim::new();
    sim.world().ends.insert(shell(2), Ends::OnKill);
    // hangard is killed just before the stop: no `Shutdown` arrives.
    sim.at(Step::StopSend, Edge::After, |_| true);
    sim.at(Step::StopWait, Edge::Before, |_| true);
    sim.world().on_stop = Some(OnStop::Lost);
    sim.at(Step::StopWait, Edge::Before, |sim| {
        sim.hang_up();
        true
    });
    moved(&drive(&mut sim.mover()));
    assert_eq!(sim.world().killed, [shell(2)]);
}

#[test]
fn a_foreground_claude_is_recorded_and_waited_for() {
    let sim = Sim::new();
    let wait = Duration::from_secs(5);
    sim.world().ends.insert(claude(1), Ends::After(wait));
    moved(&drive(&mut sim.mover()));
    let world = sim.world();
    assert!(world.killed.is_empty());
    assert!(!world.lives(claude(1)));
    assert!(world.elapsed >= wait);
}

#[test]
fn a_claude_that_needs_time_to_save_is_not_killed() {
    let sim = Sim::new();
    sim.world()
        .ends
        .insert(claude(3), Ends::After(Duration::from_secs(29)));
    moved(&drive(&mut sim.mover()));
    assert!(sim.world().killed.is_empty());
}

#[test]
fn a_tab_that_ignores_sighup_is_killed_after_the_wait() {
    let sim = Sim::new();
    sim.world().ends.insert(shell(2), Ends::OnKill);
    moved(&drive(&mut sim.mover()));
    assert_eq!(sim.world().killed, [shell(2)]);
    assert!(sim.world().elapsed >= Duration::from_secs(30));
}

#[test]
fn a_foreground_job_that_ignores_sighup_is_killed_after_the_wait() {
    let sim = Sim::new();
    sim.world().ends.insert(claude(1), Ends::OnKill);
    moved(&drive(&mut sim.mover()));
    assert_eq!(sim.world().killed, [claude(1)]);
}

#[test]
fn an_unrecorded_process_gets_no_signal() {
    let sim = Sim::new();
    sim.world().ends.insert(shell(1), Ends::OnKill);
    // In the group of the foreground job, and started after the list.
    sim.at(Step::StopWait, Edge::Before, |sim| {
        let mut world = sim.world();
        let late = world.add(made(777), claude(1), &["/bin/sleep"]);
        late.pgid = claude(1);
        late.sid = shell(1);
        world.ends.insert(made(777), Ends::Never);
        true
    });
    moved(&drive(&mut sim.mover()));
    assert_eq!(sim.world().killed, [shell(1)]);
}

#[test]
fn a_background_job_gets_no_signal() {
    let sim = Sim::new();
    {
        let mut world = sim.world();
        let job = world.add(made(777), shell(1), &["/bin/sleep"]);
        job.sid = shell(1);
        world.ends.insert(made(777), Ends::Never);
    }
    moved(&drive(&mut sim.mover()));
    assert!(sim.world().killed.is_empty());
}

#[test]
fn a_background_conversation_is_never_recorded() {
    let sim = Sim::new();
    // By session file, by arguments, and by a parent; all in front.
    {
        let mut world = sim.world();
        for (pid, parent, args) in [
            (made(801), shell(1), vec!["/usr/local/bin/claude"]),
            (
                made(802),
                shell(1),
                vec!["/usr/local/bin/claude", "bg-pty-host"],
            ),
            (made(803), made(802), vec!["/bin/cat"]),
        ] {
            let process = world.add(pid, parent, &args);
            process.sid = shell(1);
            process.pgid = claude(1);
            world.ends.insert(pid, Ends::Never);
        }
    }
    write(
        &sim.session_file(made(801)),
        json!({ "pid": made(801), "sessionId": conversation(9), "kind": "bg" }).to_string(),
    );
    moved(&drive(&mut sim.mover()));
    assert!(sim.world().killed.is_empty());
    let listed = sim.state()["processes"].to_string();
    for pid in [801, 802, 803] {
        assert!(!listed.contains(&made(pid).to_string()), "{pid}");
    }
}

#[test]
fn a_reused_pid_gets_no_signal() {
    let sim = Sim::new();
    sim.world().ends.insert(shell(2), Ends::Never);
    sim.at(Step::StopWait, Edge::Before, |sim| {
        sim.world().of(shell(2)).started_us += 1;
        true
    });
    moved(&drive(&mut sim.mover()));
    assert!(sim.world().killed.is_empty());
}

#[test]
fn a_process_of_another_user_gets_no_signal() {
    let sim = Sim::new();
    sim.world().of(claude(1)).uid = own_uid() + 1;
    sim.world().ends.insert(claude(1), Ends::OnKill);
    assert_eq!(drive(&mut sim.mover()), Screen::StillStopping);
    assert!(sim.world().killed.is_empty());
}

#[test]
fn an_unreadable_process_is_only_waited_for() {
    let sim = Sim::new();
    sim.world().args.remove(&claude(1));
    sim.world().ends.insert(claude(1), Ends::OnKill);
    assert_eq!(drive(&mut sim.mover()), Screen::StillStopping);
    assert!(sim.world().killed.is_empty());
    // "Check again" goes on when it has ended.
    sim.world().end(claude(1));
    moved(&sim.mover().start(&mut silent));
}

#[test]
fn a_process_that_outlives_sigkill_shows_still_stopping() {
    let sim = Sim::new();
    sim.world().ends.insert(shell(2), Ends::Never);
    assert_eq!(drive(&mut sim.mover()), Screen::StillStopping);
    assert_eq!(sim.world().killed, [shell(2)]);
    assert!(sim.world().elapsed >= Duration::from_secs(35));
    assert!(!sim.new_file().exists());
    assert!(!sim.old_file().exists());
    sim.world().end(shell(2));
    moved(&sim.mover().start(&mut silent));
}

#[test]
fn after_a_crash_a_new_hangard_is_not_taken_for_the_old_one() {
    let sim = Sim::new();
    sim.at(Step::StopWait, Edge::Before, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    // Another hangard has the same id and answers.
    {
        let mut world = sim.world();
        let program = sim.hangar_program();
        world
            .add(hangard_pid(), 1, &[&program, "daemon", "serve"])
            .started_us = 5;
        world.sessions.clear();
        world.layout.clear();
    }
    sim.listen();
    let screen = sim.mover().start(&mut silent);
    assert!(sim.world().killed.is_empty());
    assert_eq!(screen, Screen::HangarOpened { tabs: 0 });
}

#[test]
fn a_crash_during_the_wait_ends_the_same_processes_later() {
    let sim = Sim::new();
    sim.world().ends.insert(shell(2), Ends::OnKill);
    sim.at(Step::StopWait, Edge::Before, |_| false);
    drive(&mut sim.mover());
    assert!(sim.world().killed.is_empty());
    sim.hooks.lock().unwrap().clear();
    moved(&sim.mover().start(&mut silent));
    assert_eq!(sim.world().killed, [shell(2)]);
    assert_eq!(sim.world().stops_received, 1);
}

// ----- the commit (step 11) --------------------------------------------------

#[test]
fn the_commit_fails_when_the_file_exists() {
    let sim = Sim::new();
    sim.at(Step::Commit, Edge::Before, |sim| {
        write(&sim.new_file(), "not ours");
        true
    });
    assert_eq!(drive(&mut sim.mover()), Screen::OwnFileAppeared);
    assert_eq!(fs::read_to_string(sim.new_file()).unwrap(), "not ours");
    assert!(sim.data().join("incoming/workspaces.json").exists());
    fs::remove_file(sim.new_file()).unwrap();
    sim.hooks.lock().unwrap().clear();
    moved(&sim.mover().start(&mut silent));
}

#[test]
fn a_committed_file_is_not_an_appeared_file() {
    let sim = Sim::new();
    sim.at(Step::Commit, Edge::After, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    let screen = sim.mover().start(&mut silent);
    assert!(matches!(screen, Screen::Moved(_)), "{screen:?}");
}

#[test]
fn a_hangar_opened_during_the_move_is_said() {
    let sim = Sim::new();
    sim.at(Step::Commit, Edge::Before, |sim| {
        sim.open_hangar();
        true
    });
    assert_eq!(drive(&mut sim.mover()), Screen::HangarOpened { tabs: 0 });
    assert!(!sim.new_file().exists());
    sim.close_hangar();
    sim.hooks.lock().unwrap().clear();
    moved(&sim.mover().start(&mut silent));
}

#[test]
fn a_second_move_keeps_the_copy_of_the_first() {
    let sim = Sim::new();
    moved(&drive(&mut sim.mover()));
    let copies = || -> Vec<Vec<u8>> {
        fs::read_dir(sim.data().join("original"))
            .unwrap()
            .map(|e| fs::read(e.unwrap().path()).unwrap())
            .collect()
    };
    let first = copies();
    sim.mover().move_back().expect("back");
    moved(&drive(&mut sim.mover()));
    assert_eq!(copies().len(), first.len() + 1);
}

// ----- profiles, disk, lock --------------------------------------------------

/// Makes the last tab one of a custom profile, with a transcript and a
/// setting in the old folder.
fn with_profile(sim: &Sim) -> PathBuf {
    let config = sim
        .home()
        .join(format!(".hangar/profiles/{PROFILE}/claude"));
    write(&config.join("settings.json"), "{}");
    write(
        &sim.transcript_path(&config, &conversation(8)),
        "{\"type\":\"user\",\"message\":{\"content\":\"hi\"}}\n",
    );
    let mut document = read_json(&sim.old_file());
    document["inactive"] = json!([{
        "profile": { "id": PROFILE, "name": "Work", "source": "oauth" },
        "selected": 0,
        "workspaces": [{ "name": "w", "folder": sim.work(), "selected": 0, "tabs": [
            { "folder": sim.work(), "auth_source": "oauth", "claude_session_id": conversation(8) }
        ] }]
    }]);
    write(&sim.old_file(), serde_json::to_vec(&document).unwrap());
    config
}

#[test]
fn a_profile_folder_is_copied_and_changes_are_copied_again() {
    let sim = Sim::new();
    let config = with_profile(&sim);
    let transcript = sim.transcript_path(&config, &conversation(8));
    let grown = transcript.clone();
    sim.at(Step::Commit, Edge::Before, move |_| {
        let mut file = fs::OpenOptions::new().append(true).open(&grown).unwrap();
        writeln!(
            file,
            "{{\"type\":\"user\",\"message\":{{\"content\":\"more\"}}}}"
        )
        .unwrap();
        true
    });
    let Screen::Moved(report) = drive(&mut sim.mover()) else {
        panic!("not moved");
    };
    assert!(report.sign_in_again);
    let copy = sim
        .home()
        .join(format!(".rusterm/profiles/{PROFILE}/claude"));
    assert_eq!(
        fs::read(sim.transcript_path(&copy, &conversation(8))).unwrap(),
        fs::read(&transcript).unwrap()
    );
    assert!(copy.join("settings.json").exists());
    assert!(!sim
        .home()
        .join(format!(".rusterm/profiles/{PROFILE}/bin"))
        .exists());
}

#[test]
fn a_full_disk_stops_nothing() {
    let sim = Sim::new();
    with_profile(&sim);
    sim.world().free = 0;
    let before = fs::read(sim.old_file()).unwrap();
    let screen = drive(&mut sim.mover());
    assert!(matches!(screen, Screen::FailedBefore { .. }), "{screen:?}");
    assert_eq!(sim.world().stops_received, 0);
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
}

#[test]
fn a_full_disk_at_the_commit_keeps_the_move_to_be_finished() {
    let sim = Sim::new();
    let config = with_profile(&sim);
    let transcript = sim.transcript_path(&config, &conversation(8));
    sim.at(Step::Commit, Edge::Before, move |sim| {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(file, "{{\"type\":\"user\"}}").unwrap();
        sim.world().free = 0;
        true
    });
    let screen = drive(&mut sim.mover());
    assert!(matches!(screen, Screen::FailedAfter { .. }), "{screen:?}");
    assert!(!sim.new_file().exists());
    sim.hooks.lock().unwrap().clear();
    sim.world().free = u64::MAX;
    moved(&sim.mover().start(&mut silent));
}

#[test]
fn a_second_rusterm_gets_no_lock() {
    let sim = Sim::new();
    let first = sim.mover();
    match Mover::open(sim.env()) {
        Err(OpenError::Busy { pid }) => assert_eq!(pid, Some(std::process::id())),
        Ok(_) => panic!("two movers"),
        Err(other) => panic!("{other:?}"),
    }
    drop(first);
    sim.mover();
}

// ----- conversations ---------------------------------------------------------

#[test]
fn forty_conversations_written_just_before_the_stop_are_all_resumed() {
    let sim = Sim::new();
    let mut document = read_json(&sim.old_file());
    let folder = sim.work();
    for n in 100..140 {
        sim.run_tab(n, "second", &format!("t{n}"), Some(n));
        document["workspaces"][1]["tabs"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "tab_id": format!("t{n}"), "folder": folder }));
    }
    write(&sim.old_file(), serde_json::to_vec(&document).unwrap());
    let mut mover = sim.mover();
    moved(&drive(&mut mover));
    let all = mover.conversations();
    assert_eq!(all.len(), 43);
    for one in all {
        assert!(matches!(one.answer, Resume::Free { .. }), "{one:?}");
    }
}

fn answer_of(mover: &Mover, conv: u32) -> Resume {
    mover
        .conversations()
        .into_iter()
        .find(|c| c.id == conversation(conv))
        .expect("the conversation is listed")
        .answer
}

#[test]
fn a_claude_started_after_the_list_is_never_free() {
    let sim = Sim::new();
    sim.at(Step::StopWait, Edge::Before, |sim| {
        let id = conversation(1);
        let mut world = sim.world();
        world.add(made(901), 1, &["/usr/local/bin/claude", "--resume", &id]);
        true
    });
    let mut mover = sim.mover();
    moved(&drive(&mut mover));
    assert_ne!(
        answer_of(&mover, 1),
        Resume::Free {
            end: conversation(1)
        }
    );
}

#[test]
fn a_child_of_a_tab_program_that_ended_before_the_list_holds_its_conversation() {
    let sim = Sim::new();
    {
        let mut world = sim.world();
        world.sessions[0]["exit"] = json!({ "Code": 0 });
        world.end(shell(1));
        let id = conversation(1);
        world.add(made(902), 1, &["/usr/local/bin/claude", "--resume", &id]);
        world.ends.insert(made(902), Ends::Never);
    }
    let mut mover = sim.mover();
    moved(&drive(&mut mover));
    assert_eq!(answer_of(&mover, 1), Resume::Held);
}

#[test]
fn a_write_after_the_tabs_ended_is_unknown() {
    let sim = Sim::new();
    let mut mover = sim.mover();
    moved(&drive(&mut mover));
    std::thread::sleep(Duration::from_millis(20));
    sim.transcript(1);
    assert_eq!(answer_of(&mover, 1), Resume::Unknown);
}

#[test]
fn a_file_counts_for_the_guard_of_the_move_only_when_its_process_wrote_it() {
    let sim = Sim::new();
    let mut mover = sim.mover();
    moved(&drive(&mut mover));
    let (first, started) = (conversation(1), 1_700_000_000_000_000);
    let args = ["/usr/local/bin/claude", "--resume", &first];
    sim.world().add(made(902), 1, &args);
    write(
        &sim.session_file(made(902)),
        json!({
            "pid": made(902),
            "sessionId": conversation(3),
            "procStart": rusterm::old_install::ps_time(started),
        })
        .to_string(),
    );
    // It wrote the file; another one did; it does not say when it started.
    for (now, one, three) in [
        (started, false, true),
        (1_800_000_000_000_000, true, false),
        (0, true, true),
    ] {
        sim.world().of(made(902)).started_us = now;
        for (n, held) in [(1, one), (3, three)] {
            let answer = answer_of(&mover, n);
            assert_eq!(answer == Resume::Held, held, "{now} {n}: {answer:?}");
            assert_eq!(matches!(answer, Resume::Free { .. }), !held, "{now} {n}");
        }
    }
}

/// A session file of a living process that is read while it is written.
fn broken_session_file(sim: &Sim) -> PathBuf {
    sim.world().add(made(903), 1, &["/usr/local/bin/claude"]);
    let path = sim.session_file(made(903));
    write(&path, "{\"pid\":");
    path
}

#[test]
fn a_session_file_that_is_whole_at_the_second_reading_holds_nothing_back() {
    let sim = Sim::new();
    let mut mover = sim.mover();
    moved(&drive(&mut mover));
    let path = broken_session_file(&sim);
    sim.world().on_sleep = Some(Box::new(move || {
        write(
            &path,
            json!({ "pid": made(903), "sessionId": conversation(99) }).to_string(),
        );
    }));
    assert!(matches!(answer_of(&mover, 1), Resume::Free { .. }));
}

#[test]
fn a_session_file_that_stays_broken_makes_all_unknown_within_one_round() {
    let sim = Sim::new();
    let mut mover = sim.mover();
    moved(&drive(&mut mover));
    broken_session_file(&sim);
    let before = sim.world().elapsed;
    let all = mover.conversations();
    assert!(all.iter().all(|c| c.answer == Resume::Unknown), "{all:?}");
    // One round for all tabs, not one for each.
    assert!(sim.world().elapsed - before <= Duration::from_millis(1500));
}

// ----- the way back and `move-in` -------------------------------------------

#[test]
fn move_back_restores_the_old_file_and_keeps_rusterms() {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    sim.transcript(7);
    write(
        &sim.session_file(claude(1)),
        json!({ "pid": claude(1), "sessionId": conversation(7) }).to_string(),
    );
    moved(&drive(&mut sim.mover()));
    let new = fs::read(sim.new_file()).unwrap();
    let returned = sim.mover().move_back().expect("back");
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
    assert_eq!(
        fs::read(sim.data().join("workspaces.json.returned-to-hangar")).unwrap(),
        new
    );
    assert!(returned.newer.iter().any(|one| one.id == conversation(7)));
    let screen = sim.mover().start(&mut silent);
    assert!(
        matches!(screen, Screen::FoundNoTabs { .. }),
        "the move is offered again: {screen:?}"
    );
}

/// What went on under another id is named by its end, and one of which that
/// cannot be told is said to be so (#281).
#[test]
fn move_back_names_the_end_of_each_conversation() {
    let sim = Sim::new();
    sim.transcript(7);
    write(
        &sim.session_file(claude(1)),
        json!({ "pid": claude(1), "sessionId": conversation(7) }).to_string(),
    );
    moved(&drive(&mut sim.mover()));
    let config = sim.home().join(".claude");
    let moved_to =
        |to: &str| json!({ "type": "continued-in", "continuedInSessionId": to }).to_string();
    write(
        &sim.transcript_path(&config, &conversation(7)),
        format!("{}\n", moved_to(&conversation(8))),
    );
    sim.transcript(8);
    let (code, out, err) = say_move_back(&mut sim.mover());
    assert_eq!(code, 0, "{err}");
    let end = format!("claude --resume {}", conversation(8));
    assert!(out.contains(&end), "{out}");
    assert!(
        !out.contains(&format!("--resume {}", conversation(7))),
        "{out}"
    );
}

#[test]
fn move_back_says_when_the_end_is_not_known() {
    let sim = Sim::new();
    sim.transcript(7);
    write(
        &sim.session_file(claude(1)),
        json!({ "pid": claude(1), "sessionId": conversation(7) }).to_string(),
    );
    moved(&drive(&mut sim.mover()));
    let config = sim.home().join(".claude");
    write(
        &sim.transcript_path(&config, &conversation(7)),
        "{\"type\":\"continued-in\"}\n",
    );
    let (code, out, err) = say_move_back(&mut sim.mover());
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("is not known"), "{out}");
    assert!(out.contains(&conversation(7)), "{out}");
}

#[test]
fn move_back_refuses_while_a_conversation_is_held() {
    let sim = Sim::new();
    moved(&drive(&mut sim.mover()));
    let id = conversation(1);
    sim.world()
        .add(made(904), 1, &["/usr/local/bin/claude", "--resume", &id]);
    match sim.mover().move_back() {
        Err(Refusal::Conversations { held }) => assert_eq!(held[0].id, id),
        other => panic!("{other:?}"),
    }
    assert!(sim.new_file().exists());
    assert!(!sim.old_file().exists());
}

#[test]
fn move_back_refuses_beside_an_old_window() {
    let sim = Sim::new();
    moved(&drive(&mut sim.mover()));
    let program = sim.hangar_program();
    sim.world().add(made(9000), 1, &[&program]);
    assert!(matches!(
        sim.mover().move_back(),
        Err(Refusal::HangarRuns { .. })
    ));
    assert!(sim.new_file().exists());
}

#[test]
fn move_in_after_start_without_them() {
    let sim = Sim::new();
    write(
        &sim.new_file(),
        "{\"version\":2,\"selected\":0,\"workspaces\":[]}",
    );
    assert_eq!(sim.mover().start(&mut silent), Screen::Normal);
    assert_eq!(sim.mover().move_in(false), Err(Refusal::NotConfirmed));
    assert!(sim.new_file().exists());
    sim.mover().move_in(true).expect("set aside");
    assert!(!sim.new_file().exists());
    let kept = fs::read_dir(sim.data()).unwrap().flatten().any(|e| {
        e.file_name()
            .to_string_lossy()
            .starts_with("workspaces.json.before-move-")
    });
    assert!(kept);
    assert!(matches!(
        sim.mover().start(&mut silent),
        Screen::Found { .. }
    ));
}

#[test]
fn move_in_refuses_while_rustermd_runs() {
    let sim = Sim::new();
    write(&sim.new_file(), "{}");
    let _held = UnixListener::bind(sim.env().daemon_socket).unwrap();
    assert_eq!(sim.mover().move_in(true), Err(Refusal::RustermRuns));
    assert!(sim.new_file().exists());
}

// ----- the trial's stop points -----------------------------------------------

#[test]
fn the_trial_stops_are_in_no_release_build() {
    let source = include_str!("../src/move_in.rs");
    assert!(
        source.contains("compile_error!"),
        "a release build takes the feature"
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    assert!(manifest.contains("trial-stops = []"));
    let default = manifest.lines().find(|l| l.starts_with("default ="));
    assert!(default.is_none_or(|line| !line.contains("trial-stops")));
    for entry in fs::read_dir(root.join("scripts")).unwrap().flatten() {
        // The trial itself builds with it.
        if entry.file_name() == "try-rename.sh" {
            continue;
        }
        let text = fs::read_to_string(entry.path()).unwrap_or_default();
        assert!(!text.contains("trial-stops"), "{:?}", entry.path());
        assert!(!text.contains("--all-features"), "{:?}", entry.path());
    }
}

// ----- the points of the review of the state machine -------------------------

/// Hangar is opened before the commit, and its new hangard runs one tab.
fn opened_with_a_tab() -> (Sim, Vec<u8>) {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    sim.at(Step::Commit, Edge::Before, |sim| {
        {
            let mut world = sim.world();
            let program = sim.hangar_program();
            world
                .add(hangard_pid(), 1, &[&program, "daemon", "serve"])
                .started_us = 7;
            world.sessions.clear();
            world.layout.clear();
        }
        sim.run_tab(6, "first", "late", Some(6));
        sim.listen();
        sim.open_hangar();
        true
    });
    assert!(matches!(
        drive(&mut sim.mover()),
        Screen::HangarOpened { tabs: 1 }
    ));
    sim.close_hangar();
    sim.hooks.lock().unwrap().clear();
    (sim, before)
}

#[test]
fn the_second_round_adds_the_new_tabs() {
    let (sim, before) = opened_with_a_tab();
    let mut mover = sim.mover();
    let screen = mover.start(&mut silent);
    assert!(
        matches!(&screen, Screen::Confirm(c) if c.tabs == 1),
        "{screen:?}"
    );
    moved(&mover.confirm(&mut silent));
    assert_all_kept(&sim, &before);
    let new = read_json(&sim.new_file());
    assert_eq!(new["workspaces"][0]["tabs"][3]["tab_id"], "late");
    assert_eq!(sim.world().stops_received, 2);
}

#[test]
fn an_interruption_in_the_second_round_keeps_the_moved_tabs() {
    for step in [
        Step::Check,
        Step::Confirm,
        Step::LastCheck,
        Step::StopSend,
        Step::StopWait,
    ] {
        for edge in [Edge::Before, Edge::After] {
            let what = format!("{} {edge:?}", step.name());
            let (sim, before) = opened_with_a_tab();
            sim.at(step, edge, |_| false);
            let mut mover = sim.mover();
            // A crash ends the process: nothing is pressed after it.
            if matches!(mover.start(&mut silent), Screen::Confirm(_)) {
                mover.confirm(&mut silent);
            }
            drop(mover);
            sim.hooks.lock().unwrap().clear();
            assert!(
                sim.data().join("incoming/workspaces.json").exists(),
                "{what}"
            );
            moved(&drive(&mut sim.mover()));
            assert_all_kept(&sim, &before);
            let new = read_json(&sim.new_file());
            let tabs = new["workspaces"][0]["tabs"].as_array().unwrap();
            assert_eq!(tabs.len(), 4, "{what}");
        }
    }
}

#[test]
fn an_unreadable_move_json_deletes_and_restores_nothing() {
    for text in ["{", r#"{"format":2,"step":"idle"}"#] {
        let sim = Sim::new();
        sim.at(Step::LastCheck, Edge::Before, |_| false);
        drive(&mut sim.mover());
        sim.hooks.lock().unwrap().clear();
        fs::write(sim.data().join("move.json"), text).unwrap();
        let screen = sim.mover().start(&mut silent);
        assert!(matches!(screen, Screen::FailedAfter { .. }), "{screen:?}");
        assert!(sim.aside().exists());
        assert!(sim.data().join("incoming/workspaces.json").exists());
        assert_eq!(sim.world().stops_received, 0);
    }
}

#[test]
fn a_missing_move_json_beside_a_move_is_no_first_start() {
    let sim = Sim::new();
    sim.at(Step::LastCheck, Edge::Before, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    fs::remove_file(sim.data().join("move.json")).unwrap();
    let screen = sim.mover().start(&mut silent);
    assert!(matches!(screen, Screen::FailedAfter { .. }), "{screen:?}");
    assert!(sim.data().join("incoming/workspaces.json").exists());
}

#[test]
fn a_commit_without_either_file_or_with_a_changed_one_does_not_finish() {
    for remove in [true, false] {
        let sim = Sim::new();
        sim.at(Step::Commit, Edge::Before, move |sim| {
            let incoming = sim.data().join("incoming/workspaces.json");
            if remove {
                fs::remove_file(&incoming).unwrap();
            } else {
                fs::write(&incoming, "{}").unwrap();
            }
            true
        });
        let screen = drive(&mut sim.mover());
        assert!(matches!(screen, Screen::FailedAfter { .. }), "{screen:?}");
        assert!(!sim.new_file().exists());
    }
}

#[test]
fn the_names_are_on_the_disk_before_the_old_file_is_renamed() {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    sim.at(Step::SetAside, Edge::Noted, |sim| {
        let state = sim.state();
        assert!(state["original"]["copy"].is_string());
        assert!(state["original"]["set_aside"].is_string());
        assert!(state["original"]["sha256"].is_string());
        assert!(sim.old_file().exists());
        false
    });
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
    moved(&drive(&mut sim.mover()));
}

#[test]
fn an_interrupted_move_back_is_finished_and_shows_no_empty_rusterm() {
    for edge in [Edge::Before, Edge::Noted, Edge::After] {
        let sim = Sim::new();
        let before = fs::read(sim.old_file()).unwrap();
        moved(&drive(&mut sim.mover()));
        sim.at(Step::MoveBack, edge, |_| false);
        let _ = sim.mover().move_back();
        sim.hooks.lock().unwrap().clear();
        let screen = sim.mover().start(&mut silent);
        if edge == Edge::Before {
            assert_eq!(screen, Screen::Normal);
            assert!(sim.new_file().exists());
        } else {
            assert!(matches!(screen, Screen::FoundNoTabs { .. }), "{screen:?}");
            assert_eq!(fs::read(sim.old_file()).unwrap(), before, "{edge:?}");
        }
    }
}

#[test]
fn a_tab_that_cannot_be_checked_goes_to_the_dialog() {
    let sim = Sim::new();
    fs::write(sim.session_file(claude(1)), "{").unwrap();
    let mut mover = sim.mover();
    mover.start(&mut silent);
    let screen = mover.check(&mut silent);
    assert!(matches!(screen, Screen::Confirm(_)), "{screen:?}");
}

#[test]
fn going_back_to_idle_leaves_no_marks() {
    let sim = Sim::new();
    sim.world().on_stop = Some(OnStop::Refuse);
    drive(&mut sim.mover());
    let state = sim.state();
    assert_eq!(state["step"], "idle");
    for key in ["processes", "stop_accepted", "original"] {
        assert!(state.get(key).is_none(), "{key}");
    }
}

#[test]
fn the_files_of_the_move_are_private_and_hold_no_arguments() {
    let sim = Sim::new();
    moved(&drive(&mut sim.mover()));
    let mode = |path: PathBuf| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(sim.data().join("move.json")), 0o600);
    assert_eq!(mode(sim.data().join("incoming")), 0o700);
    assert_eq!(mode(sim.data().join("original")), 0o700);
    assert_eq!(mode(sim.new_file()), 0o600);
    assert!(!sim.state().to_string().contains("/bin/zsh"));
}

#[test]
fn a_file_that_this_move_copied_is_replaced_without_a_second_name() {
    let sim = Sim::new();
    let config = with_profile(&sim);
    let settings = config.join("settings.json");
    sim.at(Step::Commit, Edge::Before, move |_| {
        fs::write(&settings, "{\"a\":1}").unwrap();
        true
    });
    moved(&drive(&mut sim.mover()));
    let copy = sim
        .home()
        .join(format!(".rusterm/profiles/{PROFILE}/claude"));
    assert_eq!(
        fs::read_to_string(copy.join("settings.json")).unwrap(),
        "{\"a\":1}"
    );
    assert!(!copy.join("settings.json.before-move").exists());
}

// ----- what a reading of the code added --------------------------------------

#[test]
fn a_restore_without_a_process_table_leaves_the_file_aside() {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    sim.at(Step::StopSend, Edge::Before, |sim| {
        sim.world().unreadable = true;
        true
    });
    let screen = drive(&mut sim.mover());
    assert!(matches!(screen, Screen::FailedBefore { .. }), "{screen:?}");
    assert_eq!(sim.world().stops_received, 0);
    assert!(!sim.old_file().exists());
    assert_eq!(fs::read(sim.aside()).unwrap(), before);
}

#[test]
fn move_back_and_move_in_refuse_while_old_programs_live() {
    let sim = Sim::new();
    sim.world().ends.insert(shell(2), Ends::Never);
    assert_eq!(drive(&mut sim.mover()), Screen::StillStopping);
    assert!(matches!(sim.mover().move_back(), Err(Refusal::Failed(_))));
    assert!(!sim.old_file().exists());
    // A file that Hangar wrote meanwhile does not let `move-in` forget the move.
    sim.open_hangar();
    sim.close_hangar();
    assert!(matches!(sim.mover().move_in(true), Err(Refusal::Failed(_))));
    assert_eq!(sim.state()["step"], "stop_wait");
}

#[test]
fn another_hangard_at_the_stop_gets_no_request() {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    sim.at(Step::StopSend, Edge::Before, |sim| {
        sim.world().of(hangard_pid()).started_us += 1;
        true
    });
    let screen = drive(&mut sim.mover());
    assert!(matches!(screen, Screen::FailedBefore { .. }), "{screen:?}");
    assert_eq!(sim.world().stops_received, 0);
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
}

#[test]
fn a_move_without_running_tabs_names_none_as_unsure() {
    let sim = Sim::new();
    sim.hang_up();
    sim.world().end(hangard_pid());
    let mut mover = sim.mover();
    assert_eq!(
        mover.start(&mut silent),
        Screen::FoundNoTabs { window_open: false }
    );
    let screen = mover.check(&mut silent);
    assert!(
        matches!(&screen, Screen::Confirm(c) if c.unsure.is_empty() && c.tabs == 0),
        "{screen:?}"
    );
    let before = fs::read(sim.old_file()).unwrap();
    moved(&mover.confirm(&mut silent));
    assert_all_kept(&sim, &before);
}

#[test]
fn every_step_but_idle_and_done_has_both_stop_points() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = |sim: &Sim| {
        for &step in Step::ALL {
            for edge in [Edge::Before, Edge::After] {
                let seen = seen.clone();
                sim.at(step, edge, move |_| {
                    seen.lock()
                        .unwrap()
                        .push((step.name(), edge == Edge::After));
                    true
                });
            }
        }
    };
    // A move, the way back, and `move-in`.
    let sim = Sim::new();
    record(&sim);
    moved(&drive(&mut sim.mover()));
    sim.mover().move_back().expect("back");
    write(&sim.new_file(), "{}");
    sim.mover().move_in(true).expect("set aside");
    // A stop that is refused: the restore.
    let sim = Sim::new();
    record(&sim);
    sim.world().on_stop = Some(OnStop::Refuse);
    drive(&mut sim.mover());

    let seen: BTreeSet<(&str, bool)> = seen.lock().unwrap().iter().copied().collect();
    let wanted: BTreeSet<(&str, bool)> = Step::ALL
        .iter()
        .filter(|step| !matches!(step, Step::Idle | Step::Done))
        .flat_map(|step| [(step.name(), false), (step.name(), true)])
        .collect();
    assert_eq!(wanted.len(), 26);
    assert_eq!(seen, wanted);
}

#[test]
fn an_interrupted_move_in_is_a_normal_start_or_the_first_screen() {
    for edge in [Edge::Before, Edge::After] {
        let sim = Sim::new();
        write(&sim.new_file(), "{}");
        sim.at(Step::MoveIn, edge, |_| false);
        sim.mover().move_in(true).expect("interrupted");
        sim.hooks.lock().unwrap().clear();
        let screen = sim.mover().start(&mut silent);
        if edge == Edge::Before {
            assert_eq!(screen, Screen::Normal);
            assert!(sim.new_file().exists());
        } else {
            assert!(matches!(screen, Screen::Found { .. }), "{screen:?}");
        }
    }
}

#[test]
fn a_hangard_that_accepts_the_stop_and_stays_is_ended_after_the_tabs() {
    let sim = Sim::new();
    sim.world().ends.insert(hangard_pid(), Ends::OnKill);
    sim.world().ends.insert(shell(2), Ends::OnKill);
    moved(&drive(&mut sim.mover()));
    assert_eq!(sim.world().killed, [shell(2), hangard_pid()]);
}

#[test]
fn a_program_started_while_the_lock_is_held_does_not_keep_it() {
    let sim = Sim::new();
    let mover = sim.mover();
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    drop(mover);
    // The child sleeps for longer than this waits.
    let again = open_released(&sim);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(again.is_ok());
}

// ----- paths that no test reached --------------------------------------------

#[test]
fn an_old_file_that_cannot_be_used_is_said_and_stays() {
    let sim = Sim::new();
    write(&sim.old_file(), "{");
    assert_eq!(sim.mover().start(&mut silent), Screen::FileUnreadable);
    assert!(matches!(
        sim.mover().move_in(true),
        Err(Refusal::OldFile(_))
    ));
    assert_eq!(fs::read(sim.old_file()).unwrap(), b"{");

    fs::remove_file(sim.old_file()).unwrap();
    assert_eq!(sim.mover().start(&mut silent), Screen::FileMissing);
    assert_eq!(sim.world().stops_received, 0);
}

#[test]
fn a_window_that_runs_its_own_tabs_is_said() {
    let sim = Sim::new();
    sim.hang_up();
    sim.world().end(hangard_pid());
    sim.open_hangar();
    assert_eq!(
        sim.mover().start(&mut silent),
        Screen::Found {
            tabs: 4,
            window: Window::OpenRunsTabs
        }
    );
}

#[test]
fn a_file_written_after_the_check_is_read_again_before_it_is_set_aside() {
    let sim = Sim::new();
    sim.at(Step::SetAside, Edge::Before, |sim| {
        let mut document = read_json(&sim.old_file());
        document["font_size"] = json!(16.0);
        write(&sim.old_file(), document.to_string());
        true
    });
    let mut mover = sim.mover();
    mover.start(&mut silent);
    mover.check(&mut silent);
    // Back to the first screen: the new content has not been checked.
    let screen = mover.confirm(&mut silent);
    assert!(matches!(screen, Screen::Found { .. }), "{screen:?}");
    assert!(!sim.aside().exists());
    assert_eq!(sim.world().stops_received, 0);
}

#[test]
fn a_copy_that_cannot_be_written_leaves_the_old_file() {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    sim.at(Step::SetAside, Edge::Before, |sim| {
        write(&sim.data().join("original"), "not a folder");
        true
    });
    let screen = drive(&mut sim.mover());
    assert!(matches!(screen, Screen::FailedBefore { .. }), "{screen:?}");
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
    assert_eq!(sim.world().stops_received, 0);
}

#[test]
fn cancel_in_the_second_round_keeps_both_rounds_to_be_moved() {
    let (sim, before) = opened_with_a_tab();
    let mut mover = sim.mover();
    assert!(matches!(mover.start(&mut silent), Screen::Confirm(_)));
    assert_eq!(mover.cancel(), Screen::HangarOpened { tabs: 1 });
    assert_eq!(sim.state()["step"], "commit");
    assert!(sim.data().join("incoming/workspaces.json").exists());
    drop(mover);
    moved(&drive(&mut sim.mover()));
    assert_all_kept(&sim, &before);
}

#[test]
fn a_refused_stop_in_the_second_round_keeps_the_moved_tabs() {
    let (sim, before) = opened_with_a_tab();
    sim.world().on_stop = Some(OnStop::Refuse);
    let screen = drive(&mut sim.mover());
    assert!(matches!(screen, Screen::FailedAfter { .. }), "{screen:?}");
    assert_eq!(sim.state()["step"], "commit");
    assert!(!sim.old_file().exists() || sim.aside().exists());
    sim.world().on_stop = None;
    moved(&drive(&mut sim.mover()));
    assert_all_kept(&sim, &before);
}

#[test]
fn a_window_at_the_last_check_of_the_second_round_stops_nothing() {
    let (sim, before) = opened_with_a_tab();
    sim.at(Step::LastCheck, Edge::Before, |sim| {
        sim.open_hangar();
        true
    });
    let screen = drive(&mut sim.mover());
    assert!(matches!(screen, Screen::HangarOpened { .. }), "{screen:?}");
    assert_eq!(sim.world().stops_received, 1);
    sim.close_hangar();
    sim.hooks.lock().unwrap().clear();
    moved(&drive(&mut sim.mover()));
    assert_all_kept(&sim, &before);
}

#[test]
fn a_new_background_program_without_a_tab_is_stopped_and_the_move_ends() {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    sim.at(Step::Commit, Edge::Before, |sim| {
        {
            let mut world = sim.world();
            let program = sim.hangar_program();
            world
                .add(hangard_pid(), 1, &[&program, "daemon", "serve"])
                .started_us = 7;
            world.sessions.clear();
            world.layout.clear();
        }
        sim.listen();
        true
    });
    assert_eq!(drive(&mut sim.mover()), Screen::HangarOpened { tabs: 0 });
    sim.hooks.lock().unwrap().clear();
    moved(&sim.mover().start(&mut silent));
    assert_eq!(sim.world().stops_received, 2);
    assert_all_kept(&sim, &before);
}

#[test]
fn move_back_says_why_it_cannot() {
    let sim = Sim::new();
    let refused = sim.mover().move_back();
    assert!(
        matches!(&refused, Err(Refusal::HangarRuns { tabs }) if tabs.len() == 4),
        "{refused:?}"
    );

    let sim = Sim::new();
    sim.hang_up();
    sim.world().end(hangard_pid());
    assert!(matches!(sim.mover().move_back(), Err(Refusal::OldFile(_))));

    let sim = Sim::new();
    moved(&drive(&mut sim.mover()));
    fs::remove_file(sim.aside()).unwrap();
    for copy in fs::read_dir(sim.data().join("original")).unwrap() {
        fs::remove_file(copy.unwrap().path()).unwrap();
    }
    let new = fs::read(sim.new_file()).unwrap();
    assert!(matches!(sim.mover().move_back(), Err(Refusal::OldFile(_))));
    assert_eq!(fs::read(sim.new_file()).unwrap(), new);
}

/// The real adapters, on temporary folders and on a child of this test.
#[test]
fn the_adapters_of_the_mac_answer_and_end_only_what_they_are_given() {
    let sim = Sim::new();
    let env = Env::of_this_mac(
        &names::NEW,
        &names::OLD,
        true,
        &sim.home(),
        &sim.root.join("s"),
        own_uid(),
    )
    .expect("two installations");
    assert_eq!(env.program, format!("{}-preview", names::NEW.cli));
    assert!(env.data.starts_with(sim.home()));
    let missing = sim.home().join("not/yet/there");
    assert!(env.disk.free(&missing).is_some_and(|free| free > 0));
    assert!(env.disk.same_volume(&sim.home(), &missing));
    assert!(env.clock.now() > SystemTime::UNIX_EPOCH);

    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    env.signals.kill(child.id()).unwrap();
    assert!(!child.wait().unwrap().success());
    for pid in [0, 1] {
        assert!(env.signals.kill(pid).is_err(), "{pid}");
    }
}

/// The request may not have gone out, and the tabs ended by themselves: the
/// background program that lives was perhaps never told to stop.
#[test]
fn a_living_hangard_without_tabs_is_not_the_end_of_the_stop() {
    let sim = Sim::new();
    sim.world().on_stop = Some(OnStop::Lost);
    sim.at(Step::StopSend, Edge::After, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    {
        let mut world = sim.world();
        for n in 1..=4 {
            world.end(shell(n));
        }
        world.end(claude(1));
        world.end(claude(3));
        world.sessions.clear();
        world.layout.clear();
    }
    let screen = sim.mover().start(&mut silent);
    assert_eq!(screen, Screen::StillStopping);
    let world = sim.world();
    assert!(world.killed.is_empty());
    assert_eq!(world.rush_stops, 0);
}

#[test]
fn a_field_without_a_value_is_left_out_of_move_json() {
    let sim = Sim::new();
    moved(&drive(&mut sim.mover()));
    let state = sim.state();
    assert!(state["ended_ms"].as_u64().is_some_and(|ms| ms > 0));
    assert!(state.get("rush_left").is_none(), "{state}");
    assert!(!state.to_string().contains("null"), "{state}");
}

#[test]
fn a_different_file_in_the_new_profile_folder_gets_a_second_name() {
    let sim = Sim::new();
    with_profile(&sim);
    let folder = sim
        .home()
        .join(format!(".rusterm/profiles/{PROFILE}/claude"));
    write(&folder.join("settings.json"), "{\"mine\":true}");
    moved(&drive(&mut sim.mover()));
    assert_eq!(
        fs::read_to_string(folder.join("settings.json.before-move")).unwrap(),
        "{\"mine\":true}"
    );
    assert_eq!(
        fs::read_to_string(folder.join("settings.json")).unwrap(),
        "{}"
    );
}

#[test]
fn a_session_of_a_workspace_that_is_not_in_the_file_gets_one() {
    let sim = Sim::new();
    sim.run_tab(7, "third", "x", None);
    let before = fs::read(sim.old_file()).unwrap();
    moved(&drive(&mut sim.mover()));
    assert_all_kept(&sim, &before);
    let new = read_json(&sim.new_file());
    assert_eq!(new["workspaces"][2]["name"], "third");
    assert_eq!(new["workspaces"][2]["tabs"][0]["tab_id"], "x");
}

#[test]
fn a_tab_that_appears_at_the_last_check_of_the_second_round_is_moved_too() {
    let (sim, before) = opened_with_a_tab();
    let mut once = true;
    sim.at(Step::LastCheck, Edge::Before, move |sim| {
        if std::mem::take(&mut once) {
            sim.run_tab(7, "first", "later", Some(7));
        }
        true
    });
    moved(&drive(&mut sim.mover()));
    assert_all_kept(&sim, &before);
    let new = read_json(&sim.new_file());
    let tabs = new["workspaces"][0]["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 5);
}

// ----- the review of the data: a newer file never loses without a word -------

/// Every tab that says something, every pin, name, setting and conversation,
/// and every workspace with its name and pin. A tab is known by its conversation
/// when it has one, as Rusterm matches it.
fn items(document: &Value) -> BTreeSet<String> {
    let mut all = BTreeSet::new();
    let desks =
        std::iter::once(document).chain(document["inactive"].as_array().into_iter().flatten());
    for desk in desks {
        for space in desk["workspaces"].as_array().into_iter().flatten() {
            if let Some(name) = space["name"].as_str() {
                all.insert(format!("ws {name}"));
                if space["pinned"].as_bool() == Some(true) {
                    all.insert(format!("wspin {name}"));
                }
            }
            for tab in space["tabs"].as_array().into_iter().flatten() {
                let ids = ["claude_session_id", "waiting_claude_session_id"];
                let ids: Vec<&str> = ids.iter().filter_map(|key| tab[*key].as_str()).collect();
                let keys: Vec<String> = if ids.is_empty() {
                    vec![tab["tab_id"].as_str().unwrap_or("?").to_owned()]
                } else {
                    ids.iter().map(|id| (*id).to_owned()).collect()
                };
                let pinned = tab["pinned"].as_bool() == Some(true);
                let named = tab["session_name"].is_string();
                all.extend(ids.iter().map(|id| format!("id {id}")));
                for key in &keys {
                    if pinned {
                        all.insert(format!("pin {key}"));
                    }
                    if named {
                        all.insert(format!("named {key}"));
                    }
                    if tab["auth_source"].is_string() {
                        all.insert(format!("setting {key}"));
                    }
                    if pinned || !ids.is_empty() || named {
                        all.insert(format!("tab {key}"));
                    }
                }
            }
        }
    }
    all
}

fn items_of(path: &Path) -> BTreeSet<String> {
    let Ok(bytes) = fs::read(path) else {
        return BTreeSet::new();
    };
    serde_json::from_slice(&bytes).map_or_else(|_| BTreeSet::new(), |value| items(&value))
}

/// What the user does in the old app. Each of them writes a complete file, as
/// Hangar 0.6.2 does when it is closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Use {
    /// A new pinned tab with a conversation.
    Add,
    /// A tab gets a name.
    Rename,
    /// `/clear`: a new id in the same tab.
    Clear,
    /// A pin is removed.
    Unpin,
    /// A tab moves to another workspace.
    Move,
    /// A workspace is added and another one is renamed and pinned.
    Workspaces,
    /// The tabs of a workspace change places.
    Reorder,
    /// A 0.3.0 hangard: the same tabs, new random `tab_id`s.
    NewIds,
    /// A fresh file with only the tabs that were attached: no pin, no name.
    Fresh,
}

const USES: [Use; 9] = [
    Use::Add,
    Use::Rename,
    Use::Clear,
    Use::Unpin,
    Use::Move,
    Use::Workspaces,
    Use::Reorder,
    Use::NewIds,
    Use::Fresh,
];

fn use_hangar(sim: &Sim) {
    use_hangar_as(sim, Use::Add);
}

fn use_hangar_as(sim: &Sim, how: Use) {
    let mut document = fs::read(sim.old_file())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|value| !value["workspaces"].as_array().is_none_or(Vec::is_empty))
        .or_else(|| {
            fs::read(sim.aside())
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        })
        .unwrap_or_else(|| {
            json!({ "version": 1, "selected": 0, "font_size": 15.0, "workspaces": [
                { "name": "first", "folder": sim.work(), "selected": 0, "tabs": [] }
            ] })
        });
    let work = sim.work();
    match how {
        Use::Add => {
            document["workspaces"][0]["tabs"]
                .as_array_mut()
                .unwrap()
                .push(json!({
                    "tab_id": "h", "folder": work, "pinned": true,
                    "claude_session_id": conversation(8), "session_name": "by-hangar"
                }));
            sim.transcript(8);
        }
        Use::Rename => {
            for space in document["workspaces"].as_array_mut().unwrap() {
                for tab in space["tabs"].as_array_mut().unwrap() {
                    if tab["claude_session_id"].is_string() {
                        tab["session_name"] = "renamed-in-hangar".into();
                    }
                }
            }
        }
        Use::Clear => {
            document["workspaces"][0]["tabs"][0]["claude_session_id"] = conversation(8).into();
            sim.transcript(8);
        }
        Use::Unpin => {
            for space in document["workspaces"].as_array_mut().unwrap() {
                for tab in space["tabs"].as_array_mut().unwrap() {
                    tab["pinned"] = json!(false);
                }
            }
        }
        Use::Move => {
            let tab = document["workspaces"][0]["tabs"]
                .as_array_mut()
                .unwrap()
                .remove(0);
            document["workspaces"][1]["tabs"]
                .as_array_mut()
                .unwrap()
                .push(tab);
        }
        Use::Workspaces => {
            document["workspaces"][1]["name"] = "renamed-ws".into();
            document["workspaces"][1]["pinned"] = json!(true);
            document["workspaces"].as_array_mut().unwrap().push(
                json!({ "name": "added-ws", "folder": work, "selected": 0, "tabs": [
                    { "tab_id": "w", "folder": work }
                ] }),
            );
        }
        Use::Reorder => {
            document["workspaces"][0]["tabs"]
                .as_array_mut()
                .unwrap()
                .reverse();
        }
        Use::NewIds => {
            let mut n = 0;
            for space in document["workspaces"].as_array_mut().unwrap() {
                for tab in space["tabs"].as_array_mut().unwrap() {
                    n += 1;
                    tab["tab_id"] = format!("random-{n}").into();
                }
            }
        }
        Use::Fresh => {
            for space in document["workspaces"].as_array_mut().unwrap() {
                for tab in space["tabs"].as_array_mut().unwrap() {
                    let object = tab.as_object_mut().unwrap();
                    object.remove("pinned");
                    object.remove("session_name");
                    object.insert("tab_id".into(), format!("fresh-{}", object.len()).into());
                }
                space.as_object_mut().unwrap().remove("pinned");
            }
        }
    }
    write(
        &sim.old_file(),
        serde_json::to_vec_pretty(&document).unwrap(),
    );
}

/// Where what the next start uses can be, when the move is not over.
fn kept_places(sim: &Sim) -> BTreeSet<String> {
    let mut all = items_of(&sim.old_file());
    all.extend(items_of(&sim.aside()));
    all.extend(items_of(&sim.data().join("incoming/workspaces.json")));
    all.extend(items_of(&sim.data().join("incoming/next.json")));
    all
}

/// Starts Rusterm until it moved or stays where it is, and checks the one rule.
fn settle(sim: &Sim, universe: &BTreeSet<String>, what: &str) {
    let mut screen = Screen::Normal;
    for _ in 0..4 {
        screen = drive(&mut sim.mover());
        if matches!(screen, Screen::Moved(_) | Screen::Normal) {
            break;
        }
    }
    // A screen that is a dead end fails the test: the way on is a move, a first
    // screen, or a wait for a process.
    assert!(
        matches!(
            screen,
            Screen::Moved(_)
                | Screen::Normal
                | Screen::Found { .. }
                | Screen::FoundNoTabs { .. }
                | Screen::Confirm(_)
                | Screen::StillStopping
                | Screen::HangarOpened { .. }
                | Screen::FailedBefore { .. }
        ),
        "{what}: {screen:?} is a dead end"
    );
    let have = if sim.new_file().exists() {
        items_of(&sim.new_file())
    } else {
        assert!(
            !matches!(screen, Screen::Normal),
            "{what}: an empty Rusterm would open"
        );
        kept_places(sim)
    };
    let lost: Vec<&String> = universe.difference(&have).collect();
    assert!(lost.is_empty(), "{what}: {screen:?} lost {lost:?}");
}

/// The steps of a plain run, with the two ends of each.
fn points() -> Vec<(Step, Edge)> {
    Step::ALL
        .iter()
        .copied()
        .filter(|step| {
            !matches!(
                step,
                Step::Idle | Step::Done | Step::Restore | Step::MoveBack | Step::MoveIn
            )
        })
        .flat_map(|step| [(step, Edge::Before), (step, Edge::After)])
        .collect()
}

/// One run: an interruption, the old app is used, perhaps a second interruption
/// at another point, and then Rusterm is started until it settles.
fn one_run(
    first: (Step, Edge),
    alive: bool,
    used: Option<Use>,
    second: Option<(Step, Edge)>,
    refused: bool,
) {
    let what = format!("{first:?} alive={alive} used={used:?} second={second:?} refused={refused}");
    let sim = Sim::new();
    if refused {
        sim.world().on_stop = Some(OnStop::Refuse);
    }
    let mut universe = items_of(&sim.old_file());
    sim.at(first.0, first.1, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    if !alive {
        sim.hang_up();
    }
    if let Some(how) = used {
        // Once the commit is done the old place is of no concern.
        if sim.new_file().exists() {
            return;
        }
        let nothing_aside = !sim.aside().exists();
        // A hangard that runs knows its tabs by their ids: new ids in the file
        // come only with a hangard that is not the one that runs.
        if nothing_aside && alive && how == Use::NewIds {
            return;
        }
        use_hangar_as(&sim, how);
        if nothing_aside {
            // Nothing was set aside yet: what the user changes is the file.
            universe = items_of(&sim.old_file());
        } else {
            universe.extend(items_of(&sim.old_file()));
        }
    }
    if let Some((step, edge)) = second {
        sim.at(step, edge, |_| false);
        drive(&mut sim.mover());
        sim.hooks.lock().unwrap().clear();
    }
    settle(&sim, &universe, &what);
}

#[test]
fn no_interruption_loses_a_tab_a_pin_or_a_conversation() {
    let points = points();
    for (n, &first) in points.iter().enumerate() {
        for alive in [true, false] {
            one_run(first, alive, None, None, false);
            // A second interruption at another point, not the same one.
            let other = points[(n + 3) % points.len()];
            one_run(first, alive, None, Some(other), false);
            one_run(first, alive, Some(Use::Add), Some(other), false);
        }
    }
}

#[test]
fn every_change_in_the_old_app_is_carried_and_no_end_is_a_dead_end() {
    for &first in &points() {
        for alive in [true, false] {
            for how in USES {
                one_run(first, alive, Some(how), None, false);
            }
        }
    }
}

#[test]
fn a_refused_stop_and_a_crash_in_the_restore_lose_nothing() {
    for edge in [Edge::Before, Edge::After] {
        for how in USES {
            let sim = Sim::new();
            sim.world().on_stop = Some(OnStop::Refuse);
            let mut universe = items_of(&sim.old_file());
            sim.at(Step::Restore, edge, |_| false);
            drive(&mut sim.mover());
            sim.hooks.lock().unwrap().clear();
            let nothing_aside = !sim.aside().exists();
            use_hangar_as(&sim, how);
            if nothing_aside {
                universe = items_of(&sim.old_file());
            } else {
                universe.extend(items_of(&sim.old_file()));
            }
            settle(&sim, &universe, &format!("restore {edge:?} {how:?}"));
        }
    }
}

#[test]
fn hangar_used_after_the_commit_is_carried_by_the_way_back() {
    for how in USES {
        let sim = Sim::new();
        let mut universe = items_of(&sim.old_file());
        moved(&drive(&mut sim.mover()));
        use_hangar_as(&sim, how);
        universe.extend(items_of(&sim.old_file()));
        let screen = sim.mover().move_back();
        assert!(screen.is_ok(), "{how:?}: {screen:?}");
        let have = items_of(&sim.old_file());
        let lost: Vec<_> = universe.difference(&have).collect();
        assert!(lost.is_empty(), "{how:?} lost {lost:?}");
    }
}

#[test]
fn a_crash_in_the_way_back_and_in_loses_nothing() {
    for (step, edge) in [
        (Step::MoveBack, Edge::Before),
        (Step::MoveBack, Edge::After),
        (Step::Restore, Edge::Before),
        (Step::Restore, Edge::After),
        (Step::MoveIn, Edge::Before),
        (Step::MoveIn, Edge::After),
    ] {
        for how in [None, Some(Use::Add), Some(Use::Rename), Some(Use::NewIds)] {
            let sim = Sim::new();
            let mut universe = items_of(&sim.old_file());
            moved(&drive(&mut sim.mover()));
            sim.at(step, edge, |_| false);
            let _ = sim.mover().move_back();
            sim.hooks.lock().unwrap().clear();
            if let Some(how) = how {
                use_hangar_as(&sim, how);
                universe.extend(items_of(&sim.old_file()));
            }
            let screen = drive(&mut sim.mover());
            let mut have = items_of(&sim.old_file());
            have.extend(items_of(&sim.new_file()));
            have.extend(items_of(&sim.aside()));
            let lost: Vec<_> = universe.difference(&have).collect();
            assert!(
                lost.is_empty(),
                "{step:?} {edge:?} {how:?}: {screen:?} {lost:?}"
            );
        }
    }
}

#[test]
fn no_failed_write_sync_or_rename_loses_a_tab() {
    for nth in 0..40 {
        for used in [false, true] {
            let what = format!("failure {nth} used={used}");
            let sim = Sim::new();
            let mut universe = items_of(&sim.old_file());
            sim.world().fail_in = Some(nth);
            drive(&mut sim.mover());
            sim.world().fail_in = None;
            if used && !sim.new_file().exists() {
                use_hangar(&sim);
                universe.extend(items_of(&sim.old_file()));
            }
            settle(&sim, &universe, &what);
        }
    }
}

/// The two kinds of trouble in one run: the program ends at each point, and a
/// write of the next start fails.
fn a_crash_and_then_a_failed_write(nth: usize) {
    for (step, edge) in points() {
        let what = format!("{} {edge:?}, then failure {nth}", step.name());
        let sim = Sim::new();
        let universe = items_of(&sim.old_file());
        sim.at(step, edge, |_| false);
        drive(&mut sim.mover());
        sim.hooks.lock().unwrap().clear();
        sim.world().fail_in = Some(nth);
        drive(&mut sim.mover());
        sim.world().fail_in = None;
        settle(&sim, &universe, &what);
    }
}

#[test]
fn a_crash_and_then_an_early_failed_write_lose_no_tab() {
    a_crash_and_then_a_failed_write(0);
}

#[test]
fn a_crash_and_then_a_failed_write_lose_no_tab() {
    a_crash_and_then_a_failed_write(2);
}

#[test]
fn a_crash_and_then_a_late_failed_write_lose_no_tab() {
    a_crash_and_then_a_failed_write(5);
}

#[test]
fn a_window_opened_at_the_dialog_keeps_the_old_name() {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    sim.at(Step::Confirm, Edge::After, |sim| {
        sim.open_hangar();
        true
    });
    let screen = drive(&mut sim.mover());
    assert!(matches!(screen, Screen::Found { .. }), "{screen:?}");
    assert!(!sim.aside().exists());
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
    assert_eq!(sim.world().stops_received, 0);
}

#[test]
fn a_file_written_between_the_look_and_the_rename_gets_its_name_back() {
    let sim = Sim::new();
    sim.at(Step::SetAside, Edge::Noted, |sim| {
        use_hangar(sim);
        true
    });
    let mut mover = sim.mover();
    mover.start(&mut silent);
    mover.check(&mut silent);
    let screen = mover.confirm(&mut silent);
    assert!(matches!(screen, Screen::Found { .. }), "{screen:?}");
    assert!(!sim.aside().exists());
    assert!(items_of(&sim.old_file()).contains(&format!("id {}", conversation(8))));
    assert_eq!(sim.world().stops_received, 0);
}

/// The move is interrupted with the old file set aside; then `change` is what
/// the old place holds.
fn set_aside_then(change: impl Fn(&Sim, Value) -> Value) -> Sim {
    let sim = Sim::new();
    let document = read_json(&sim.old_file());
    sim.at(Step::LastCheck, Edge::Before, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    let changed = change(&sim, document);
    write(
        &sim.old_file(),
        serde_json::to_vec_pretty(&changed).unwrap(),
    );
    sim
}

#[test]
fn a_newer_file_that_has_all_of_the_old_one_stays() {
    let sim = set_aside_then(|_, mut document| {
        document["workspaces"][0]["tabs"][1]["pinned"] = json!(true);
        document["workspaces"].as_array_mut().unwrap().reverse();
        document
    });
    let newer = fs::read(sim.old_file()).unwrap();
    let screen = sim.mover().start(&mut silent);
    assert!(matches!(screen, Screen::Found { .. }), "{screen:?}");
    assert_eq!(fs::read(sim.old_file()).unwrap(), newer);
}

#[test]
fn two_files_that_each_have_something_are_merged_and_both_originals_kept() {
    let sim = set_aside_then(|_, mut document| {
        document["workspaces"][0]["tabs"][0]["claude_session_id"] = conversation(9).into();
        document
    });
    let newer = fs::read(sim.old_file()).unwrap();
    let older = fs::read(sim.aside()).unwrap();
    let screen = sim.mover().start(&mut silent);
    assert!(matches!(screen, Screen::Found { .. }), "{screen:?}");
    let merged = items_of(&sim.old_file());
    for id in [1, 9] {
        assert!(merged.contains(&format!("id {}", conversation(id))), "{id}");
    }
    assert_eq!(fs::read(sim.aside()).unwrap(), older);
    let kept = fs::read_dir(sim.support("hangar"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("workspaces.json.hangar-")
        })
        .map(|entry| fs::read(entry.path()).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(kept, vec![newer]);
    assert_eq!(sim.world().stops_received, 0);
}

#[test]
fn a_restore_never_blocks_after_a_change_in_the_old_app() {
    for how in USES {
        let sim = set_aside_then(|_, document| document);
        let universe = items_of(&sim.aside());
        use_hangar_as(&sim, how);
        let mut universe = universe;
        universe.extend(items_of(&sim.old_file()));
        let screen = sim.mover().start(&mut silent);
        assert!(
            matches!(screen, Screen::Found { .. } | Screen::FoundNoTabs { .. }),
            "{how:?}: {screen:?}"
        );
        let have = items_of(&sim.old_file());
        let lost: Vec<_> = universe.difference(&have).collect();
        assert!(lost.is_empty(), "{how:?} lost {lost:?}");
    }
}

#[test]
fn a_merge_matches_tabs_by_conversation_and_makes_no_duplicates() {
    for how in [Use::NewIds, Use::Fresh, Use::Rename, Use::Move] {
        let sim = set_aside_then(|_, document| document);
        use_hangar_as(&sim, how);
        sim.mover().start(&mut silent);
        let document = read_json(&sim.old_file());
        let mut seen = BTreeSet::new();
        for space in document["workspaces"].as_array().unwrap() {
            for tab in space["tabs"].as_array().unwrap() {
                if let Some(id) = tab["claude_session_id"].as_str() {
                    assert!(seen.insert(id.to_owned()), "{how:?}: {id} twice");
                }
            }
        }
    }
}

#[test]
fn the_newer_name_wins_and_a_removed_pin_may_come_back() {
    let sim = set_aside_then(|_, document| document);
    use_hangar_as(&sim, Use::Rename);
    sim.mover().start(&mut silent);
    let text = fs::read_to_string(sim.old_file()).unwrap();
    assert!(text.contains("renamed-in-hangar"));
    let sim = set_aside_then(|_, document| document);
    use_hangar_as(&sim, Use::Unpin);
    sim.mover().start(&mut silent);
    assert!(items_of(&sim.old_file()).contains(&format!("pin {}", conversation(3))));
}

#[test]
fn a_finished_restore_is_not_done_again_over_a_newer_file() {
    let sim = Sim::new();
    sim.world().on_stop = Some(OnStop::Refuse);
    sim.at(Step::Restore, Edge::After, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    let mut document = read_json(&sim.old_file());
    document["workspaces"][0]["tabs"][0]["claude_session_id"] = conversation(9).into();
    write(&sim.old_file(), document.to_string());
    let screen = sim.mover().start(&mut silent);
    assert!(matches!(screen, Screen::Found { .. }), "{screen:?}");
    assert!(items_of(&sim.old_file()).contains(&format!("id {}", conversation(9))));
}

#[test]
fn a_file_of_the_old_app_at_the_commit_is_merged_without_a_dialog() {
    for how in USES {
        let sim = Sim::new();
        sim.at(Step::StopRush, Edge::Before, |_| false);
        drive(&mut sim.mover());
        sim.hooks.lock().unwrap().clear();
        let mut universe = items_of(&sim.aside());
        use_hangar_as(&sim, how);
        universe.extend(items_of(&sim.old_file()));
        let mut mover = sim.mover();
        let screen = mover.start(&mut silent);
        assert!(matches!(screen, Screen::Moved(_)), "{how:?}: {screen:?}");
        let have = items_of(&sim.new_file());
        let lost: Vec<_> = universe.difference(&have).collect();
        assert!(lost.is_empty(), "{how:?} lost {lost:?}");
    }
}

#[test]
fn two_tabs_with_the_same_key_and_other_names_are_committed_once() {
    let sim = Sim::new();
    sim.at(Step::StopRush, Edge::Before, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    let mut document = read_json(&sim.aside());
    for name in ["one", "two"] {
        document["workspaces"][1]["tabs"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "folder": sim.work(), "session_name": name }));
    }
    write(&sim.old_file(), document.to_string());
    let screen = sim.mover().start(&mut silent);
    assert!(matches!(screen, Screen::Moved(_)), "{screen:?}");
    let text = fs::read_to_string(sim.new_file()).unwrap();
    assert!(text.contains("\"one\"") && text.contains("\"two\""));
}

#[test]
fn cancel_only_shows_a_screen_and_never_goes_on() {
    let sim = Sim::new();
    sim.at(Step::Commit, Edge::Before, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    sim.hang_up();
    let stops = sim.world().stops_received;
    let screen = sim.mover().cancel();
    assert_ne!(screen, Screen::Normal);
    assert!(!sim.new_file().exists(), "{screen:?}");
    assert_eq!(sim.world().stops_received, stops);
}

#[test]
fn the_way_back_from_an_unfinished_move_names_the_ids_of_the_new_file() {
    let sim = Sim::new();
    sim.transcript(7);
    write(
        &sim.session_file(claude(1)),
        json!({ "pid": claude(1), "sessionId": conversation(7) }).to_string(),
    );
    sim.at(Step::Commit, Edge::Before, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    let incoming = fs::read(sim.data().join("incoming/workspaces.json")).unwrap();
    let returned = sim.mover().move_back().expect("back");
    assert!(returned.newer.iter().any(|one| one.id == conversation(7)));
    assert_eq!(
        fs::read(
            sim.data()
                .join("workspaces.json.incoming-returned-to-hangar")
        )
        .unwrap(),
        incoming
    );
    assert!(!sim
        .data()
        .join("workspaces.json.returned-to-hangar")
        .exists());
}

#[test]
fn a_folder_that_cannot_be_synced_after_the_rename_forgets_nothing() {
    let sim = Sim::new();
    let folder = sim.support("hangar");
    let before = fs::read(sim.old_file()).unwrap();
    let locked = folder.clone();
    sim.at(Step::SetAside, Edge::Noted, move |_| {
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o300)).unwrap();
        true
    });
    let screen = drive(&mut sim.mover());
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        !matches!(screen, Screen::Moved(_) | Screen::Normal),
        "{screen:?}"
    );
    sim.hooks.lock().unwrap().clear();
    let screen = sim.mover().start(&mut silent);
    assert!(matches!(screen, Screen::Found { .. }), "{screen:?}");
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
}

#[test]
fn a_second_round_whose_hangard_ends_keeps_its_tabs() {
    let (sim, _) = opened_with_a_tab();
    sim.at(Step::Confirm, Edge::After, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    sim.hang_up();
    moved(&drive(&mut sim.mover()));
    assert!(items_of(&sim.new_file()).contains(&format!("tab {}", conversation(6))));
}

#[test]
fn without_move_json_no_command_forgets_the_move() {
    let sim = Sim::new();
    sim.at(Step::LastCheck, Edge::Before, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    fs::remove_file(sim.data().join("move.json")).unwrap();
    write(
        &sim.old_file(),
        json!({ "version": 1, "selected": 0, "workspaces": [] }).to_string(),
    );
    let incoming = sim.data().join("incoming/workspaces.json");
    assert!(matches!(sim.mover().move_in(true), Err(Refusal::Failed(_))));
    let screen = sim.mover().check(&mut silent);
    assert!(matches!(screen, Screen::FailedAfter { .. }), "{screen:?}");
    let screen = sim.mover().cancel();
    assert!(matches!(screen, Screen::FailedAfter { .. }), "{screen:?}");
    let screen = sim.mover().start(&mut silent);
    assert!(matches!(screen, Screen::FailedAfter { .. }), "{screen:?}");
    assert!(incoming.exists());
}

#[test]
fn an_interrupted_move_back_beside_a_foreign_file_is_not_a_finished_move() {
    let sim = Sim::new();
    sim.at(Step::Commit, Edge::Before, |sim| {
        write(&sim.new_file(), "{}");
        true
    });
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    sim.at(Step::MoveBack, Edge::Before, |_| false);
    sim.mover().move_back().expect("interrupted");
    sim.hooks.lock().unwrap().clear();
    assert_eq!(sim.mover().start(&mut silent), Screen::OwnFileAppeared);
}

#[test]
fn an_interrupted_move_in_keeps_the_way_back() {
    for edge in [Edge::Before, Edge::After] {
        let sim = Sim::new();
        let before = fs::read(sim.old_file()).unwrap();
        moved(&drive(&mut sim.mover()));
        fs::write(sim.old_file(), &before).unwrap();
        fs::remove_file(sim.aside()).unwrap();
        sim.at(Step::MoveIn, edge, |_| false);
        sim.mover().move_in(true).expect("interrupted");
        sim.hooks.lock().unwrap().clear();
        sim.mover().start(&mut silent);
        let back = sim.mover().move_back();
        assert!(back.is_ok(), "{edge:?} {back:?}");
    }
}

#[test]
fn cancel_pressed_twice_in_the_second_round_is_not_a_normal_start() {
    let (sim, _) = opened_with_a_tab();
    let mut mover = sim.mover();
    mover.start(&mut silent);
    mover.cancel();
    assert_ne!(mover.cancel(), Screen::Normal);
}

#[test]
fn a_hangar_opened_during_the_last_copy_stops_the_commit() {
    let sim = Sim::new();
    sim.at(Step::Commit, Edge::Noted, |sim| {
        sim.open_hangar();
        true
    });
    let screen = drive(&mut sim.mover());
    assert!(matches!(screen, Screen::HangarOpened { .. }), "{screen:?}");
    assert!(!sim.new_file().exists());
}

#[test]
fn an_unanswered_stop_in_the_second_round_adds_no_tab_twice() {
    let (sim, before) = opened_with_a_tab();
    sim.world().on_stop = Some(OnStop::Lost);
    assert_eq!(drive(&mut sim.mover()), Screen::StillStopping);
    assert_eq!(drive(&mut sim.mover()), Screen::StillStopping);
    sim.hang_up();
    moved(&drive(&mut sim.mover()));
    assert_all_kept(&sim, &before);
    let new = read_json(&sim.new_file());
    let tabs = new["workspaces"][0]["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 4);
}

#[test]
fn a_tab_with_two_ids_and_no_program_keeps_both() {
    let sim = Sim::new();
    let mut document = read_json(&sim.old_file());
    document["workspaces"][1]["tabs"][0]["waiting_claude_session_id"] = conversation(9).into();
    write(&sim.old_file(), document.to_string());
    sim.world().end(shell(4));
    sim.world().sessions.retain(|s| s["id"] != 4);
    moved(&drive(&mut sim.mover()));
    let have = items_of(&sim.new_file());
    for n in [4, 9] {
        assert!(
            have.contains(&format!("id {}", conversation(n))),
            "{n} {have:?}"
        );
    }
}

#[test]
fn a_file_of_rusterm_seen_before_the_stop_stops_nothing() {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    sim.at(Step::LastCheck, Edge::Before, |sim| {
        write(&sim.new_file(), "{}");
        true
    });
    assert_eq!(drive(&mut sim.mover()), Screen::OwnFileAppeared);
    assert_eq!(sim.world().stops_received, 0);
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
}

// ----- the review of the processes -------------------------------------------

#[test]
fn the_way_back_says_why_in_words() {
    let sim = Sim::new();
    moved(&drive(&mut sim.mover()));
    sim.at(Step::MoveBack, Edge::Noted, |sim| {
        sim.open_hangar();
        true
    });
    let Err(Refusal::Failed(why)) = sim.mover().move_back() else {
        panic!("not refused");
    };
    assert!(!why.contains('{') && !why.contains("Found"), "{why}");
}

#[test]
fn after_an_unanswered_stop_a_restart_waits_and_restores_nothing() {
    let sim = Sim::new();
    sim.world().on_stop = Some(OnStop::Lost);
    sim.at(Step::StopSend, Edge::After, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    assert_eq!(sim.mover().start(&mut silent), Screen::StillStopping);
    assert!(!sim.old_file().exists());
    assert!(sim.world().killed.is_empty());
}

#[test]
fn a_tab_that_appears_just_before_the_empty_hangard_is_stopped_is_asked_about() {
    let sim = Sim::new();
    let mut once = true;
    sim.at(Step::Commit, Edge::Before, |sim| {
        {
            let mut world = sim.world();
            let program = sim.hangar_program();
            world
                .add(hangard_pid(), 1, &[&program, "daemon", "serve"])
                .started_us = 7;
            world.sessions.clear();
            world.layout.clear();
        }
        sim.listen();
        true
    });
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    sim.at(Step::Commit, Edge::Noted, move |sim| {
        if std::mem::take(&mut once) {
            sim.run_tab(7, "first", "late", Some(7));
        }
        true
    });
    let screen = sim.mover().start(&mut silent);
    assert!(matches!(screen, Screen::Confirm(_)), "{screen:?}");
    assert_eq!(sim.world().stops_received, 1);
}

#[test]
fn the_preview_channel_has_folders_of_its_own() {
    let sim = Sim::new();
    let sockets = sim.root.join("s");
    let env = Env::of_this_mac(
        &names::NEW,
        &names::OLD,
        true,
        &sim.home(),
        &sockets,
        own_uid(),
    )
    .unwrap();
    assert_eq!(env.data, sim.support("rusterm-preview"));
    assert_eq!(
        env.old.file,
        sim.support("hangar-preview").join("workspaces.json")
    );
    assert_eq!(env.old.program, "hangar-preview");
    let socket = |name: &str| sockets.join(format!("{name}-{}.sock", own_uid()));
    assert_eq!(env.daemon_socket, socket("rusterm-preview-pty"));
    assert_eq!(env.control_socket, socket("rusterm-preview-ctl"));
}

#[test]
fn the_way_back_gives_each_file_its_own_name() {
    let sim = Sim::new();
    let (sim2, _) = opened_with_a_tab();
    drop(sim2);
    sim.at(Step::Commit, Edge::Before, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    write(&sim.new_file(), "{}");
    write(&sim.data().join("incoming/next.json"), "{}");
    let _ = sim.mover().move_back();
    for name in [
        "workspaces.json.returned-to-hangar",
        "workspaces.json.incoming-returned-to-hangar",
        "workspaces.json.next-returned-to-hangar",
    ] {
        assert!(sim.data().join(name).exists(), "{name}");
    }
}

#[test]
fn a_window_that_opens_after_the_rename_is_found_before_the_stop() {
    let sim = Sim::new();
    sim.at(Step::SetAside, Edge::After, |sim| {
        sim.open_hangar();
        true
    });
    let mut mover = sim.mover();
    mover.start(&mut silent);
    mover.check(&mut silent);
    let screen = mover.confirm(&mut silent);
    assert!(
        !matches!(screen, Screen::Moved(_) | Screen::Normal),
        "{screen:?}"
    );
    assert_eq!(sim.world().stops_received, 0);
}

#[test]
fn a_rusterm_file_deleted_by_hand_after_a_move_is_an_ordinary_start() {
    let sim = Sim::new();
    moved(&drive(&mut sim.mover()));
    fs::remove_file(sim.new_file()).unwrap();
    let screen = sim.mover().start(&mut silent);
    assert!(
        !matches!(
            screen,
            Screen::FailedAfter { .. } | Screen::FailedBefore { .. }
        ),
        "{screen:?}"
    );
    assert!(sim.aside().exists());
}

#[test]
fn many_unclear_session_files_are_read_again_together() {
    // The clock is the one of the simulation, so this counts the readings.
    let waited = |files: u32| {
        let sim = Sim::new();
        for pid in (920..920 + files).map(made) {
            {
                let mut world = sim.world();
                let member = world.add(pid, claude(1), &["/bin/sleep"]);
                member.pgid = claude(1);
                member.sid = shell(1);
            }
            write(&sim.session_file(pid), "{");
        }
        let mut mover = sim.mover();
        mover.start(&mut silent);
        mover.check(&mut silent);
        mover.confirm(&mut silent);
        let waited = sim.world().elapsed;
        waited
    };
    let (none, one) = (waited(0), waited(1));
    assert!(one >= none + Duration::from_secs(1), "{none:?} {one:?}");
    assert_eq!(waited(6), one, "six files take as long as one");
}

// ----- the third review ----------------------------------------------------

/// What 0.6.2 makes of a file, by its `load` (version 1 only; a higher one is
/// left alone), and its `Saved`: the fields below and no others.
fn load_as_0_6_2(path: &Path) -> Result<Value, String> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let document: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    match document["version"].as_u64() {
        Some(1) => {}
        other => return Err(format!("0.6.2 leaves a file of version {other:?} alone")),
    }
    let allowed_top = [
        "version",
        "selected",
        "workspaces",
        "font_size",
        "workspace_sort",
        "features",
        "inspector_open",
    ];
    let allowed_workspace = [
        "name", "folder", "selected", "pinned", "tab_sort", "features", "tabs",
    ];
    let allowed_tab = [
        "tab_id",
        "folder",
        "pinned",
        "claude_session_id",
        "session_name",
        "former_name",
        "last_status",
        "task_summary",
        "features",
    ];
    let check = |value: &Value, allowed: &[&str], what: &str| -> Result<(), String> {
        for key in value.as_object().ok_or("not an object")?.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(format!("{what} has {key}, which 0.6.2 does not read"));
            }
        }
        Ok(())
    };
    check(&document, &allowed_top, "the file")?;
    let spaces = document["workspaces"].as_array().ok_or("no workspaces")?;
    if spaces.is_empty() {
        return Err("no workspace".into());
    }
    for space in spaces {
        check(space, &allowed_workspace, "a workspace")?;
        for tab in space["tabs"].as_array().ok_or("no tabs")? {
            check(tab, &allowed_tab, "a tab")?;
        }
    }
    Ok(document)
}

/// Every conversation that 0.6.2 would resume from the file.
fn resumed_by_0_6_2(path: &Path) -> BTreeSet<String> {
    let document = load_as_0_6_2(path).expect("0.6.2 reads the file");
    document["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|space| space["tabs"].as_array().unwrap())
        .filter_map(|tab| tab["claude_session_id"].as_str())
        .map(|id| format!("id {id}"))
        .collect()
}

#[test]
fn a_restored_merged_file_is_read_by_0_6_2_with_every_conversation() {
    for how in USES {
        let sim = set_aside_then(|_, document| document);
        let mut universe: BTreeSet<String> = items_of(&sim.aside())
            .into_iter()
            .filter(|item| item.starts_with("id "))
            .collect();
        use_hangar_as(&sim, how);
        universe.extend(
            items_of(&sim.old_file())
                .into_iter()
                .filter(|item| item.starts_with("id ")),
        );
        sim.mover().start(&mut silent);
        let resumed = resumed_by_0_6_2(&sim.old_file());
        let lost: Vec<_> = universe.difference(&resumed).collect();
        assert!(lost.is_empty(), "{how:?}: 0.6.2 would not resume {lost:?}");
    }
}

#[test]
fn the_way_back_after_hangar_was_used_is_read_by_0_6_2() {
    for how in USES {
        let sim = Sim::new();
        moved(&drive(&mut sim.mover()));
        use_hangar_as(&sim, how);
        sim.mover().move_back().expect("back");
        load_as_0_6_2(&sim.old_file()).unwrap_or_else(|e| panic!("{how:?}: {e}"));
    }
}

#[test]
fn the_stand_in_for_hangar_writes_version_1() {
    let sim = Sim::new();
    assert_eq!(read_json(&sim.old_file())["version"], 1);
    load_as_0_6_2(&sim.old_file()).expect("0.6.2 reads it");
}

/// A document with a second profile, whose desk is `inactive`.
fn with_profiles(sim: &Sim, selected: usize) -> Value {
    let mut document = read_json(&sim.old_file());
    let work = sim.work();
    let other = "0123456789abcdef0123456789abcdef";
    let desk = json!({
        "profile": { "id": other, "name": "Work", "features": {}, "compact": false,
                      "source": "oauth", "configured": true },
        "selected": 0,
        "workspaces": [ { "name": "w", "folder": work, "selected": 0, "tabs": [
            { "tab_id": "p", "folder": work, "auth_source": "oauth",
              "claude_session_id": conversation(9) } ] } ]
    });
    document["inactive"] = json!([desk]);
    document["profile_index"] = json!(selected);
    document
}

#[test]
fn desks_are_paired_by_profile_not_by_place() {
    let sim = Sim::new();
    write(
        &sim.old_file(),
        serde_json::to_vec_pretty(&with_profiles(&sim, 0)).unwrap(),
    );
    sim.at(Step::StopRush, Edge::Before, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    // The other file has the other profile selected: its desks come in the
    // other order.
    let base = read_json(&sim.aside());
    let mut theirs = base.clone();
    theirs["profile"] = base["inactive"][0]["profile"].clone();
    theirs["selected"] = base["inactive"][0]["selected"].clone();
    theirs["workspaces"] = base["inactive"][0]["workspaces"].clone();
    theirs["inactive"] = json!([{
        "profile": { "id": "default", "name": "Default", "features": {}, "compact": false,
                      "source": "native", "configured": true },
        "selected": base["selected"].clone(),
        "workspaces": base["workspaces"].clone()
    }]);
    theirs["profile_index"] = json!(1);
    theirs["workspaces"][0]["tabs"][0]["session_name"] = "renamed".into();
    write(&sim.old_file(), serde_json::to_vec_pretty(&theirs).unwrap());
    let screen = sim.mover().start(&mut silent);
    assert!(matches!(screen, Screen::Moved(_)), "{screen:?}");
    // The file of Rusterm keeps both desks, each tab on its own profile.
    let document = read_json(&sim.new_file());
    let text = document.to_string();
    assert!(text.contains("renamed"), "{text}");
    for desk in std::iter::once(&document).chain(document["inactive"].as_array().unwrap()) {
        let oauth = desk["profile"]["id"] != "default";
        for space in desk["workspaces"].as_array().unwrap() {
            for tab in space["tabs"].as_array().unwrap() {
                assert_eq!(tab["auth_source"] == "oauth", oauth, "{tab}");
            }
        }
    }
}

#[test]
fn a_profile_that_only_the_other_file_has_is_added() {
    let sim = set_aside_then(|_, document| document);
    write(
        &sim.old_file(),
        serde_json::to_vec_pretty(&with_profiles(&sim, 0)).unwrap(),
    );
    let screen = sim.mover().start(&mut silent);
    assert!(!matches!(screen, Screen::FailedAfter { .. }), "{screen:?}");
    assert!(items_of(&sim.old_file()).contains(&format!("id {}", conversation(9))));
}

#[test]
fn a_merge_that_is_not_valid_keeps_the_base_and_both_originals() {
    let sim = Sim::new();
    write(
        &sim.old_file(),
        serde_json::to_vec_pretty(&with_profiles(&sim, 0)).unwrap(),
    );
    sim.at(Step::LastCheck, Edge::Before, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    let older = fs::read(sim.aside()).unwrap();
    // Each file is valid; together two profiles would have the same name.
    let mut theirs = read_json(&sim.aside());
    theirs["inactive"][0]["profile"]["id"] = "fedcba9876543210fedcba9876543210".into();
    theirs["workspaces"][0]["tabs"][0]["session_name"] = "by-hangar".into();
    write(&sim.old_file(), serde_json::to_vec_pretty(&theirs).unwrap());
    let newer = fs::read(sim.old_file()).unwrap();
    let screen = sim.mover().start(&mut silent);
    assert!(!matches!(screen, Screen::FailedAfter { .. }), "{screen:?}");
    assert_eq!(fs::read(sim.old_file()).unwrap(), older);
    let kept: Vec<Vec<u8>> = fs::read_dir(sim.support("hangar"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("workspaces.json.hangar-")
        })
        .map(|e| fs::read(e.path()).unwrap())
        .collect();
    assert_eq!(kept, vec![newer]);
}

#[test]
fn a_place_without_conversations_never_gives_a_pin_to_a_tab_with_one() {
    let sim = set_aside_then(|_, document| document);
    let mut theirs = read_json(&sim.aside());
    // New random ids and a new order: the shell tab `b` is first now, pinned
    // and named, and has no conversation.
    let tabs = theirs["workspaces"][0]["tabs"].as_array_mut().unwrap();
    tabs.reverse();
    for (n, tab) in tabs.iter_mut().enumerate() {
        tab["tab_id"] = format!("random-{n}").into();
    }
    tabs.iter_mut()
        .find(|tab| tab["claude_session_id"].is_null())
        .map(|tab| {
            tab["pinned"] = json!(true);
            tab["session_name"] = "shell-by-hangar".into();
        })
        .unwrap();
    write(&sim.old_file(), serde_json::to_vec_pretty(&theirs).unwrap());
    sim.mover().start(&mut silent);
    let document = read_json(&sim.old_file());
    for tab in document["workspaces"][0]["tabs"].as_array().unwrap() {
        if tab["claude_session_id"] == conversation(1) {
            assert_ne!(tab["session_name"], "shell-by-hangar", "{tab}");
            assert_ne!(tab["pinned"], json!(true), "{tab}");
        }
    }
    assert!(fs::read_to_string(sim.old_file())
        .unwrap()
        .contains("shell-by-hangar"));
}

#[test]
fn the_same_conversation_in_two_tabs_keeps_the_pin_and_the_name() {
    let sim = set_aside_then(|_, document| document);
    let mut theirs = read_json(&sim.aside());
    let copy = theirs["workspaces"][0]["tabs"][0].clone();
    let mut second = copy.clone();
    second["tab_id"] = "again".into();
    second["pinned"] = json!(true);
    second["session_name"] = "second-name".into();
    theirs["workspaces"][0]["tabs"]
        .as_array_mut()
        .unwrap()
        .push(second);
    write(&sim.old_file(), serde_json::to_vec_pretty(&theirs).unwrap());
    sim.mover().start(&mut silent);
    let text = fs::read_to_string(sim.old_file()).unwrap();
    assert!(text.contains("second-name"), "the name is kept");
    assert!(items_of(&sim.old_file()).contains(&format!("pin {}", conversation(1))));
}

#[test]
fn the_selected_tab_stays_inside_its_workspace_after_tabs_moved_out() {
    let sim = set_aside_then(|_, document| document);
    let mut theirs = read_json(&sim.aside());
    let tabs = theirs["workspaces"][0]["tabs"].as_array_mut().unwrap();
    let moved: Vec<Value> = tabs.drain(..2).collect();
    theirs["workspaces"][1]["tabs"]
        .as_array_mut()
        .unwrap()
        .extend(moved);
    write(&sim.old_file(), serde_json::to_vec_pretty(&theirs).unwrap());
    sim.mover().start(&mut silent);
    let document = read_json(&sim.old_file());
    for space in document["workspaces"].as_array().unwrap() {
        let tabs = space["tabs"].as_array().unwrap().len() as u64;
        assert!(space["selected"].as_u64().unwrap() < tabs.max(1), "{space}");
    }
}

#[test]
fn cancel_before_the_stop_says_that_the_tabs_were_not_moved() {
    let sim = Sim::new();
    sim.at(Step::LastCheck, Edge::Before, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    let screen = sim.mover().cancel();
    assert!(matches!(screen, Screen::FailedBefore { .. }), "{screen:?}");
    assert!(sim.aside().exists());
}

// ----- the old rush daemon: the result of the stop is kept ------------------

#[test]
fn the_folder_of_the_old_rush_daemon_is_saved_and_carried_to_the_result() {
    let sim = Sim::new();
    sim.world().rush_source = Some("/old/rush".into());
    let report = match drive(&mut sim.mover()) {
        Screen::Moved(report) => report,
        other => panic!("{other:?}"),
    };
    let rush = report.old_rush();
    assert_eq!(rush.source(), Some(Path::new("/old/rush")));
    assert_eq!(rush.stopped, Stopped::Stopped);
    assert_eq!(sim.state()["rush_source"], "/old/rush");
}

#[test]
fn a_daemon_that_was_left_running_is_carried_with_its_folder() {
    let sim = Sim::new();
    sim.world().rush_left = Some("busy".into());
    sim.world().rush_source = Some("/old/rush".into());
    let Screen::Moved(report) = drive(&mut sim.mover()) else {
        panic!("not moved")
    };
    let rush = report.old_rush();
    assert_eq!(rush.stopped, Stopped::LeftRunning("busy".into()));
    assert_eq!(rush.source(), Some(Path::new("/old/rush")));
}

#[test]
fn a_stop_that_is_saved_is_not_done_again_after_an_interruption() {
    let sim = Sim::new();
    sim.world().rush_source = Some("/old/rush".into());
    sim.at(Step::StopRush, Edge::After, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    let Screen::Moved(report) = drive(&mut sim.mover()) else {
        panic!("not moved")
    };
    assert_eq!(sim.world().rush_stops, 1);
    assert_eq!(report.old_rush().source(), Some(Path::new("/old/rush")));
}

#[test]
fn a_stop_that_was_not_saved_is_done_again() {
    let sim = Sim::new();
    sim.world().rush_source = Some("/old/rush".into());
    sim.at(Step::StopRush, Edge::Before, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    let Screen::Moved(report) = drive(&mut sim.mover()) else {
        panic!("not moved")
    };
    assert_eq!(sim.world().rush_stops, 1);
    assert_eq!(report.old_rush().source(), Some(Path::new("/old/rush")));
}

#[test]
fn the_second_round_stops_the_daemon_that_the_opened_hangar_started() {
    let (sim, _) = opened_with_a_tab();
    sim.world().rush_source = Some("/old/rush-2".into());
    let Screen::Moved(report) = drive(&mut sim.mover()) else {
        panic!("not moved")
    };
    assert_eq!(sim.world().rush_stops, 2);
    assert_eq!(report.old_rush().source(), Some(Path::new("/old/rush-2")));
}

// ----- fourth review --------------------------------------------------------

/// A move that stands in `stop_send` with no list, with these marks.
fn cancel_at_stop_send(mark: &str) -> Screen {
    let sim = Sim::new();
    sim.at(Step::StopSend, Edge::Before, |_| false);
    drive(&mut sim.mover());
    sim.hooks.lock().unwrap().clear();
    let mut state = sim.state();
    assert_eq!(state["step"], "stop_send");
    state.as_object_mut().unwrap().remove("processes");
    state[mark] = json!(true);
    write(&sim.data().join("move.json"), state.to_string());
    sim.mover().cancel()
}

#[test]
fn cancel_after_the_stop_was_sent_does_not_say_that_the_tabs_were_not_moved() {
    for mark in ["stop_unanswered", "stop_accepted", "again"] {
        let screen = cancel_at_stop_send(mark);
        assert!(
            !matches!(screen, Screen::FailedBefore { .. }),
            "{mark}: {screen:?}"
        );
    }
}

#[test]
fn a_failed_save_after_the_stop_is_said_and_the_stop_is_done_again() {
    let sim = Sim::new();
    sim.world().rush_source = Some("/old/rush".into());
    sim.world().fail_after_rush_stop = true;
    let screen = drive(&mut sim.mover());
    assert!(matches!(screen, Screen::FailedAfter { .. }), "{screen:?}");
    let Screen::Moved(report) = drive(&mut sim.mover()) else {
        panic!("not moved")
    };
    assert_eq!(sim.world().rush_stops, 2);
    assert_eq!(report.old_rush().source(), Some(Path::new("/old/rush")));
}

#[test]
fn a_daemon_that_is_left_running_in_the_second_round_is_reported() {
    let (sim, _) = opened_with_a_tab();
    sim.world().rush_left = Some("busy".into());
    let Screen::Moved(report) = drive(&mut sim.mover()) else {
        panic!("not moved")
    };
    assert_eq!(sim.world().rush_stops, 2);
    assert_eq!(report.rush_left.as_deref(), Some("busy"));
}

#[test]
fn an_env_on_a_temporary_folder_looks_only_there_for_the_old_rush_daemon() {
    let sim = Sim::new();
    let tmp = sim.root.join("s");
    let env = Env::of_this_mac(
        &names::NEW,
        &names::OLD,
        false,
        &sim.home(),
        &tmp,
        own_uid(),
    )
    .unwrap();
    // Checked first: nothing below may run with another folder.
    assert_eq!(env.tmp, tmp);
    let folder = tmp.join(format!("hangar-rush-{}", own_uid()));
    write(&folder.join("stats.json"), "{}");
    let rush = (env.stop_rush)();
    assert_eq!(rush.source(), Some(folder.as_path()));
}

#[test]
fn the_rush_result_is_kept_after_done_until_the_import_is_noted() {
    let sim = Sim::new();
    sim.world().rush_left = Some("busy".into());
    sim.world().rush_source = Some("/old/rush".into());
    moved(&drive(&mut sim.mover()));
    // The next start after a file of Rusterm was deleted by hand resets.
    fs::remove_file(sim.new_file()).unwrap();
    sim.mover().start(&mut silent);
    let pending = sim.mover().pending_import().expect("not noted yet");
    assert_eq!(pending.source(), Some(Path::new("/old/rush")));
    assert_eq!(pending.stopped, Stopped::LeftRunning("busy".into()));
    sim.mover().note_import().unwrap();
    assert!(sim.mover().pending_import().is_none());
    assert!(sim.state().get("rush_source").is_none());
    assert!(sim.state().get("rush_left").is_none());
}

#[test]
fn a_new_move_keeps_an_import_that_was_not_noted() {
    let sim = Sim::new();
    sim.world().rush_source = Some("/old/rush".into());
    moved(&drive(&mut sim.mover()));
    // The old app was used again and wrote its file.
    write(&sim.old_file(), fs::read(sim.aside()).unwrap());
    sim.mover().move_in(true).unwrap();
    // The old daemon is gone: the second stop names no folder.
    sim.world().rush_source = None;
    let Screen::Moved(report) = drive(&mut sim.mover()) else {
        panic!("not moved")
    };
    assert_eq!(report.old_rush().source(), Some(Path::new("/old/rush")));
}

/// A file for the old place that is valid and cannot be merged with the file
/// that was set aside: two profiles would have the same name.
fn not_mergeable(sim: &Sim) -> Vec<u8> {
    let mut theirs = read_json(&sim.aside());
    theirs["inactive"][0]["profile"]["id"] = "fedcba9876543210fedcba9876543210".into();
    theirs["workspaces"][0]["tabs"][0]["session_name"] = "by-hangar".into();
    serde_json::to_vec_pretty(&theirs).unwrap()
}

fn with_two_profiles() -> Sim {
    let sim = Sim::new();
    write(
        &sim.old_file(),
        serde_json::to_vec_pretty(&with_profiles(&sim, 0)).unwrap(),
    );
    sim
}

#[test]
fn a_commit_that_cannot_merge_names_the_file_that_was_kept() {
    let sim = with_two_profiles();
    sim.at(Step::Commit, Edge::Before, |sim| {
        write(&sim.old_file(), not_mergeable(sim));
        true
    });
    let Screen::Moved(report) = drive(&mut sim.mover()) else {
        panic!("not moved")
    };
    assert_eq!(report.unmerged, Some(sim.old_file()));
}

#[test]
fn the_way_back_that_cannot_merge_names_the_file_that_was_kept() {
    let sim = with_two_profiles();
    moved(&drive(&mut sim.mover()));
    let theirs = not_mergeable(&sim);
    write(&sim.old_file(), &theirs);
    let returned = sim.mover().move_back().unwrap();
    let kept = returned.unmerged.expect("a file was kept");
    assert_eq!(fs::read(kept).unwrap(), theirs);
}

#[test]
fn a_restore_that_cannot_merge_says_which_file_was_kept() {
    let sim = with_two_profiles();
    sim.world().on_stop = Some(OnStop::Refuse);
    sim.at(Step::StopSend, Edge::Before, |sim| {
        write(&sim.old_file(), not_mergeable(sim));
        true
    });
    let Screen::FailedBefore { reason } = drive(&mut sim.mover()) else {
        panic!("the stop was refused")
    };
    assert!(reason.contains("workspaces.json.hangar-"), "{reason}");
}

// ----- what the two commands say ----------------------------------------------

/// Answers a question late, so that the clock is in another second.
struct Late<'a>(&'a [u8]);

impl io::Read for Late<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.read(buffer)
    }
}

impl BufRead for Late<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        std::thread::sleep(Duration::from_millis(1100));
        Ok(self.0)
    }
    fn consume(&mut self, amount: usize) {
        self.0.consume(amount);
    }
}

/// Exit code, output and errors of `move-in` with an answer.
fn say_move_in(mover: &mut Mover, yes: bool, input: &mut impl BufRead) -> (i32, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = rusterm::cli::move_in_with(mover, yes, input, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

fn say_move_back(mover: &mut Mover) -> (i32, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = rusterm::cli::move_back_with(mover, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

/// The files of Rusterm that `move-in` set aside.
fn set_aside_by_move_in(sim: &Sim) -> Vec<PathBuf> {
    fs::read_dir(sim.data())
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().contains(".before-move-"))
        })
        .collect()
}

const OWN: &str = "{\"version\":2,\"selected\":0,\"workspaces\":[]}";

#[test]
fn move_in_asks_with_the_name_that_the_file_then_gets() {
    let sim = Sim::new();
    write(&sim.new_file(), OWN);
    let (code, out, err) = say_move_in(&mut sim.mover(), false, &mut Late(b"y\n"));
    assert_eq!((code, err.as_str()), (0, ""));
    let kept = set_aside_by_move_in(&sim);
    assert_eq!(kept.len(), 1, "{kept:?}");
    let app = names::APP;
    assert_eq!(
        out,
        format!(
            "{app}'s own tabs are not merged. Its file is set aside as {}, not deleted.\n\
             Move in now? [y/N] Open {app} to move your tabs.\n",
            kept[0].display()
        )
    );
    assert_eq!(fs::read_to_string(&kept[0]).unwrap(), OWN);
    assert!(!sim.new_file().exists());
}

#[test]
fn move_in_asks_with_a_name_that_is_not_taken() {
    let sim = Sim::new();
    write(&sim.new_file(), OWN);
    // Each second of the next minute has a file from an earlier `move-in`.
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    for second in now..now + 60 {
        write(
            &sim.data()
                .join(format!("workspaces.json.before-move-{second}")),
            "earlier",
        );
    }
    let (code, out, _) = say_move_in(&mut sim.mover(), false, &mut &b"y\n"[..]);
    assert_eq!(code, 0);
    let kept: Vec<_> = set_aside_by_move_in(&sim)
        .into_iter()
        .filter(|path| fs::read_to_string(path).unwrap() == OWN)
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(
        out.contains(&format!("set aside as {}, not deleted.", kept[0].display())),
        "{out}"
    );
}

#[test]
fn move_in_that_is_not_confirmed_changes_nothing() {
    for answer in ["n\n", "\n", ""] {
        let sim = Sim::new();
        write(&sim.new_file(), OWN);
        let (code, out, err) = say_move_in(&mut sim.mover(), false, &mut answer.as_bytes());
        assert_eq!(code, 1);
        assert!(out.ends_with("Move in now? [y/N] "), "{out}");
        assert_eq!(
            err,
            format!("{} move-in: nothing was changed.\n", names::CLI)
        );
        assert_eq!(fs::read_to_string(sim.new_file()).unwrap(), OWN);
        assert!(set_aside_by_move_in(&sim).is_empty());
    }
}

#[test]
fn the_way_back_says_where_a_file_that_was_not_merged_is() {
    let sim = with_two_profiles();
    moved(&drive(&mut sim.mover()));
    let theirs = not_mergeable(&sim);
    write(&sim.old_file(), &theirs);
    let (code, out, err) = say_move_back(&mut sim.mover());
    assert_eq!((code, err.as_str()), (0, ""));
    let line = out.lines().nth(1).expect("a second line");
    let kept = line
        .strip_prefix(&format!(
            "{}'s tab file could not be merged. It is kept as ",
            names::OLD.app
        ))
        .and_then(|rest| rest.strip_suffix('.'))
        .unwrap_or_else(|| panic!("{out}"));
    assert_eq!(fs::read(kept).unwrap(), theirs);
}

#[test]
fn the_way_back_names_the_command_that_ends_the_conversations() {
    let sim = Sim::new();
    moved(&drive(&mut sim.mover()));
    let id = conversation(1);
    sim.world()
        .add(made(904), 1, &["/usr/local/bin/claude", "--resume", &id]);
    let (code, out, err) = say_move_back(&mut sim.mover());
    assert_eq!((code, out.as_str()), (1, ""));
    assert_eq!(
        err.lines().nth(1),
        Some(
            format!(
                "To use {} again, first end them: run claude agents.",
                names::OLD.app
            )
            .as_str()
        ),
        "{err}"
    );
}

#[test]
fn a_running_rusterm_is_said_with_one_text() {
    let text = format!("{} is still running. Quit it first.", names::APP);
    let sim = Sim::new();
    // Another one holds the lock.
    let _first = sim.mover();
    let busy = Mover::open(sim.env()).err().expect("the lock is held");
    assert!(matches!(busy, OpenError::Busy { .. }));
    assert_eq!(rusterm::cli::open_refusal(&busy), text);
    // The background program answers.
    let sim = Sim::new();
    let _held = UnixListener::bind(sim.env().daemon_socket).unwrap();
    let (code, _, err) = say_move_in(&mut sim.mover(), true, &mut io::empty());
    assert_eq!(code, 1);
    assert_eq!(err, format!("{} move-in: {text}\n", names::CLI));
}

// ----- the window of the move and the starts after it (5.0) -----------------

use rusterm::move_view::{app, begin, Begin, Outside};
use rusterm::old_rush::Import;
use weave_desktop::testing::Harness;

/// This program in the process table: a start from Finder.
const ME: u32 = made(950);

type Log = Arc<Mutex<Vec<String>>>;

fn said(log: &Log) -> Vec<String> {
    log.lock().unwrap().clone()
}

/// What the move does outside, written down. The service starts unless `down`.
fn outside(log: &Log, down: &Arc<Mutex<bool>>) -> Outside {
    let note = |what: &str| {
        let (log, what) = (log.clone(), what.to_owned());
        move || log.lock().unwrap().push(what.clone())
    };
    let (import, service) = (note("import"), note("service"));
    let (relaunch, old) = (note("relaunch"), note("old app"));
    let down = Arc::clone(down);
    Outside {
        import: Box::new(move |_| {
            import();
            Some(Import::Ok)
        }),
        start_service: Box::new(move || {
            service();
            if *down.lock().unwrap() {
                Err("no".into())
            } else {
                Ok(())
            }
        }),
        relaunch: Box::new(move || {
            relaunch();
            true
        }),
        open_old: Box::new(move || {
            old();
            true
        }),
    }
}

/// A start of Rusterm. The lock can look held for a moment, as in
/// [`open_released`].
fn start(sim: &Sim, log: &Log, down: &Arc<Mutex<bool>>) -> Begin {
    sim.world().add(ME, 1, &["/x/rusterm"]);
    for _ in 0..200 {
        let raised = std::cell::Cell::new(false);
        let raise = |_| {
            raised.set(true);
            true
        };
        let begun = begin(Some(sim.env()), outside(log, down), ME, &raise, &|| {
            panic!("started again")
        });
        if !raised.get() {
            return begun;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the lock is held");
}

fn window(begun: Begin) -> Harness {
    let Begin::Window(moving) = begun else {
        panic!("no window of the move");
    };
    Harness::open(1280., 800., move |wake| {
        app(move || wake.wake(), &names::NEW, *moving)
    })
}

fn until(window: &mut Harness, what: &str, mut done: impl FnMut(&Harness) -> bool) {
    for _ in 0..1500 {
        window.draw();
        if done(window) {
            return;
        }
        window.take_wake(Duration::from_millis(10));
    }
    panic!("never happened: {what}");
}

fn press(window: &mut Harness, id: &str) {
    until(window, id, |w| {
        let dom = w.runtime().dom();
        dom.by_id(id)
            .is_some_and(|node| !dom.get(node).unwrap().is_disabled())
    });
    window.runtime_mut().activate(id).expect(id);
}

#[test]
fn the_window_moves_all_tabs_and_imports_before_it_starts_the_service() {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    sim.world().rush_source = Some(PathBuf::from("/x/old-rush"));
    let (log, down) = (Log::default(), Arc::default());
    let mut shown = window(start(&sim, &log, &down));
    press(&mut shown, "move-stop");
    until(&mut shown, "asked", |w| {
        let dom = w.runtime().dom();
        dom.by_id("move-dialog-confirm")
            .is_some_and(|id| !dom.get(id).unwrap().is_disabled())
    });
    assert!(said(&log).is_empty());
    assert_eq!(sim.world().stops_received, 0);
    press(&mut shown, "move-dialog-confirm");
    until(&mut shown, "opened again", |_| {
        said(&log).last().is_some_and(|last| last == "relaunch")
    });
    assert_eq!(said(&log), ["import", "service", "relaunch"]);
    assert_all_kept(&sim, &before);
    // The lock is free before the new start needs it.
    let begun = start(&sim, &log, &down);
    assert!(matches!(begun, Begin::Usual(Some(_))), "the report is due");
    assert_eq!(said(&log).len(), 3, "nothing is done twice");
}

#[test]
fn a_crash_after_the_commit_goes_on_with_the_import_and_the_service() {
    let sim = Sim::new();
    sim.world().rush_source = Some(PathBuf::from("/x/old-rush"));
    moved(&drive(&mut sim.mover()));
    let (log, down) = (Log::default(), Arc::default());
    let mut shown = window(start(&sim, &log, &down));
    until(&mut shown, "opened again", |_| said(&log).len() == 3);
    assert_eq!(said(&log), ["import", "service", "relaunch"]);
}

#[test]
fn a_service_that_does_not_start_imports_once_and_can_be_tried_again() {
    let sim = Sim::new();
    sim.world().rush_source = Some(PathBuf::from("/x/old-rush"));
    moved(&drive(&mut sim.mover()));
    let (log, down) = (Log::default(), Arc::new(Mutex::new(true)));
    let mut shown = window(start(&sim, &log, &down));
    press(&mut shown, "move-again");
    *down.lock().unwrap() = false;
    until(&mut shown, "said", |_| {
        said(&log).contains(&"service".into())
    });
    for _ in 0..50 {
        if said(&log).contains(&"relaunch".into()) {
            break;
        }
        if shown.runtime().dom().by_id("move-again").is_some() {
            press(&mut shown, "move-again");
        }
        shown.take_wake(Duration::from_millis(50));
        shown.draw();
    }
    let log = said(&log);
    assert_eq!(log.iter().filter(|one| *one == "import").count(), 1);
    assert_eq!(log.last().unwrap(), "relaunch");
}

#[test]
fn open_hangar_restores_the_old_file_before_it_opens_it() {
    let sim = Sim::new();
    let before = fs::read(sim.old_file()).unwrap();
    moved(&drive(&mut sim.mover()));
    assert!(!sim.old_file().exists());
    let (log, down) = (Log::default(), Arc::new(Mutex::new(true)));
    let mut shown = window(start(&sim, &log, &down));
    // The process of this test is the real one: `ME` would be a second Rusterm.
    sim.world().end(ME);
    press(&mut shown, "move-open-old");
    until(&mut shown, "the old app", |_| {
        said(&log).contains(&"old app".into())
    });
    assert_eq!(fs::read(sim.old_file()).unwrap(), before);
    assert!(!sim.new_file().exists());
}

#[test]
fn the_report_is_due_until_it_was_seen() {
    let sim = Sim::new();
    moved(&drive(&mut sim.mover()));
    let (log, down) = (Log::default(), Arc::default());
    assert_eq!(sim.mover().after(), Some(After::Service));
    for due in [After::Tabs, After::Report] {
        sim.mover().set_after(Some(due)).unwrap();
        assert_eq!(sim.mover().after(), Some(due));
        assert!(!sim.mover().needs_window());
        let begun = start(&sim, &log, &down);
        assert!(matches!(begun, Begin::Usual(Some(_))), "{due:?}");
    }
    sim.mover().set_after(None).unwrap();
    assert!(matches!(start(&sim, &log, &down), Begin::Usual(None)));
    assert!(said(&log).is_empty());
}

fn words(window: &Harness) -> String {
    let dom = window.runtime().dom();
    let mut all = String::new();
    let mut left: Vec<_> = dom.by_id("window").into_iter().collect();
    while let Some(id) = left.pop() {
        all.push_str(dom.get(id).unwrap().name());
        all.push('\n');
        left.extend(dom.children(id));
    }
    all
}

/// An empty Rusterm beside the tabs of Hangar would write a file of its own,
/// and the move would never be offered again.
#[test]
fn a_start_that_cannot_look_shows_the_reason_and_no_empty_app() {
    let sim = Sim::new();
    // A file is where the folder of Rusterm belongs.
    write(&sim.data(), "");
    let (log, down) = (Log::default(), Arc::default());
    let mut shown = window(start(&sim, &log, &down));
    until(&mut shown, "failed", |w| {
        words(w).contains("Rusterm did not open your tabs yet: ")
    });
    assert!(!words(&shown).contains("stopped"), "{}", words(&shown));
    fs::remove_file(sim.data()).unwrap();
    press(&mut shown, "move-again");
    until(&mut shown, "found", |w| {
        words(w).contains("found your Hangar tabs")
    });
    assert!(said(&log).is_empty());
}

/// The old file has its other name here, so opening Hangar is no way on.
#[test]
fn a_move_that_stopped_with_the_file_aside_does_not_send_the_user_to_hangar() {
    let sim = Sim::new();
    sim.at(Step::LastCheck, Edge::Before, |sim| {
        sim.world().unreadable = true;
        true
    });
    let (log, down) = (Log::default(), Arc::default());
    let mut shown = window(start(&sim, &log, &down));
    press(&mut shown, "move-stop");
    press(&mut shown, "move-dialog-confirm");
    until(&mut shown, "failed", |w| {
        words(w).contains("cannot list the processes")
    });
    assert!(!sim.old_file().exists());
    let said = words(&shown);
    assert!(!said.contains("have not changed"), "{said}");
    assert!(!said.contains("open Hangar."), "{said}");
}

/// The disk is full from the last check on: neither it nor "idle" is written,
/// so `move.json` still names a move, and Hangar can be used again.
#[test]
fn a_file_that_is_back_is_said_also_when_idle_was_not_written() {
    for tabs in [true, false] {
        let sim = Sim::new();
        if !tabs {
            let program = hangard_pid();
            fs::remove_file(sim.socket()).unwrap();
            sim.world().end(program);
        }
        for step in [Step::SetAside, Step::Restore] {
            sim.at(step, Edge::After, |sim| {
                sim.world().fail_in = Some(0);
                true
            });
        }
        let (log, down) = (Log::default(), Arc::default());
        let mut shown = window(start(&sim, &log, &down));
        press(&mut shown, "move-stop");
        if tabs {
            press(&mut shown, "move-dialog-confirm");
        }
        until(&mut shown, "failed", |w| words(w).contains("Try again"));
        assert!(sim.old_file().exists());
        assert!(
            words(&shown).contains("Your tabs were not moved"),
            "{tabs}: {}",
            words(&shown)
        );
    }
}

/// Its tabs are not behind the lock of a move that ended long ago.
#[test]
fn a_rusterm_in_use_starts_also_when_the_lock_cannot_be_opened() {
    let sim = Sim::new();
    moved(&drive(&mut sim.mover()));
    let lock = sim.data().join("move.lock");
    let block = |blocked: bool| {
        if blocked {
            fs::remove_file(&lock).unwrap();
            fs::create_dir(&lock).unwrap();
        } else {
            fs::remove_dir(&lock).unwrap();
        }
    };
    let begun = || start(&sim, &Log::default(), &Arc::default());
    // Something is due: the window says what is wrong.
    block(true);
    assert!(matches!(begun(), Begin::Window(_)));
    block(false);
    sim.mover().set_after(None).unwrap();
    block(true);
    assert!(matches!(begun(), Begin::Usual(None)));
    // Also when Rusterm never moved anything.
    fs::remove_file(sim.data().join("move.json")).unwrap();
    assert!(matches!(begun(), Begin::Usual(None)));
    fs::remove_file(sim.new_file()).unwrap();
    assert!(matches!(begun(), Begin::Window(_)));
}

/// The first start after the move, with a tab that runs. Nothing may reach
/// that tab before the user sees it.
#[test]
fn the_report_keeps_the_keys_from_the_tabs_and_the_window_can_be_closed() {
    use surface_app::{Key, KeyPress, Modifiers};
    let sim = Sim::new();
    moved(&drive(&mut sim.mover()));
    sim.mover().set_after(Some(After::Tabs)).unwrap();
    let (log, down) = (Log::default(), Arc::default());
    let Begin::Usual(Some(arrival)) = start(&sim, &log, &down) else {
        panic!("no report");
    };
    let socket = sim.root.join("s/pty.sock");
    let server = rusterm::daemon::DaemonServer::start(&socket).expect("a background program");
    let at = socket.clone();
    let mut window = Harness::open(1280., 800., move |wake| {
        rusterm::live_app_after_move(
            move || wake.wake(),
            || {
                let mut options = rusterm::terminal::SpawnOptions::new("/bin/sh", "/")
                    .args(["-c", "echo ready; exec cat"])
                    .env("PATH", "/usr/bin:/bin");
                options.alone();
                Ok(rusterm::Launch {
                    options,
                    fallback: false,
                })
            },
            surface_platform::Clipboard::memory(),
            None,
            Arc::new(rusterm::notify::NoopNotifier),
            at,
            Some(arrival),
        )
    });
    let has = |w: &Harness, id: &str| w.runtime().dom().by_id(id).is_some();
    until(&mut window, "the report", |w| has(w, "move-show"));
    until(&mut window, "a tab", |_| {
        server.state().list_sessions().len() == 1
    });
    let command = Modifiers {
        meta: true,
        ..Modifiers::default()
    };
    for key in ["w", "t", "v", "k", "j", ","] {
        let press = KeyPress::new(Key::Character(key.into()), command);
        let _ = window.runtime_mut().key(&press).unwrap();
        assert!(!window.runtime_mut().shortcut(&press).unwrap(), "{key}");
        window.draw();
        assert!(has(&window, "move-show"), "{key}");
    }
    assert_eq!(server.state().list_sessions().len(), 1);

    // A close has to be answered where the user can see it.
    assert!(!window.runtime_mut().request_close().unwrap());
    window.draw();
    assert!(has(&window, "quit-dialog") && has(&window, "move-show"));
    window.runtime_mut().activate("quit-cancel").unwrap();
    window.draw();
    assert!(!has(&window, "quit-dialog") && has(&window, "move-show"));

    window.runtime_mut().activate("move-show").unwrap();
    until(&mut window, "the tab", |w| has(w, "terminal-grid-0"));
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
    assert!(!has(&window, "settings-dialog"));
    drop(window);
    server.shutdown();
    server.join();
}

/// The same report after the page of the wait (#352): the lock of the move goes
/// along, and what was pressed in the wait does not open the settings over it.
#[test]
fn the_report_comes_after_the_page_of_the_wait() {
    let sim = Sim::new();
    moved(&drive(&mut sim.mover()));
    sim.mover().set_after(Some(After::Tabs)).unwrap();
    let (log, down) = (Log::default(), Arc::default());
    let Begin::Usual(Some(arrival)) = start(&sim, &log, &down) else {
        panic!("no report");
    };
    let socket = sim.root.join("s/pty.sock");
    let server = rusterm::daemon::DaemonServer::start(&socket).expect("a background program");
    let mut shell = rusterm::terminal::SpawnOptions::new("/bin/sh", "/")
        .args(["-c", "echo ready; exec cat"])
        .env("PATH", "/usr/bin:/bin");
    shell.alone();
    let mut host = start_host::Host::open(socket, shell, Some(arrival));
    assert_eq!(host.texts(), "", "the report did not wait");
    host.command(",");
    host.wait("report", |h| h.has("move-show"));
    assert!(!host.has("app-settings-close"));
    host.press("move-show");
    host.wait("tab", |h| h.grid(0).contains("ready"));
    host.serve_for(Duration::from_millis(300));
    assert!(!host.has("app-settings-close"));
    drop(host);
    server.shutdown();
    server.join();
}

#[test]
fn only_an_old_installation_or_an_open_move_gets_the_window() {
    let sim = Sim::new();
    assert!(sim.mover().needs_window(), "old tabs run");
    // Nothing of the old app: no file, no program, no socket.
    let program = hangard_pid();
    fs::remove_file(sim.old_file()).unwrap();
    fs::remove_file(sim.socket()).unwrap();
    sim.world().end(program);
    assert!(!sim.mover().needs_window(), "a first start");
    let (log, down) = (Log::default(), Arc::default());
    assert!(matches!(start(&sim, &log, &down), Begin::Usual(None)));
    // Rusterm's own file beside an old installation: it does not ask.
    let sim = Sim::new();
    write(&sim.new_file(), "{}");
    assert!(!sim.mover().needs_window());
    write(&sim.data().join("move.json"), "broken");
    assert!(sim.mover().needs_window(), "a state that cannot be read");
}

#[test]
fn an_interrupted_move_gets_the_window_at_each_step() {
    for (step, edge) in points() {
        let sim = Sim::new();
        sim.at(step, edge, |_| false);
        let _ = drive(&mut sim.mover());
        sim.hooks.lock().unwrap().clear();
        let mut mover = sim.mover();
        let needs = mover.needs_window();
        let screen = mover.start(&mut silent);
        assert_eq!(
            needs,
            screen != Screen::Normal,
            "{step:?} {edge:?}: {screen:?}"
        );
    }
}

#[test]
fn a_second_start_brings_the_first_window_to_the_front() {
    let sim = Sim::new();
    let _first = sim.mover();
    let (log, down) = (Log::default(), Arc::default());
    let raised = Mutex::new(Vec::new());
    let raise = |pid| {
        raised.lock().unwrap().push(pid);
        true
    };
    let begun = begin(Some(sim.env()), outside(&log, &down), ME, &raise, &|| {
        panic!("started again")
    });
    assert!(matches!(begun, Begin::End(0)));
    assert_eq!(*raised.lock().unwrap(), [std::process::id()]);
}

#[test]
fn a_start_in_an_old_tab_starts_again_outside_of_it() {
    let sim = Sim::new();
    // `rusterm` typed in the shell of the first tab.
    sim.world().add(ME, shell(1), &["/x/rusterm"]);
    let (log, down) = (Log::default(), Arc::default());
    for (works, code) in [(true, 0), (false, 1)] {
        let again = Mutex::new(0);
        let begun = begin(
            Some(sim.env()),
            outside(&log, &down),
            ME,
            &|_| panic!("raised"),
            &|| {
                // The new one needs the lock.
                drop(sim.mover());
                *again.lock().unwrap() += 1;
                works
            },
        );
        assert!(matches!(begun, Begin::End(got) if got == code));
        assert_eq!(*again.lock().unwrap(), 1);
    }
    assert!(!sim.data().join("move.json").exists());
}

#[test]
fn the_confirmation_counts_the_tabs_and_names_the_background_conversation() {
    let sim = Sim::new();
    // Tab `d` keeps conversation 4, and a background job has it.
    sim.world().add(made(801), 1, &["/usr/local/bin/claude"]);
    write(
        &sim.session_file(made(801)),
        json!({ "pid": made(801), "sessionId": conversation(4), "kind": "bg" }).to_string(),
    );
    let mut mover = sim.mover();
    let _ = mover.start(&mut silent);
    let Screen::Confirm(asked) = mover.check(&mut silent) else {
        panic!("not asked");
    };
    assert_eq!((asked.tabs, asked.resumable, asked.others), (4, 3, 1));
    assert_eq!(asked.background, ["name-d"]);
    // The tabs hold their own conversations, and that is no background.
    let sim = Sim::new();
    let mut mover = sim.mover();
    let _ = mover.start(&mut silent);
    let Screen::Confirm(asked) = mover.check(&mut silent) else {
        panic!("not asked");
    };
    assert!(asked.background.is_empty(), "{:?}", asked.background);
}

#[test]
fn what_a_screen_says_beside_its_own_values() {
    let sim = Sim::new();
    let around = sim.mover().around();
    assert_eq!(around.running, Some(4));
    assert_eq!((around.resumable, around.others), (3, 1));
    assert_eq!(around.unanswered, None);
    moved(&drive(&mut sim.mover()));
    assert_eq!(sim.mover().around().running, Some(0));
    assert_eq!(sim.mover().moving(), 4);

    let sim = Sim::new();
    sim.world().silent = usize::MAX;
    let around = sim.mover().around();
    assert_eq!(around.running, None);
    assert_eq!(around.unanswered, Some(5), "the time it was asked for");
}

/// The files below a folder, with their bytes.
fn all_files(folder: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut all = std::collections::BTreeMap::new();
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            all.extend(all_files(&path));
        } else if let Ok(bytes) = fs::read(&path) {
            all.insert(path, bytes);
        }
    }
    all
}

#[test]
fn the_button_and_the_command_give_the_same_answer() {
    type Change = fn(&Sim);
    let cases: [(&str, Change); 5] = [
        ("free", |_| {}),
        ("held", |sim| {
            let id = conversation(1);
            sim.world()
                .add(made(904), 1, &["/usr/local/bin/claude", "--resume", &id]);
        }),
        ("an old window", |sim| {
            let program = sim.hangar_program();
            sim.world().add(made(9000), 1, &[&program]);
        }),
        ("Rusterm", |sim| {
            sim.world().add(made(905), 1, &["/x/rusterm"]);
        }),
        ("no list", |sim| sim.world().unreadable = true),
    ];
    for (what, change) in cases {
        let sim = Sim::new();
        moved(&drive(&mut sim.mover()));
        change(&sim);
        let mut mover = sim.mover();
        let before = all_files(&sim.home());
        let button = mover.way_back();
        assert!(all_files(&sim.home()) == before, "{what}: it only looks");
        assert_eq!(button.is_ok(), what == "free", "{what}: {button:?}");
        assert_eq!(button, mover.move_back().map(|_| ()), "{what}");
    }
}

#[test]
fn the_profile_of_a_held_conversation_has_its_name() {
    let sim = Sim::new();
    with_profile(&sim);
    assert_eq!(sim.mover().profile_name(PROFILE).as_deref(), Some("Work"));
    moved(&drive(&mut sim.mover()));
    assert_eq!(sim.mover().profile_name(PROFILE).as_deref(), Some("Work"));
    assert_eq!(sim.mover().profile_name("other"), None);
}

#[test]
fn start_without_them_changes_nothing_of_the_old_app() {
    let sim = Sim::new();
    fs::write(sim.old_file(), "broken").unwrap();
    let old = all_files(&sim.support("hangar"));
    let mut mover = sim.mover();
    assert_eq!(mover.start(&mut silent), Screen::FileUnreadable);
    mover.start_without().unwrap();
    assert_eq!(read_json(&sim.new_file())["version"], 2);
    assert!(mover.start_without().is_err(), "never over a file");
    assert!(!mover.needs_window());
    assert_eq!(mover.start(&mut silent), Screen::Normal);
    assert_eq!(all_files(&sim.support("hangar")), old);
    assert_eq!(sim.world().stops_received, 0);
}

/// Another answer than the window gives would open Rusterm again and again.
#[test]
fn what_is_left_of_the_old_app_alone_is_an_ordinary_start() {
    let sim = Sim::new();
    let program = hangard_pid();
    fs::rename(sim.old_file(), sim.aside()).unwrap();
    fs::remove_file(sim.socket()).unwrap();
    sim.world().end(program);
    let command = sim.hangar_program();
    sim.world().add(made(906), 1, &[&command, "mcp"]);
    write(
        &sim.data().join("move.json"),
        r#"{"format":1,"step":"idle"}"#,
    );
    let mut mover = sim.mover();
    assert_eq!(mover.start(&mut silent), Screen::Normal);
    assert!(!mover.needs_window());
}

/// In a process of its own, as the environment belongs to all tests.
#[test]
fn a_start_without_a_home_folder_ends_only_with_the_new_names() {
    const INSIDE: &str = "RUSTERM_TEST_WITHOUT_HOME";
    if std::env::var_os(INSIDE).is_some() {
        assert!(std::env::var_os("HOME").is_none());
        let begun = rusterm::move_view::at_start();
        if rusterm::names::CURRENT == rusterm::names::OLD {
            assert!(matches!(begun, Begin::Usual(None)));
        } else {
            assert!(matches!(begun, Begin::End(1)));
        }
        return;
    }
    let done = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_start_without_a_home_folder_ends_only_with_the_new_names",
        ])
        .env_remove("HOME")
        .env(INSIDE, "1")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&done.stdout);
    assert!(done.status.success() && said.contains("1 passed"), "{said}");
}

/// Move from the old app with two workspaces of the same name (#561 step 1):
/// `move_in` keeps the old names intact so tabs match by name, and the first
/// start of the window after the move repairs the duplicate once with all tabs
/// preserved and each change listed once.
#[test]
fn a_move_with_duplicate_workspace_names_keeps_all_tabs_and_lists_each_change_once() {
    let sim = Sim::new();
    let folder = sim.work();
    let tab = |id: &str| {
        json!({
            "tab_id": id,
            "folder": folder,
            "session_name": format!("name-{id}"),
        })
    };
    let document = json!({
        "version": 1,
        "selected": 0,
        "workspaces": [
            { "name": "dup", "folder": folder, "selected": 0, "tabs": [tab("a")] },
            { "name": "dup", "folder": folder, "selected": 0, "tabs": [tab("b")] },
        ]
    });
    write(
        &sim.old_file(),
        serde_json::to_vec_pretty(&document).unwrap(),
    );
    sim.world().sessions.clear();
    sim.run_tab(1, "dup", "a", None);
    sim.run_tab(2, "dup", "b", None);

    moved(&drive(&mut sim.mover()));
    let new_file = sim.new_file();
    assert!(new_file.exists(), "move_in should write workspaces.json");

    // Start the window on the moved file (restored path, no live daemon needed).
    let socket = sim.root.join("s/after-move-dup.sock");
    let control = sim.root.join("s/after-move-dup-ctl.sock");
    let _ = fs::remove_file(&control);
    let ctl_for_app = control.clone();
    let file_for_app = new_file.clone();
    let mut window = Harness::open(1280., 800., move |wake| {
        rusterm::live_app_with_daemon_and_control(
            move || wake.wake(),
            || {
                let mut options = rusterm::terminal::SpawnOptions::new("/bin/sh", "/")
                    .args(["-c", "echo ready; exec cat"])
                    .env("PATH", "/usr/bin:/bin");
                options.alone();
                Ok(rusterm::Launch {
                    options,
                    fallback: false,
                })
            },
            surface_platform::Clipboard::memory(),
            Some(file_for_app),
            Arc::new(rusterm::notify::NoopNotifier),
            socket,
            Some(ctl_for_app),
        )
    });
    window.draw();

    let call = |win: &mut Harness, method: &str, params: Value| -> Value {
        let ctl = control.clone();
        let method_owned = method.to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(rusterm::control::send_request(&ctl, &method_owned, params));
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(res) = rx.try_recv() {
                return res.unwrap_or_else(|e| panic!("{method} failed: {e}"));
            }
            assert!(std::time::Instant::now() < deadline, "{method} timed out");
            win.take_wake(Duration::from_millis(10));
            win.draw();
        }
    };

    let listed = call(&mut window, "workspace.list", json!({}));
    let ws_names: Vec<&str> = listed["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap())
        .collect();
    assert_eq!(ws_names, vec!["dup", "dup-2"]);

    let tabs = call(&mut window, "tab.list", json!({}));
    let tab_entries = tabs["tabs"].as_array().unwrap();
    assert_eq!(tab_entries.len(), 2, "{tabs}");
    assert_eq!(tab_entries[0]["workspace"], "dup");
    assert_eq!(tab_entries[0]["session_name"], "name-a");
    assert_eq!(tab_entries[1]["workspace"], "dup-2");
    assert_eq!(tab_entries[1]["session_name"], "name-b");

    let changed_path = new_file.with_file_name("names-changed.json");
    let changed: Value = serde_json::from_slice(&fs::read(&changed_path).unwrap()).unwrap();
    assert_eq!(changed["version"], 1);
    let entries = changed["changes"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{changed}");
    assert_eq!(entries[0]["kind"], "workspace");
    assert_eq!(entries[0]["old"], "dup");
    assert_eq!(entries[0]["new"], "dup-2");
    assert_eq!(entries[0]["why"], "taken");
    assert_ne!(entries[0]["pending"], true);

    let backups: Vec<_> = fs::read_dir(new_file.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with("workspaces.") && n.contains("bak")
        })
        .collect();
    assert_eq!(backups.len(), 1, "expected one backup: {backups:?}");
    drop(window);
}
