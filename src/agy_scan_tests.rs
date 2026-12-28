use super::*;
use crate::home::Alone;
use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const A: &str = "11111111-2222-3333-4444-555555555555";
const B: &str = "66666666-7777-8888-9999-aaaaaaaaaaaa";
const DATA: &str = "/made-up/antigravity-cli";
const SHELL: u32 = 100;

fn lock(id: &str) -> PathBuf {
    PathBuf::from(DATA)
        .join("presence")
        .join(format!("{id}.lock"))
}

fn process(pid: u32, ppid: u32, group: u32, name: &str) -> Process {
    Process {
        pid,
        ppid,
        group,
        born: u64::from(pid),
        name: name.as_bytes().to_vec(),
    }
}

/// A terminal with a shell at `SHELL`, and what each process holds open.
#[derive(Default)]
struct Fake {
    front: u32,
    others: Vec<Process>,
    open: HashMap<u32, Vec<PathBuf>>,
    silent: bool,
    args: Vec<(u32, String)>,
}

impl Fake {
    fn with(front: u32, others: Vec<Process>) -> Self {
        Self {
            front,
            others,
            ..Self::default()
        }
    }

    fn holding(mut self, pid: u32, files: &[PathBuf]) -> Self {
        self.open.insert(pid, files.to_vec());
        self
    }

    fn started_with(mut self, arg: &str) -> Self {
        self.args.push((200, arg.to_owned()));
        self
    }

    /// One `agy` in front, with the pid 200.
    fn agy(files: &[PathBuf]) -> Self {
        Self::with(200, vec![process(200, SHELL, 200, "agy")]).holding(200, files)
    }
}

impl Processes for Fake {
    fn terminal(&self, shell: u32) -> Option<Terminal> {
        assert_eq!(shell, SHELL);
        let mut all = vec![process(SHELL, 1, SHELL, "rush")];
        all.extend(self.others.iter().cloned());
        (!self.silent).then_some(Terminal {
            front: self.front,
            all,
        })
    }

    fn args(&self, pid: u32) -> Vec<String> {
        let own = self.args.iter().filter(|(of, _)| *of == pid);
        own.map(|(_, arg)| arg.clone()).collect()
    }

    fn open_files(&self, pid: u32) -> Option<Vec<PathBuf>> {
        Some(self.open.get(&pid).cloned().unwrap_or_default())
    }
}

fn see(seen: &mut Seen, system: &Fake) -> Look {
    seen.see(SHELL, system, Path::new(DATA));
    seen.look.clone()
}

fn is(id: &str) -> Look {
    Look::Conversation(id.to_owned())
}

#[test]
fn the_lock_of_the_agy_in_front_is_its_conversation_and_the_id_follows_it() {
    let mut seen = Seen::default();
    let db = PathBuf::from(DATA).join(format!("conversations/{B}.db"));
    assert!(seen.see(SHELL, &Fake::agy(&[db, lock(A)]), Path::new(DATA)));
    assert_eq!(seen.look, is(A));
    assert!(!seen.see(SHELL, &Fake::agy(&[lock(A)]), Path::new(DATA)));
    assert_eq!(see(&mut seen, &Fake::agy(&[lock(B)])), is(B));
}

#[test]
fn what_cannot_be_read_keeps_the_id() {
    let mut seen = Seen::default();
    see(&mut seen, &Fake::agy(&[lock(A)]));
    // No lock, two locks, and a terminal that does not answer.
    assert_eq!(see(&mut seen, &Fake::agy(&[])), is(A));
    assert_eq!(see(&mut seen, &Fake::agy(&[lock(A), lock(B)])), is(A));
    let silent = Fake {
        silent: true,
        ..Fake::default()
    };
    assert_eq!(see(&mut seen, &silent), is(A));
}

#[test]
fn only_a_lock_with_a_well_formed_id_below_the_data_folder_counts() {
    let files = [
        PathBuf::from(format!("/elsewhere/presence/{A}.lock")),
        PathBuf::from(DATA).join("presence/x;rm -rf.lock"),
        PathBuf::from(DATA).join(format!("conversations/{A}.lock")),
    ];
    let mut seen = Seen::default();
    assert_eq!(see(&mut seen, &Fake::agy(&files)), Look::Running);
}

