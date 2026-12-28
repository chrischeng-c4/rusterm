//! The window saves the conversation of an `agy` while it runs (#412,
//! docs/agy.md): through the scan of the processes, its wake and the file of
//! the tabs. Nothing of the window is called directly. A copy of this test
//! program, named `agy`, stands in for the real one; every folder is temporary.

mod support;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use rusterm::daemon::{DaemonServer, DaemonState, SpawnSessionRequest};
use rusterm::daemon_client::DaemonClient;
use rusterm::terminal::SpawnOptions;
use rusterm::Launch;
use serde_json::{json, Value};
use support::home::Alone;
use support::sh;
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

/// A busy computer takes its time.
const PATIENCE: Duration = Duration::from_secs(60);
const CLAUDE: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";

/// Run as `agy`: it holds the lock of its conversation when it has one, and
/// reports as `agy` does. Each of the two can wait for a file.
#[test]
#[ignore = "the stand-in for agy"]
fn stand_in() {
    let file = |name| std::env::var_os(name).map(PathBuf::from);
    let (lock, lock_when) = (file("LOCK"), file("LOCK_WHEN"));
    let report_when = file("REPORT_WHEN");
    let due = |when: &Option<PathBuf>| when.as_ref().is_none_or(|when| when.exists());
    let mut held = None;
    let mut reported = false;
    let (mut stop, end) = (file("STOP"), file("END"));
    let until = Instant::now() + Duration::from_secs(180);
    while Instant::now() < until && !end.as_ref().is_some_and(|end| end.exists()) {
        if let Some(lock) = lock.as_ref().filter(|_| held.is_none() && due(&lock_when)) {
            held = Some(std::fs::File::create(lock).unwrap());
        }
        if !reported && due(&report_when) {
            reported = true;
            print!("\x1b]7501;state=idle:app=antigravity\x1b\\");
            std::io::Write::flush(&mut std::io::stdout()).unwrap();
        }
        if stop.as_ref().is_some_and(|stop| stop.exists()) {
            stop = None;
            // As Ctrl+Z does.
            // SAFETY: stops this process until it is continued.
            unsafe { libc::raise(libc::SIGSTOP) };
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A folder, a `rustermd` and the data of `agy`.
struct Desk {
    base: PathBuf,
    socket: PathBuf,
    file: PathBuf,
    number: usize,
    daemon: Option<DaemonServer>,
    window: Option<Harness>,
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.window = None;
        self.daemon = None;
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn data() -> PathBuf {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    home.join(".gemini/antigravity-cli")
}

impl Desk {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::SeqCst);
        let base = PathBuf::from(format!("/tmp/rt-agy-{}-{number}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        for dir in ["presence", "conversations"] {
            std::fs::create_dir_all(data().join(dir)).unwrap();
        }
        std::fs::copy(std::env::current_exe().unwrap(), base.join("agy")).unwrap();
        let socket = base.join("d.sock");
        let daemon = DaemonServer::start_with_state(&socket, Arc::new(DaemonState::new()));
        Self {
            file: base.join("workspaces.json"),
            base,
            socket,
            number,
            daemon: Some(daemon.expect("daemon")),
            window: None,
        }
    }

    /// The conversation `n` of this test.
    fn id(&self, n: usize) -> String {
        format!("{:08x}-2222-4333-8444-{n:012x}", self.number + 1)
    }

    fn tab(&self, n: usize) -> String {
        format!("00000000-0000-4000-8{:03x}-{n:012x}", self.number)
    }

    /// The words that run an `agy` with the conversation `n`, or with none.
    fn agy(&self, n: Option<usize>, more: &str) -> String {
        let lock = n.map(|n| {
            let id = self.id(n);
            std::fs::write(data().join(format!("conversations/{id}.db")), "made up").unwrap();
            let lock = data().join(format!("presence/{id}.lock"));
            format!("LOCK='{}' ", lock.display())
        });
        format!(
            "{}{more} '{}' --exact stand_in --ignored --nocapture",
            lock.unwrap_or_default(),
            self.base.join("agy").display()
        )
    }

    /// The file that ends an `agy` that was started with it.
    fn end(&self) -> PathBuf {
        self.base.join("end")
    }

    /// Starts a shell of the tab `n` in `rustermd`, as an earlier window did.
    fn shell(&self, n: usize, script: &str) {
        self.start(n, sh(script));
    }

    fn start(&self, n: usize, options: SpawnOptions) {
        let client = DaemonClient::connect(&self.socket).expect("connect");
        let options = options.env("RUSTERM_TAB_ID", self.tab(n));
        let request = SpawnSessionRequest::from_options("home".into(), options, false);
        client.spawn_session(request).expect("a tab");
    }

    fn save(&self, tabs: Vec<Value>) {
        let state = json!({ "version": 1, "selected": 0, "workspaces": [
            { "name": "home", "folder": self.base, "selected": 0, "tabs": tabs }
        ] });
        std::fs::write(&self.file, serde_json::to_vec(&state).unwrap()).unwrap();
    }

    fn saved_tab(&self, n: usize) -> Value {
        json!({ "tab_id": self.tab(n), "folder": self.base, "session_name": format!("tab-{n}") })
    }

    /// What the file says of the `agy` of each tab.
    fn saved(&self) -> Vec<Option<String>> {
        let all: Value = serde_json::from_slice(&std::fs::read(&self.file).unwrap()).unwrap();
        let tabs = all["workspaces"][0]["tabs"].as_array().unwrap().iter();
        tabs.map(|tab| tab["other_agent"]["session_id"].as_str().map(str::to_owned))
            .collect()
    }

    fn control(&self) -> PathBuf {
        self.base.join("c.ctl")
    }

    fn open(&mut self, script: &str) {
        let (file, socket, control) = (self.file.clone(), self.socket.clone(), self.control());
        let script = script.to_owned();
        let mut window = Harness::open(1280., 800., move |wake| {
            rusterm::live_app_with_daemon_and_control(
                move || wake.wake(),
                move || {
                    Ok(Launch {
                        options: sh(&script),
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                Some(file.clone()),
                Arc::new(rusterm::notify::NoopNotifier),
                socket.clone(),
                Some(control.clone()),
            )
        });
        window.draw();
        self.window = Some(window);
    }

    fn window(&mut self) -> &mut Harness {
        self.window.as_mut().unwrap()
    }

    fn pump(&mut self, time: Duration) {
        let until = Instant::now() + time;
        while Instant::now() < until {
            self.window().draw();
            self.window().take_wake(Duration::from_millis(20));
        }
    }

    #[track_caller]
    fn wait(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let until = Instant::now() + PATIENCE;
        while !done(self) {
            assert!(
                Instant::now() < until,
                "no {what}; saved {:?}",
                self.saved()
            );
            self.pump(Duration::from_millis(100));
        }
    }

    /// What `tab list` says of each tab, in the order of the tabs.
    fn comes_back(&mut self) -> Vec<Option<bool>> {
        let list = self.call("tab.list", json!({}));
        let tabs = list["tabs"].as_array().unwrap().iter();
        tabs.map(|tab| tab["agy_comes_back"].as_bool()).collect()
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let (send, answer) = mpsc::channel();
        let control = self.control();
        let method = method.to_owned();
        std::thread::spawn(move || {
            let answer = rusterm::control::send_request(&control, &method, params);
            let _ = send.send(answer);
        });
        let until = Instant::now() + PATIENCE;
        loop {
            self.window().take_wake(Duration::from_millis(5));
            if let Ok(answer) = answer.try_recv() {
                break answer.expect("an answer");
            }
            assert!(Instant::now() < until, "no answer");
        }
    }

    /// The text of the question before a stop.
    fn question(&self) -> String {
        let dom = self.window.as_ref().unwrap().runtime().dom();
        let mut left = vec![dom.by_id("quit-dialog").expect("the question")];
        let mut texts = String::new();
        while let Some(node) = left.pop() {
            let data = dom.get(node).unwrap();
            texts.push_str(data.name());
            texts.push('\n');
            left.extend(dom.children(node));
        }
        texts
    }

    /// ⌘Q and "stop all". Returns the question.
    fn stop_all(&mut self) -> String {
        assert!(!self.window().runtime_mut().request_close().expect("close"));
        self.window().draw();
        let question = self.question();
        let stop = "quit-stop-all";
        self.window()
            .runtime_mut()
            .activate(stop)
            .expect("stop all");
        self.pump(Duration::from_secs(2));
        if self.window().runtime().dom().by_id(stop).is_some() {
            self.window()
                .runtime_mut()
                .activate(stop)
                .expect("stop all");
            self.pump(Duration::from_secs(2));
        }
        question
    }
}

/// The whole way: an `agy` that runs, its id in the file, all stopped, and the
/// conversation resumed once after both have started again.
#[test]
fn the_conversation_of_a_running_agy_comes_back_after_all_was_stopped() {
    let mut desk = Desk::new();
    // The second tab is never shown in this window.
    for n in 0..2 {
        desk.shell(n, &format!("{}; read x", desk.agy(Some(n), "")));
    }
    desk.save(vec![desk.saved_tab(0), desk.saved_tab(1)]);
    desk.open("read x");
    let want = vec![Some(desk.id(0)), Some(desk.id(1))];
    desk.wait("the ids in the file", |d| d.saved() == want);
    assert_eq!(desk.comes_back(), [Some(true), Some(true)]);
    let question = desk.stop_all();
    assert!(question.contains("Rusterm"), "{question}");
    assert!(!question.contains("tab-0"), "{question}");
    assert!(!question.contains("tab-1"), "{question}");
    assert_eq!(desk.saved(), want);

    desk.window = None;
    desk.daemon = None;
    let daemon = DaemonServer::start_with_state(&desk.socket, Arc::new(DaemonState::new()));
    desk.daemon = Some(daemon.expect("a new daemon"));
    let typed = desk.base.join("typed");
    desk.open(&format!(
        "printf '$ \\033]133;B\\007\\033[?2004h'; read line; echo \"$line\" >> '{}'; read x",
        typed.display()
    ));
    let read = || std::fs::read_to_string(&typed).unwrap_or_default();
    desk.wait("the first resume", |_| read().lines().count() == 1);
    desk.window().runtime_mut().activate("session-1").unwrap();
    desk.wait("the second resume", |_| read().lines().count() == 2);
    desk.pump(Duration::from_secs(2));
    let lines: Vec<String> = (0..2)
        .map(|n| format!("agy --no-server --conversation {}", desk.id(n)))
        .collect();
    assert_eq!(read().lines().collect::<Vec<_>>(), lines);
}

/// As after `/exit`.
#[test]
fn an_agy_that_has_ended_is_forgotten() {
    let mut desk = Desk::new();
    let end = format!("END='{}'", desk.end().display());
    desk.shell(0, &format!("{}; read x", desk.agy(Some(0), &end)));
    desk.save(vec![desk.saved_tab(0)]);
    desk.open("read x");
    let id = desk.id(0);
    desk.wait("the id", |d| d.saved() == [Some(id.clone())]);
    std::fs::write(desk.end(), "").unwrap();
    desk.wait("the id to go", |d| d.saved() == [None]);
}

/// Ctrl+Z, a second `agy` with nothing sent, and its end.
#[test]
fn a_stopped_agy_and_a_second_one_are_told_apart() {
    let mut desk = Desk::new();
    let stop = desk.base.join("stop");
    let end = format!("END='{}'", desk.end().display());
    let first = desk.agy(Some(0), &format!("STOP='{}'", stop.display()));
    let second = desk.agy(None, &end);
    // Unlike `sh`, zsh gets its terminal back when its `agy` stops.
    let script = format!("setopt monitor; {first}; {second}; read x");
    let mut zsh = SpawnOptions::new("/bin/zsh", "/")
        .args(["-f", "-i", "-c", &script])
        .env("PATH", "/usr/bin:/bin")
        .env("HISTFILE", "/dev/null");
    zsh.alone();
    desk.start(0, zsh);
    desk.save(vec![desk.saved_tab(0)]);
    desk.open("read x");
    let id = desk.id(0);
    desk.wait("the id", |d| d.saved() == [Some(id.clone())]);
    std::fs::write(&stop, "").unwrap();
    desk.wait("the second one", |d| d.saved() == [None]);
    std::fs::write(desk.end(), "").unwrap();
    desk.wait("the first one again", |d| d.saved() == [Some(id.clone())]);
}

#[test]
fn an_agy_in_a_tab_that_had_claude_code_is_saved_beside_it() {
    let mut desk = Desk::new();
    desk.shell(0, &format!("{}; read x", desk.agy(Some(0), "")));
    let mut tab = desk.saved_tab(0);
    tab["claude_session_id"] = json!(CLAUDE);
    desk.save(vec![tab]);
    desk.open("read x");
    let id = desk.id(0);
    desk.wait("the id", |d| d.saved() == [Some(id.clone())]);
    assert_eq!(desk.comes_back(), [Some(true)]);
}

/// The lock is there first, and the program says only later what it is.
#[test]
fn a_report_that_comes_after_the_lock_saves_the_id() {
    let mut desk = Desk::new();
    let go = desk.base.join("go");
    let late = format!("REPORT_WHEN='{}'", go.display());
    desk.shell(0, &format!("{}; read x", desk.agy(Some(0), &late)));
    desk.save(vec![desk.saved_tab(0)]);
    desk.open("read x");
    // Longer than the scan takes to look again.
    desk.pump(Duration::from_secs(8));
    assert_eq!(desk.saved(), [None]);
    std::fs::write(&go, "").unwrap();
    let id = desk.id(0);
    desk.wait("the id", |d| d.saved() == [Some(id.clone())]);
}

/// The scan reads the id while the tab is closed, and `agy` prints no more.
#[test]
fn a_tab_that_comes_back_has_the_id_that_was_read_while_it_was_closed() {
    let mut desk = Desk::new();
    let go = desk.base.join("go");
    let late = format!("LOCK_WHEN='{}'", go.display());
    desk.shell(0, &format!("{}; read x", desk.agy(Some(0), &late)));
    desk.shell(1, "read x");
    desk.save(vec![desk.saved_tab(0), desk.saved_tab(1)]);
    desk.open("read x");
    desk.pump(Duration::from_secs(3));
    let list = desk.call("tab.list", json!({}));
    let session = list["tabs"][0]["session_id"].clone();
    let closed = desk.call("tab.close", json!({ "session_id": session }));
    assert_eq!(closed["parked"], true, "{closed}");
    std::fs::write(&go, "").unwrap();
    desk.pump(Duration::from_secs(8));
    assert_eq!(desk.saved(), [None]);
    let back = desk.call("tab.reopen", json!({}));
    assert_eq!(back["revived_live"], true, "{back}");
    let id = desk.id(0);
    desk.wait("the id", |d| d.saved() == [Some(id.clone()), None]);
}