/// Each tab of a window is looked at. News from each would cost a frame each,
/// some seconds after the start, with nothing to change.
#[test]
fn a_tab_in_which_no_agy_was_seen_gives_no_news_that_none_is_there() {
    let mut seen = Seen::default();
    let none = Fake::with(SHELL, Vec::new());
    let start = Instant::now();
    for secs in [0, 4, 9] {
        let now = start + Duration::from_secs(secs);
        let news = seen.see_at(now, SHELL, &none, Path::new(DATA));
        assert!(!news, "{secs}");
    }
    // It is known all the same, to whoever looks for another reason.
    assert_eq!(seen.look, Look::Gone);
}

/// An `agy` can end while no window looks, and the tab still has its id.
#[test]
fn a_tab_that_holds_an_id_hears_that_no_agy_is_there() {
    let mut seen = Seen {
        held: true,
        ..Seen::default()
    };
    let none = Fake::with(SHELL, Vec::new());
    let start = Instant::now();
    assert!(!seen.see_at(start, SHELL, &none, Path::new(DATA)));
    let later = start + Duration::from_secs(4);
    assert!(seen.see_at(later, SHELL, &none, Path::new(DATA)));
}

#[test]
fn after_the_line_is_typed_a_missing_agy_is_no_news_until_it_takes_too_long() {
    let mut seen = Seen::default();
    let none = Fake::with(SHELL, Vec::new());
    let start = Instant::now();
    let at = |secs| start + Duration::from_secs(secs);
    seen.see_at(at(0), SHELL, &none, Path::new(DATA));
    seen.see_at(at(4), SHELL, &none, Path::new(DATA));
    seen.typed(at(5));
    assert_eq!(seen.look, Look::Unknown);
    // The shell has not started it yet.
    for secs in [6, 10, 20] {
        assert!(!seen.see_at(at(secs), SHELL, &none, Path::new(DATA)));
        assert_eq!(seen.look, Look::Unknown, "{secs}");
    }
    // None came.
    seen.see_at(at(40), SHELL, &none, Path::new(DATA));
    assert!(seen.see_at(at(43), SHELL, &none, Path::new(DATA)));
    assert_eq!(seen.look, Look::Gone);
}

#[test]
fn a_typed_agy_that_was_there_and_ended_is_gone_as_any_other() {
    let mut seen = Seen::default();
    let none = Fake::with(SHELL, Vec::new());
    let start = Instant::now();
    let at = |secs| start + Duration::from_secs(secs);
    seen.typed(at(0));
    seen.see_at(at(1), SHELL, &Fake::agy(&[]), Path::new(DATA));
    seen.see_at(at(2), SHELL, &none, Path::new(DATA));
    assert!(seen.see_at(at(5), SHELL, &none, Path::new(DATA)));
    assert_eq!(seen.look, Look::Gone);
}

#[test]
fn a_look_that_began_before_the_typing_is_not_written_back() {
    let mut slot = Seen::default();
    let mut old = slot.clone();
    old.see(SHELL, &Fake::agy(&[lock(A)]), Path::new(DATA));
    slot.typed(Instant::now());
    assert!(!slot.keep(old));
    assert_eq!(slot.look, Look::Unknown);
    // What the window says of the tab meanwhile stays.
    slot.held = false;
    let looked = slot.clone();
    slot.held = true;
    assert!(slot.keep(looked));
    assert!(slot.held);
}

#[test]
fn without_an_agy_on_the_terminal_the_conversation_has_ended() {
    let mut seen = Seen::default();
    let none = Fake::with(SHELL, Vec::new());
    let start = Instant::now();
    let mut at = |secs, system: &Fake| {
        let now = start + Duration::from_secs(secs);
        seen.see_at(now, SHELL, system, Path::new(DATA));
        seen.look.clone()
    };
    at(0, &Fake::agy(&[lock(A)]));
    // A stop ends `agy` a moment before its shell: once is not enough.
    assert_eq!(at(1, &none), is(A));
    assert_eq!(at(2, &none), is(A));
    assert_eq!(at(4, &none), Look::Gone);
    // And an `agy` in between starts the wait again.
    at(5, &Fake::agy(&[lock(B)]));
    assert_eq!(at(9, &none), is(B));
}

#[test]
fn the_window_does_not_wait_for_a_daemon_that_is_slow_to_answer() {
    use crate::claude_scan::{ScanLoop, Shells};
    let (asked, was_asked) = std::sync::mpsc::channel();
    let (answer, answered) = std::sync::mpsc::channel::<()>();
    let answered = Mutex::new(answered);
    let shells: Shells = Arc::new(move || {
        let _ = asked.send(());
        let _ = answered
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10));
        None
    });
    let scan = ScanLoop::start(shells, |_| {}).unwrap();
    let slot = Slot::default();
    scan.scanner().watch_agy(7, Arc::clone(&slot));
    scan.request();
    was_asked.recv_timeout(Duration::from_secs(10)).unwrap();
    let start = Instant::now();
    scan.scanner().watch_agy(8, Slot::default());
    assert!(start.elapsed() < Duration::from_secs(2));
    drop(answer);
}

#[test]
fn a_stopped_agy_keeps_its_id() {
    let mut seen = Seen::default();
    see(&mut seen, &Fake::agy(&[lock(A)]));
    let stopped = Fake::with(SHELL, vec![process(200, SHELL, 200, "agy")]);
    assert_eq!(see(&mut seen, &stopped), is(A));
}

#[test]
fn a_second_agy_in_front_counts_also_before_it_has_a_conversation() {
    let mut seen = Seen::default();
    see(&mut seen, &Fake::agy(&[lock(A)]));
    let two = vec![
        process(200, SHELL, 200, "agy"),
        process(300, SHELL, 300, "agy"),
    ];
    let second = Fake::with(300, two.clone()).holding(200, &[lock(A)]);
    assert_eq!(see(&mut seen, &second), Look::Fresh);
    // The first one is brought back.
    let first = Fake::with(200, two).holding(200, &[lock(A)]);
    assert_eq!(see(&mut seen, &first), is(A));
}

#[test]
fn a_new_agy_does_not_get_the_conversation_of_the_one_before() {
    let mut seen = Seen::default();
    see(&mut seen, &Fake::agy(&[lock(A)]));
    let next = Fake::with(300, vec![process(300, SHELL, 300, "agy")]);
    assert_eq!(see(&mut seen, &next), Look::Fresh);
}

#[test]
fn an_agy_below_the_agy_does_not_count() {
    let below = vec![
        process(200, SHELL, 200, "agy"),
        process(210, 200, 200, "sh"),
        process(220, 210, 200, "agy"),
    ];
    let system = Fake::with(200, below)
        .holding(200, &[lock(A)])
        .holding(220, &[lock(B)]);
    let mut seen = Seen::default();
    assert_eq!(see(&mut seen, &system), is(A));
}

#[test]
fn the_program_that_agy_itself_starts_holds_the_lock() {
    let chain = vec![
        process(200, SHELL, 200, "agy"),
        process(210, 200, 200, "antigravity"),
    ];
    let system = Fake::with(200, chain).holding(210, &[lock(A)]);
    let mut seen = Seen::default();
    assert_eq!(see(&mut seen, &system), is(A));
}

#[test]
fn a_process_lists_the_files_that_it_holds_open() {
    let dir = scratch("open");
    let path = dir.join("held");
    let _file = std::fs::File::create(&path).unwrap();
    let files = Mac.open_files(std::process::id()).unwrap();
    assert!(files.contains(&path), "{files:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

fn scratch(label: &str) -> PathBuf {
    let dir = PathBuf::from(format!("/tmp/hg-agy-{}-{label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

/// A shell on a terminal of its own, with a stand-in for `agy` under it: a
/// copy of this test program with that name.
struct Tab {
    shell: Child,
    /// Closed before the shell is waited for: a terminal that nobody reads
    /// holds back the end of a process.
    master: Option<std::fs::File>,
    dir: PathBuf,
}

impl Tab {
    fn start(label: &str, id: &str) -> Self {
        use std::os::fd::{FromRawFd, OwnedFd};
        let dir = scratch(label);
        std::fs::create_dir_all(dir.join("presence")).unwrap();
        let agy = dir.join("agy");
        std::fs::copy(std::env::current_exe().unwrap(), &agy).unwrap();
        let (mut master, mut slave) = (0, 0);
        // SAFETY: both fds are filled, and the other arguments may be null.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0);
        // SAFETY: openpty gave two fds that nothing else owns.
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                r#""$0" --exact agy_scan::tests::stand_in --include-ignored; true"#,
            ])
            .arg(&agy)
            .alone()
            .env("HOME", &dir)
            .env("HISTFILE", "/dev/null")
            .env(
                "STAND_IN_LOCK",
                dir.join("presence").join(format!("{id}.lock")),
            )
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY.into(), 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Self {
            shell: command.spawn().unwrap(),
            master: Some(std::fs::File::from(master)),
            dir,
        }
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        // SAFETY: the group of the shell that this test started, not reaped yet.
        unsafe { libc::killpg(self.shell.id() as libc::pid_t, libc::SIGKILL) };
        self.master = None;
        let _ = self.shell.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
#[ignore = "runs only in a copy of the test program named agy"]
fn stand_in() {
    let path = std::env::var_os("STAND_IN_LOCK").expect("a lock to hold");
    let _lock = std::fs::File::create(path).unwrap();
    // As `agy` reports itself. Written past the capture of the test harness.
    let report = b"\x1b]7501;app=antigravity:state=idle\x07";
    std::io::Write::write_all(&mut std::io::stdout(), report).unwrap();
    std::io::Write::flush(&mut std::io::stdout()).unwrap();
    std::thread::sleep(Duration::from_secs(30));
}

#[test]
fn the_conversation_of_a_real_process_on_a_terminal_is_read() {
    let tab = Tab::start("real", A);
    let mut seen = Seen::default();
    let end = Instant::now() + Duration::from_secs(10);
    while seen.look != is(A) && Instant::now() < end {
        seen.see(tab.shell.id(), &Mac, &tab.dir);
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(seen.look, is(A));
}

#[test]
fn the_thread_of_the_scan_tells_the_window_of_a_new_conversation() {
    use crate::claude_scan::{ScanLoop, Shell, Shells};
    let tab = Tab::start("thread", A);
    let pid = tab.shell.id();
    let shells: Shells =
        std::sync::Arc::new(move || Some(HashMap::from([(7, Shell { pid, ended: false })])));
    let (changed, told) = std::sync::mpsc::channel();
    let scan = ScanLoop::start(shells, move |id| {
        let _ = changed.send(id);
    })
    .unwrap();
    scan.scanner().set_agy_dir(tab.dir.clone());
    let slot = Slot::default();
    scan.scanner().watch_agy(7, std::sync::Arc::clone(&slot));
    let end = Instant::now() + Duration::from_secs(20);
    while slot.lock().unwrap().look != is(A) && Instant::now() < end {
        scan.request();
        let _ = told.recv_timeout(Duration::from_millis(200));
    }
    assert_eq!(slot.lock().unwrap().look, is(A));
}

#[test]
fn an_agy_without_a_conversation_is_told_when_none_was_known_before() {
    let mut seen = Seen::default();
    assert_eq!(see(&mut seen, &Fake::agy(&[])), Look::Running);
}

#[test]
fn the_stopped_one_has_its_conversation_again_when_the_second_has_ended() {
    let mut seen = Seen::default();
    see(&mut seen, &Fake::agy(&[lock(A)]));
    let two = vec![
        process(200, SHELL, 200, "agy"),
        process(300, SHELL, 300, "agy"),
    ];
    see(&mut seen, &Fake::with(300, two).holding(200, &[lock(A)]));
    assert_eq!(seen.look, Look::Fresh);
    let stopped = Fake::with(SHELL, vec![process(200, SHELL, 200, "agy")]);
    assert_eq!(see(&mut seen, &stopped), Look::Stopped(A.to_owned()));
}

/// Only the mode that was measured says it: with a shared server another
/// process may hold the conversation.
#[test]
fn an_agy_without_a_lock_has_nothing_sent_only_without_a_server() {
    let unsent = |system: Fake| {
        let mut seen = Seen::default();
        see(&mut seen, &system);
        seen.nothing_sent()
    };
    assert!(unsent(Fake::agy(&[]).started_with("--no-server")));
    assert!(!unsent(Fake::agy(&[])));
    assert!(!unsent(Fake::agy(&[lock(A)]).started_with("--no-server")));
    let two = [lock(A), lock(B)];
    assert!(!unsent(Fake::agy(&two).started_with("--no-server")));
}

#[test]
fn an_agy_that_is_not_in_front_is_seen_to_be_there() {
    let there = |system: Fake| {
        let mut seen = Seen::default();
        see(&mut seen, &system);
        seen.agy_there()
    };
    // The shell is in front again.
    assert!(there(Fake::with(
        SHELL,
        vec![process(200, SHELL, 200, "agy")]
    )));
    assert!(there(Fake::agy(&[])));
    assert!(!there(Fake::with(SHELL, Vec::new())));
}

#[test]
fn a_tab_takes_a_look_or_a_reporting_program_only_once() {
    let mut taken = Taken::default();
    let found = Look::Conversation(A.to_owned());
    assert!(!is_news(&mut taken, &Look::Unknown, None));
    assert!(is_news(&mut taken, &found, None));
    assert!(!is_news(&mut taken, &found, None));
    assert!(is_news(&mut taken, &found, Some("antigravity")));
    assert!(!is_news(&mut taken, &found, Some("antigravity")));
    assert!(is_news(&mut taken, &Look::Gone, Some("antigravity")));
}
