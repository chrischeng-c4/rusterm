//! A saved Claude tab starts when it is first shown (#217). The rules are in
//! docs/restart-window.md, "Resume a tab when it is first shown".
//!
//! Every folder and socket is temporary, and so is the home folder. A shell
//! script stands in for the shell and its `claude`: it takes the resume line,
//! notes it, and reports its state as Claude Code does.

mod support;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use rusterm::daemon_client::{requests_of_this_thread, DaemonClient};
use rusterm::Launch;
use serde_json::{json, Value};
use support::fake_claude::FakeClaude;
use support::home::Alone;
use support::sh;
use support::slow_daemon::{Cut, SlowDaemon};
use surface_app::{Event, Key, KeyOutcome, KeyPress, KeyStroke, Modifiers};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

/// Set for a test that another one runs as a program, to read its log.
const ALONE: &str = "RUSTERM_TEST_ALONE";
const OTHER: &str = "cccccccccccccccccccccccccccccccc";
/// A busy computer takes its time to start a few shells.
const PATIENCE: Duration = Duration::from_secs(60);
/// Long enough for a start that must not happen.
const A_WHILE: Duration = Duration::from_millis(1200);

/// One home for the whole test program, so that nothing reads the real one.
fn home() -> &'static PathBuf {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        // It belongs to Cargo, so none is left in the temporary folder.
        // A test that runs as a program of its own must not empty the others'.
        let name = match std::env::var_os(ALONE) {
            Some(_) => "start-on-show-alone",
            None => "start-on-show",
        };
        let home = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".claude/sessions")).unwrap();
        let home = home.canonicalize().unwrap();
        std::env::set_var("HOME", &home);
        std::env::remove_var("CLAUDE_CONFIG_DIR");
        home
    })
}

fn tab_id(n: usize) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

/// The conversation `n` of this test. The tests run side by side with one home
/// folder, so the same number is another conversation in each of them.
fn conversation(n: usize) -> String {
    static TESTS: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static TEST: usize = TESTS.fetch_add(1, Ordering::Relaxed);
    }
    let test = TEST.with(|test| *test);
    format!("00000000-0000-4000-9{test:03x}-{n:012x}")
}

/// A saved Claude tab with the number `n`.
fn claude(n: usize) -> Value {
    json!({
        "tab_id": tab_id(n),
        "folder": home(),
        "claude_session_id": conversation(n),
        "session_name": format!("tab-{n}"),
    })
}

fn pinned(n: usize) -> Value {
    let mut tab = claude(n);
    tab["pinned"] = json!(true);
    tab
}

fn workspace(name: &str, selected: usize, tabs: Vec<Value>) -> Value {
    json!({ "name": name, "folder": home(), "selected": selected, "tabs": tabs })
}

fn saved(workspaces: Vec<Value>) -> Value {
    json!({ "version": 1, "selected": 0, "workspaces": workspaces })
}

/// `count` tabs in one workspace; the first `pins` are pinned, and the last
/// one is shown.
fn one_workspace(count: usize, pins: usize) -> Value {
    let tab = |n| if n < pins { pinned(n) } else { claude(n) };
    saved(vec![workspace(
        "home",
        count - 1,
        (0..count).map(tab).collect(),
    )])
}

/// A few windows at a time: each starts its own shells.
struct Turn;

static TURNS: (Mutex<usize>, Condvar) = (Mutex::new(4), Condvar::new());

impl Turn {
    fn wait() -> Self {
        let left = TURNS.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut left = TURNS
            .1
            .wait_while(left, |left| *left == 0)
            .unwrap_or_else(PoisonError::into_inner);
        *left -= 1;
        Self
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        *TURNS.0.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        TURNS.1.notify_one();
    }
}

struct Desk {
    window: Option<Harness>,
    daemon: SlowDaemon,
    dir: PathBuf,
    file: PathBuf,
    control: PathBuf,
    _turn: Turn,
}

impl Desk {
    /// A folder and a `rustermd`, with no window yet.
    fn new(state: &Value) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let turn = Turn::wait();
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = home().join(format!("desk-{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("workspaces.json");
        std::fs::write(&file, serde_json::to_vec(state).unwrap()).unwrap();
        let daemon = SlowDaemon::start("show");
        let control = daemon.socket.with_extension("ctl");
        Self {
            window: None,
            daemon,
            dir,
            file,
            control,
            _turn: turn,
        }
    }

    fn open(state: &Value) -> Self {
        let mut desk = Self::new(state);
        desk.start_window();
        desk
    }

    /// What runs in each tab.
    fn script(&self) -> String {
        format!(
            r#"D='{}'; T="$RUSTERM_TAB_ID"; echo up >> "$D/up.$T"
            # A line editor reads each key.
            stty -icanon -echo
            printf 'hello\r\n$ '
            [ -e "$D/unmarked" ] || printf '\033]133;B\007'
            printf '\033[?2004h'
            read line
            # The line can come before the prompt. A shell says when it runs one;
            # else the prompt looks empty, and a text is typed there.
            printf '\033]133;C\007'
            echo "$line" >> "$D/typed.$T"
            while [ -e "$D/hold" ]; do sleep 0.2; done
            if [ -e "$D/app" ]; then
                [ ! -e "$D/inline" ] || seq 1 200
                stty raw -echo
                SENT="$D/sent.$T" '{}' --exact stand_in --ignored --nocapture
                # It has ended, and the shell shows its prompt again.
                stty sane
                stty -icanon -echo
                printf '\033[?1049l\r\n\033]133;A\007$ \033]133;B\007\033[?2004h'
                while read line; do echo "$line" >> "$D/typed.$T"; done
                exit
            fi
            printf '\033]7501;state=idle:app=claude-code\033\\'
            while read line; do echo "$line" >> "$D/typed.$T"; done"#,
            self.dir.display(),
            std::env::current_exe().unwrap().display()
        )
    }

    fn start_window(&mut self) {
        let script = self.script();
        let (file, socket) = (self.file.clone(), self.daemon.socket.clone());
        let control = self.control.clone();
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

    /// The stand-ins have an input box, as Claude Code has.
    fn with_input_box(self) -> Self {
        std::fs::write(self.dir.join("app"), "").unwrap();
        self
    }

    /// What was submitted in the input box of the tab `n`.
    fn sent(&self, n: usize) -> String {
        std::fs::read_to_string(self.dir.join(format!("sent.{}", tab_id(n)))).unwrap_or_default()
    }

    /// Whether the stand-in has drawn its screen.
    fn ready(&self, n: usize) -> bool {
        self.dir.join(format!("ready.{}", tab_id(n))).exists()
    }

    fn wait_for_question(&mut self, n: usize) {
        self.wait("the question", |d| d.ready(n));
        self.draw_for(Duration::from_millis(500));
    }

    /// The number of the tab in `rustermd`.
    fn number(&mut self, n: usize) -> u64 {
        let list = self.call("tab.list", json!({})).unwrap();
        let mut tabs = list["tabs"].as_array().unwrap().iter();
        let tab = tabs.find(|tab| tab["tab_id"] == json!(tab_id(n))).unwrap();
        tab["session_id"].as_u64().unwrap()
    }

    /// The user types this in the tab.
    fn keys(&mut self, n: usize, keys: &str) {
        let number = self.number(n);
        let direct = DaemonClient::connect(&self.daemon.direct).unwrap();
        direct.write_user(number, keys.as_bytes()).unwrap();
    }

    /// The history of messages, the newest first: the text, what became of it
    /// and why.
    fn history(&mut self) -> Vec<(String, String, String)> {
        let all = self.call("msg.history", json!({ "workspace": "home" }));
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let all = all.unwrap()["messages"].as_array().unwrap().clone();
        all.iter()
            .map(|m| (text(&m["message"]), text(&m["status"]), text(&m["reason"])))
            .collect()
    }

    /// Waits until the message has this status, and returns the reason.
    #[track_caller]
    fn becomes(&mut self, message: &str, status: &str) -> String {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let history = self.history();
            let of = history.iter().find(|(text, ..)| text == message);
            if let Some((_, _, why)) = of.filter(|(_, now, _)| now == status) {
                return why.clone();
            }
            assert!(Instant::now() < deadline, "{message}: {history:?}");
            self.draw_for(Duration::from_millis(50));
        }
    }

    /// The programs that are started from now on do not get ready.
    fn hold(self) -> Self {
        std::fs::write(self.dir.join("hold"), "").unwrap();
        self
    }

    fn let_go(&self) {
        std::fs::remove_file(self.dir.join("hold")).unwrap();
    }

    fn noted(&self, what: &str) -> Vec<(String, String)> {
        let mut all: Vec<_> = std::fs::read_dir(&self.dir)
            .unwrap()
            .filter_map(|entry| {
                let path = entry.unwrap().path();
                let name = path.file_name()?.to_str()?.to_owned();
                let tab = name.strip_prefix(what)?.to_owned();
                Some((tab, std::fs::read_to_string(&path).unwrap()))
            })
            .collect();
        all.sort();
        all
    }

    /// The numbers of the tabs whose shell has started, once for each start.
    fn started(&self) -> Vec<usize> {
        let number = |tab: &str| usize::from_str_radix(&tab[tab.len() - 12..], 16).unwrap();
        let noted = self.noted("up.");
        let each = noted
            .iter()
            .flat_map(|(tab, ups)| ups.lines().map(move |_| number(tab)));
        each.collect()
    }

    /// Without a window.
    fn wait_for_shells(&self, tabs: impl Into<Vec<usize>>) {
        let tabs = tabs.into();
        let deadline = Instant::now() + PATIENCE;
        while self.started() != tabs {
            assert!(Instant::now() < deadline, "{:?}", self.started());
            std::thread::sleep(Duration::from_millis(20));
        }
        // The prompt follows the note.
        std::thread::sleep(Duration::from_millis(500));
    }

    fn typed(&self, n: usize) -> String {
        std::fs::read_to_string(self.dir.join(format!("typed.{}", tab_id(n)))).unwrap_or_default()
    }

    fn resumed(n: usize) -> String {
        format!("claude --resume {}\n", conversation(n))
    }

    /// The line in a profile with its own sign-in.
    fn resumed_in_work(n: usize) -> String {
        format!("\"$RUSTERM_CLAUDE\" --resume {}\n", conversation(n))
    }

    #[track_caller]
    fn wait(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            self.window().draw();
            if done(self) {
                return;
            }
            let (started, texts) = (self.started(), self.texts());
            assert!(
                Instant::now() < deadline,
                "no {what}; started {started:?}\n{texts}"
            );
            self.window().take_wake(Duration::from_millis(20));
        }
    }

    fn draw_for(&mut self, time: Duration) {
        let until = Instant::now() + time;
        while Instant::now() < until {
            self.window().draw();
            self.window().take_wake(Duration::from_millis(20));
        }
    }

    /// Waits until exactly these tabs have started, and that no other does.
    #[track_caller]
    fn only(&mut self, tabs: impl IntoIterator<Item = usize>) {
        let tabs: Vec<usize> = tabs
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let deadline = Instant::now() + PATIENCE;
        while self.started().len() < tabs.len() {
            let started = self.started();
            assert!(Instant::now() < deadline, "{started:?} of {tabs:?}");
            self.draw_for(Duration::from_millis(30));
        }
        self.draw_for(A_WHILE);
        assert_eq!(self.started(), tabs);
    }

    fn press(&mut self, id: &str) {
        let window = self.window();
        window
            .runtime_mut()
            .activate(id)
            .unwrap_or_else(|_| panic!("no {id}"));
        window.draw();
    }

    /// Presses a key, as the keyboard does.
    fn key(&mut self, key: Key) {
        let press = KeyPress::new(key, Modifiers::default());
        let _ = self.window().runtime_mut().key(&press).expect("key");
        self.window().draw();
    }

    /// ⌃⌘ with a key, which goes to another profile (#218).
    fn profile_key(&mut self, key: Key) {
        let chord = Modifiers {
            control: true,
            meta: true,
            ..Modifiers::default()
        };
        let window = self.window();
        let outcome = window.key_stroke(&KeyStroke::new(Some(key), chord), None);
        assert!(matches!(outcome, KeyOutcome::Consumed), "{outcome:?}");
        window.draw();
    }

    fn name(&self, id: &str) -> String {
        let dom = self.window.as_ref().unwrap().runtime().dom();
        let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
        dom.get(node).unwrap().name().to_owned()
    }

    fn has(&self, id: &str) -> bool {
        let dom = self.window.as_ref().unwrap().runtime().dom();
        dom.by_id(id).is_some()
    }

    fn texts(&self) -> String {
        let dom = self.window.as_ref().unwrap().runtime().dom();
        let mut left = vec![dom.by_id("window").unwrap()];
        let mut texts = String::new();
        while let Some(node) = left.pop() {
            let data = dom.get(node).unwrap();
            texts.push_str(data.name());
            texts.push('\n');
            left.extend(dom.children(node));
        }
        texts
    }

    /// Asks over the control socket and serves the window until the answer.
    fn call(&mut self, method: &'static str, params: Value) -> Result<Value, String> {
        let (send, answer) = mpsc::channel();
        let control = self.control.clone();
        std::thread::spawn(move || {
            let _ = send.send(rusterm::control::send_request(&control, method, params));
        });
        let deadline = Instant::now() + PATIENCE;
        loop {
            self.window().take_wake(Duration::from_millis(5));
            if let Ok(answer) = answer.try_recv() {
                return answer.map_err(|error| error.to_string());
            }
            assert!(Instant::now() < deadline, "no answer to {method}");
        }
    }

    /// Closes the window as "Keep running" does, and reads what it saved.
    fn quit(&mut self) -> Value {
        let mut window = self.window.take().unwrap();
        assert!(!window.runtime_mut().request_close().expect("close"));
        window.draw();
        window.runtime_mut().activate("quit-detach").unwrap();
        window.draw();
        drop(window);
        self.read()
    }

    fn read(&self) -> Value {
        serde_json::from_slice(&std::fs::read(&self.file).unwrap()).unwrap()
    }

    fn sessions(&self) -> usize {
        let direct = DaemonClient::connect(&self.daemon.direct).unwrap();
        let all = direct.status().unwrap().sessions;
        all.iter().filter(|s| s.exit.is_none()).count()
    }
}

/// Two profiles; the second one is not in view.
fn two_profiles(first: Vec<Value>, selected: usize, second: Vec<Value>) -> Value {
    let work = |mut tab: Value| {
        tab["auth_source"] = json!("oauth");
        tab
    };
    let second = second.into_iter().map(work).collect();
    let mut state = saved(vec![workspace("one", first.len() - 1, first)]);
    state["version"] = json!(2);
    state["profile_index"] = json!(0);
    state["inactive"] = json!([{
        "profile": { "id": OTHER, "name": "Work", "source": "oauth", "configured": true },
        "selected": 0,
        "workspaces": [workspace("two", selected, second)],
    }]);
    state
}

/// As [`one_workspace`], and each tab has a folder of its own.
fn folders(name: &str, count: usize) -> (Value, Vec<PathBuf>) {
    let folder = |n| home().join(format!("{name}-{n}"));
    let folders: Vec<_> = (0..count).map(folder).collect();
    let mut state = one_workspace(count, 0);
    for (n, folder) in folders.iter().enumerate() {
        std::fs::create_dir_all(folder).unwrap();
        state["workspaces"][0]["tabs"][n]["folder"] = json!(folder);
    }
    (state, folders)
}

/// A group of pinned tabs holds the next one for as long as it takes.
fn without_a_time_limit() {
    rusterm::start_on_show::set_group_wait(Duration::from_secs(3600));
}

/// Another program that has the conversation `n`.
struct Holder(Child, PathBuf);

impl Holder {
    fn of(n: usize) -> Self {
        let child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let file = home().join(format!(".claude/sessions/{}.json", child.id()));
        let body = json!({ "sessionId": conversation(n), "pid": child.id() });
        std::fs::write(&file, body.to_string()).unwrap();
        Self(child, file)
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.1);
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// ----- the start ------------------------------------------------------------------

/// The measurement of #217: 100 saved tabs, 3 of them pinned.
#[test]
fn of_a_hundred_saved_tabs_only_the_shown_and_the_pinned_ones_start() {
    let mut desk = Desk::open(&one_workspace(100, 3));
    // Until nothing has started for two seconds.
    let mut started = Vec::new();
    loop {
        desk.draw_for(Duration::from_secs(2));
        let now = desk.started();
        if now.len() >= 4 && now == started {
            break;
        }
        started = now;
    }
    eprintln!("programs started with 100 saved tabs: {}", started.len());
    assert_eq!(started, [0, 1, 2, 99]);
    assert_eq!(desk.sessions(), 4);
}

#[test]
fn the_pinned_tabs_of_every_workspace_and_profile_start() {
    let mut state = saved(vec![
        workspace("one", 1, vec![pinned(0), claude(1), claude(2)]),
        workspace("two", 1, vec![pinned(3), claude(4)]),
    ]);
    let work = |mut tab: Value| {
        tab["auth_source"] = json!("oauth");
        tab
    };
    state["version"] = json!(2);
    state["profile_index"] = json!(0);
    state["inactive"] = json!([{
        "profile": { "id": OTHER, "name": "Work", "source": "oauth", "configured": true },
        "selected": 0,
        "workspaces": [workspace("three", 1, vec![work(pinned(5)), work(claude(6))])],
    }]);
    let mut desk = Desk::open(&state);
    // 4 and 6 are selected, and not shown.
    desk.only([0, 1, 3, 5]);
    desk.wait("the resume", |d| d.typed(1) == Desk::resumed(1));
    assert_eq!(desk.typed(0), Desk::resumed(0));
    desk.press("profile-menu-button");
    desk.press("profile-pick-1");
    desk.only([0, 1, 3, 5, 6]);
}

#[test]
fn a_tab_that_still_runs_is_attached_and_the_others_do_not_start() {
    let mut desk = Desk::open(&one_workspace(4, 0));
    desk.only([3]);
    desk.press("session-1");
    desk.only([1, 3]);
    desk.wait("both resumes", |d| {
        d.typed(1) == Desk::resumed(1) && d.typed(3) == Desk::resumed(3)
    });
    desk.quit();
    desk.start_window();
    desk.only([1, 3]);
    // Nothing was typed a second time.
    assert_eq!(desk.typed(1), Desk::resumed(1));
    assert_eq!(desk.typed(3), Desk::resumed(3));
}

/// A window that finds the shell of a tab in `rustermd` keeps what the file
/// has of the effort.
#[test]
fn a_tab_that_is_attached_keeps_its_effort() {
    let mut state = one_workspace(2, 0);
    let efforts = json!({ conversation(1): "medium" });
    state["workspaces"][0]["tabs"][1]["claude_efforts"] = efforts.clone();
    let mut desk = Desk::open(&state);
    desk.wait("the resume", |d| d.typed(1).contains("--effort medium"));
    desk.quit();
    desk.start_window();
    // A change, so that the file is written anew.
    let pin = json!({ "session_id": tab_id(1) });
    desk.call("tab.pin", pin).unwrap();
    let saved = desk.quit();
    let tab = &saved["workspaces"][0]["tabs"][0];
    assert_eq!(tab["pinned"], true, "{saved}");
    assert_eq!(tab["claude_efforts"], efforts);
}

// ----- the first look -------------------------------------------------------------

/// The first look at a tab and a text to one that is not started resume with
/// the effort that the file holds for the conversation (#384).
#[test]
fn a_tab_that_starts_later_is_resumed_with_its_effort() {
    let mut state = one_workspace(3, 0);
    for n in [0, 1] {
        let tabs = &mut state["workspaces"][0]["tabs"];
        tabs[n]["claude_efforts"] = json!({ conversation(n): "medium" });
    }
    let mut desk = Desk::open(&state);
    desk.wait("the shown tab", |d| d.typed(2) == Desk::resumed(2));
    let line = |n| format!("claude --resume {} --effort medium\n", conversation(n));
    let focus = json!({ "session_id": tab_id(0) });
    desk.call("tab.focus", focus).unwrap();
    desk.wait("the resume line", |d| d.typed(0) == line(0));
    let send = json!({ "session_id": tab_id(1), "text": "hello" });
    desk.call("tab.send", send).unwrap();
    desk.wait("the resume line", |d| d.typed(1).starts_with(&line(1)));
}

/// A saved `agy` tab with the number `n`, and its conversation as `agy` keeps it.
fn agy(n: usize) -> Value {
    let id = conversation(n);
    let dir = home().join(".gemini/antigravity-cli/conversations");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{id}.db")), "made up").unwrap();
    json!({
        "tab_id": tab_id(n),
        "folder": home(),
        "other_agent": { "kind": "agy", "session_id": id },
        "session_name": format!("tab-{n}"),
    })
}

/// #412: the first look of an `agy` tab says what Claude Code's says, and takes
/// no keys either.
#[test]
fn an_agy_tab_that_starts_says_that_its_conversation_is_resumed() {
    let line = format!("agy --no-server --conversation {}\n", conversation(0));
    let state = saved(vec![workspace("home", 1, vec![agy(0), claude(1)])]);
    let mut desk = Desk::open(&state);
    desk.only([1]);
    desk.daemon
        .hold(&["spawn_session"], Duration::from_secs(60));
    desk.press("session-0");
    let texts = desk.texts();
    assert!(texts.contains("Starting this tab…"), "{texts}");
    assert!(
        texts.contains("Its saved agy conversation is resumed."),
        "{texts}"
    );
    assert!(!texts.contains("saved Claude conversation"), "{texts}");
    desk.key(Key::Enter);
    desk.daemon.release();
    desk.wait("the resume", |d| d.typed(0) == line);
    desk.draw_for(A_WHILE);
    assert_eq!(desk.typed(0), line);
}

/// Which of the two is resumed is known only after the look at their files.
#[test]
fn a_tab_with_both_conversations_names_none_before_one_is_taken() {
    let mut both = agy(0);
    both["claude_session_id"] = json!(conversation(2));
    let state = saved(vec![workspace("home", 1, vec![both, claude(1)])]);
    let mut desk = Desk::open(&state);
    desk.only([1]);
    desk.daemon
        .hold(&["spawn_session"], Duration::from_secs(60));
    desk.press("session-0");
    let texts = desk.texts();
    assert!(texts.contains("Starting this tab…"), "{texts}");
    assert!(!texts.contains("conversation is resumed."), "{texts}");
    desk.daemon.release();
}

#[test]
fn showing_a_tab_starts_it_once_and_the_window_does_not_wait() {
    let mut desk = Desk::open(&one_workspace(3, 0));
    desk.only([2]);
    desk.wait("the resume", |d| d.typed(2) == Desk::resumed(2));
    desk.daemon
        .hold(&["spawn_session"], Duration::from_secs(60));
    let before = requests_of_this_thread().len();
    let clock = Instant::now();
    for _ in 0..3 {
        desk.press("session-0");
        desk.press("session-2");
    }
    desk.press("session-0");
    assert!(clock.elapsed() < Duration::from_secs(5));
    let texts = desk.texts();
    assert!(texts.contains("Starting this tab…"), "{texts}");
    assert!(
        texts.contains("Its saved Claude conversation is resumed."),
        "{texts}"
    );
    // No longer the moon, and it has a name as any tab.
    assert_eq!(desk.name("session-0"), "tab-0");
    // Keys go nowhere.
    desk.key(Key::Enter);
    desk.daemon.release();
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
    desk.wait("the terminal", |d| {
        !d.texts().contains("Starting this tab…")
    });
    desk.only([0, 2]);
    assert_eq!(requests_of_this_thread()[before..], [] as [String; 0]);
    assert_eq!(desk.daemon.asked("spawn_session", None), 2);
    // The keyboard is in the terminal.
    desk.key(Key::Enter);
    let line = format!("{}\n", Desk::resumed(0));
    desk.wait("the typed text", |d| d.typed(0) == line);
}

/// ⌘ held over the place of a terminal that is not there yet (#117).
#[test]
fn a_tab_that_starts_takes_the_keys_that_are_held_over_it() {
    let mut desk = Desk::open(&one_workspace(3, 0));
    desk.only([2]);
    desk.daemon
        .hold(&["spawn_session"], Duration::from_secs(60));
    desk.press("session-0");
    let command = Modifiers {
        meta: true,
        ..Modifiers::default()
    };
    for (x, y) in [(700., 120.), (700., 400.), (700., 700.)] {
        let runtime = desk.window().runtime_mut();
        runtime.dispatch(Event::PointerMove { x, y }).unwrap();
        runtime.dispatch_modifiers(command).unwrap();
        desk.window().draw();
        assert!(desk.texts().contains("Starting this tab…"));
        assert!(!desk.has("terminal-grid-0"));
        let runtime = desk.window().runtime_mut();
        runtime.dispatch_modifiers(Modifiers::default()).unwrap();
        desk.window().draw();
    }
    desk.daemon.release();
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
}

/// As a click in the switcher does (docs/profile-shortcuts.md).
#[test]
fn a_switch_to_a_profile_starts_its_selected_tab_alone_and_once() {
    for by_key in [true, false] {
        let go = |desk: &mut Desk, profile: usize| {
            if by_key {
                desk.profile_key(Key::Character((profile + 1).to_string()));
            } else {
                desk.press("profile-menu-button");
                desk.press(&format!("profile-pick-{profile}"));
            }
        };
        let second = vec![claude(1), claude(2), claude(3)];
        let mut desk = Desk::open(&two_profiles(vec![claude(0)], 1, second));
        desk.only([0]);
        desk.daemon
            .hold(&["spawn_session"], Duration::from_secs(60));
        go(&mut desk, 1);
        go(&mut desk, 0);
        go(&mut desk, 1);
        assert!(desk.texts().contains("Starting this tab…"), "{by_key}");
        desk.daemon.release();
        desk.wait("the terminal", |d| {
            d.typed(2) == Desk::resumed_in_work(2) && !d.texts().contains("Starting this tab…")
        });
        desk.only([0, 2]);
        // The keyboard is in the terminal.
        desk.key(Key::Enter);
        let line = format!("{}\n", Desk::resumed_in_work(2));
        desk.wait("the typed text", |d| d.typed(2) == line);
    }
}

/// Each profile that is passed is shown, so its selected tab starts. The
/// keyboard is only for the one at the end.
#[test]
fn a_tab_of_a_profile_that_was_passed_does_not_take_the_keyboard() {
    let mut state = two_profiles(vec![claude(0)], 0, vec![claude(1), claude(3)]);
    let mut third = state["inactive"][0].clone();
    third["profile"]["id"] = json!("dddddddddddddddddddddddddddddddd");
    third["profile"]["name"] = json!("Third");
    third["workspaces"][0]["tabs"][0]["tab_id"] = json!(tab_id(2));
    third["workspaces"][0]["tabs"][0]["claude_session_id"] = json!(conversation(2));
    third["workspaces"][0]["tabs"][1]["tab_id"] = json!(tab_id(4));
    third["workspaces"][0]["tabs"][1]["claude_session_id"] = json!(conversation(4));
    state["inactive"].as_array_mut().unwrap().push(third);
    let mut desk = Desk::open(&state);
    desk.only([0]);
    desk.daemon
        .hold(&["spawn_session"], Duration::from_secs(60));
    desk.profile_key(Key::ArrowDown);
    desk.profile_key(Key::ArrowDown);
    desk.daemon.release();
    desk.wait("the terminal", |d| {
        [1, 2]
            .iter()
            .all(|&n| d.typed(n) == Desk::resumed_in_work(n))
            && !d.texts().contains("Starting this tab…")
    });
    desk.only([0, 1, 2]);
    desk.key(Key::Enter);
    let line = format!("{}\n", Desk::resumed_in_work(2));
    desk.wait("the typed text", |d| d.typed(2) == line);
    assert_eq!(desk.typed(1), Desk::resumed_in_work(1));
}

#[test]
fn a_tab_that_is_closed_while_it_starts_leaves_no_shell() {
    let mut desk = Desk::open(&one_workspace(3, 0));
    desk.only([2]);
    desk.daemon
        .hold(&["spawn_session"], Duration::from_secs(60));
    desk.press("session-0");
    desk.press("close-0");
    desk.daemon.release();
    // Its neighbour is shown then, and starts.
    desk.wait("the end of its shell", |d| {
        d.started().contains(&1) && d.sessions() == 2
    });
    assert_eq!(desk.typed(0), "");
}

#[test]
fn a_conversation_that_runs_elsewhere_is_checked_when_the_tab_starts() {
    // The tests share one home: no other test has this conversation.
    let mut state = one_workspace(2, 0);
    state["workspaces"][0]["tabs"][0]["claude_session_id"] = json!(conversation(1000));
    let mut desk = Desk::open(&state);
    desk.only([1]);
    let _holder = Holder::of(1000);
    desk.press("session-0");
    desk.wait("the notice", |d| d.has("resume-notice"));
    let texts = desk.texts();
    assert!(texts.contains("is still open somewhere else"), "{texts}");
    assert_eq!(desk.typed(0), "");
    let saved = desk.quit();
    let tab = &saved["workspaces"][0]["tabs"][0];
    assert_eq!(tab["waiting_claude_session_id"], json!(conversation(1000)));
    assert_eq!(tab["session_name"], "tab-0");
}

// ----- how it looks ---------------------------------------------------------------

#[test]
fn a_tab_that_has_not_started_is_named_so_and_counts_in_no_status() {
    let mut waiting = claude(0);
    waiting["last_status"] = json!("waiting");
    let mut running = claude(2);
    running["last_status"] = json!("running");
    let state = saved(vec![
        workspace("one", 1, vec![waiting, claude(1)]),
        workspace("two", 0, vec![running]),
    ]);
    let mut desk = Desk::open(&state);
    desk.only([1]);
    assert_eq!(desk.name("session-0"), "tab-0, Claude, Not started");
    assert_eq!(desk.name("session-1"), "tab-1");
    for id in ["workspace-0-Waiting", "workspace-1-Running"] {
        assert!(!desk.has(id), "{id}");
    }
    let texts = desk.texts();
    assert!(texts.contains("0 waiting"), "{texts}");
    assert!(texts.contains("2 sessions"), "{texts}");
    assert_eq!(texts.lines().filter(|line| *line == "idle").count(), 2);
    // A start brings the status of the last run back, as before.
    desk.press("session-0");
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
    assert_eq!(desk.name("session-0"), "tab-0");
}

// ----- nothing is lost ------------------------------------------------------------

/// One tab of each kind that an older version can have saved.
fn kinds() -> Value {
    let mut full = claude(0);
    full["last_status"] = json!("waiting");
    full["task_summary"] = json!("Approve the change");
    full["former_name"] = json!("older name");
    let mut resuming = claude(1);
    resuming["resume_pending"] = json!(true);
    let mut waits = claude(2);
    waits.as_object_mut().unwrap().remove("claude_session_id");
    waits["waiting_claude_session_id"] = json!(conversation(2));
    let mut gone = claude(3);
    gone["folder"] = json!("/tmp/rt-show-no-such-folder");
    let shell = json!({ "tab_id": tab_id(4), "folder": home(), "last_status": "done" });
    let tabs = vec![full, resuming, waits, gone, shell, claude(5)];
    saved(vec![workspace("home", 5, tabs)])
}

fn tabs(state: &Value) -> Vec<Value> {
    let tabs = state["workspaces"][0]["tabs"].as_array().unwrap();
    // What this version writes for every tab, and the older one too.
    let plain = |tab: &Value| {
        let mut tab = tab.clone();
        let map = tab.as_object_mut().unwrap();
        map.retain(|_, value| !value.is_null() && *value != json!(false));
        map.remove("auth_source");
        map.remove("features");
        map.remove("auto_nudge");
        tab
    };
    tabs.iter().map(plain).collect()
}

#[test]
fn a_tab_that_was_never_started_is_saved_as_it_was_read() {
    let state = kinds();
    let mut desk = Desk::open(&state);
    desk.only([5]);
    desk.wait("the resume", |d| d.typed(5) == Desk::resumed(5));
    // A change makes the window write, as before a crash.
    desk.call("tab.move", json!({ "session_id": tab_id(5), "delta": -1 }))
        .unwrap();
    desk.call("tab.move", json!({ "session_id": tab_id(5), "delta": 1 }))
        .unwrap();
    desk.draw_for(A_WHILE);
    assert_eq!(tabs(&desk.read())[..5], tabs(&state)[..5], "while it runs");
    assert_eq!(tabs(&desk.quit())[..5], tabs(&state)[..5], "after the quit");
    desk.start_window();
    desk.draw_for(A_WHILE);
    assert_eq!(tabs(&desk.quit())[..5], tabs(&state)[..5], "after another");
}

#[test]
fn a_tab_whose_folder_is_gone_keeps_its_conversation() {
    let mut desk = Desk::open(&kinds());
    desk.only([5]);
    desk.press("session-3");
    desk.draw_for(A_WHILE);
    let tab = tabs(&desk.quit())[3].clone();
    assert_eq!(tab["claude_session_id"], json!(conversation(3)));
    assert_eq!(tab["session_name"], "tab-3");
}

#[test]
fn a_tab_that_failed_to_start_resumes_when_it_is_tried_again() {
    let mut state = one_workspace(2, 0);
    let folder = home().join("comes-later");
    state["workspaces"][0]["tabs"][0]["folder"] = json!(folder);
    let mut desk = Desk::open(&state);
    desk.only([1]);
    desk.press("session-0");
    desk.wait("the failure", |d| d.has("try-again"));
    std::fs::create_dir(&folder).unwrap();
    desk.press("try-again");
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
    let tab = tabs(&desk.quit())[0].clone();
    assert_eq!(tab["claude_session_id"], json!(conversation(0)));
    assert_eq!(tab["session_name"], "tab-0");
}

#[test]
fn of_two_tabs_with_one_conversation_only_one_resumes_it() {
    let mut twin = claude(1);
    twin["claude_session_id"] = json!(conversation(0));
    let tabs = vec![claude(0), twin, claude(2)];
    let mut desk = Desk::open(&saved(vec![workspace("home", 2, tabs)]));
    desk.only([2]);
    desk.press("session-1");
    desk.press("session-0");
    desk.only([0, 1, 2]);
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
    assert_eq!(desk.typed(1), "");
}

// ----- pinned tabs, in groups --------------------------------------------------------

#[test]
fn pinned_tabs_start_four_at_a_time() {
    without_a_time_limit();
    let mut desk = Desk::new(&one_workspace(11, 10)).hold();
    desk.start_window();
    // The shown one, and the first group.
    desk.only([0, 1, 2, 3, 10]);
    desk.let_go();
    desk.only((0..11).collect::<Vec<_>>());
}

#[test]
fn a_group_that_does_not_get_ready_holds_the_next_for_ten_seconds() {
    let mut desk = Desk::new(&one_workspace(7, 6)).hold();
    let clock = Instant::now();
    desk.start_window();
    desk.wait("the next group", |d| {
        d.started().contains(&4) || d.started().contains(&5)
    });
    let took = clock.elapsed();
    assert!(took >= Duration::from_secs(10), "{took:?}");
    desk.wait("all of it", |d| d.started().len() == 7);
}

#[test]
fn a_pinned_tab_that_is_not_resumed_does_not_hold_the_next_group() {
    without_a_time_limit();
    let _holders: Vec<Holder> = (2000..2002).map(Holder::of).collect();
    let mut state = one_workspace(7, 6);
    for n in 0..2 {
        state["workspaces"][0]["tabs"][n]["claude_session_id"] = json!(conversation(2000 + n));
    }
    for n in 2..4 {
        // Its shell cannot start there.
        state["workspaces"][0]["tabs"][n]["folder"] = json!("/tmp/rt-show-no-such-folder");
    }
    let mut desk = Desk::new(&state);
    desk.start_window();
    desk.wait("the next group", |d| d.started().ends_with(&[4, 5, 6]));
    desk.press("session-0");
    assert!(desk.has("resume-notice"));
}

#[test]
fn a_pinned_tab_that_is_closed_or_unpinned_leaves_its_group() {
    without_a_time_limit();
    let mut desk = Desk::new(&one_workspace(9, 8)).hold();
    desk.start_window();
    desk.only([0, 1, 2, 3, 8]);
    let off = json!(false);
    // 4 first: the group is through with the last of the others.
    for n in [4, 0, 1, 2, 3] {
        let pin = json!({ "session_id": tab_id(n), "pinned": off });
        desk.call("tab.pin", pin).unwrap();
        if n == 0 {
            desk.call("tab.close", json!({ "session_id": tab_id(0) }))
                .unwrap();
        }
    }
    // The whole group is through, and 4 is not pinned any more.
    desk.wait("the rest", |d| d.started() == [0, 1, 2, 3, 5, 6, 7, 8]);
    desk.only([0, 1, 2, 3, 5, 6, 7, 8]);
}

#[test]
fn a_pinned_tab_that_is_shown_starts_at_once() {
    without_a_time_limit();
    let mut desk = Desk::new(&one_workspace(11, 10)).hold();
    desk.start_window();
    desk.only([0, 1, 2, 3, 10]);
    desk.press("session-8");
    desk.only([0, 1, 2, 3, 8, 10]);
}

// ----- the control commands ----------------------------------------------------------

#[test]
fn the_control_commands_know_a_tab_that_has_not_started() {
    let mut desk = Desk::open(&one_workspace(4, 0));
    desk.only([3]);
    desk.wait("the resume", |d| d.typed(3) == Desk::resumed(3));
    let list = desk.call("tab.list", json!({})).unwrap();
    let tab = &list["tabs"][0];
    assert_eq!(tab["status"], "not_started");
    assert_eq!(tab["program"], "claude");
    assert_eq!(tab["session_id"], Value::Null);
    let status = desk.call("tab.status", json!({ "target": "tab-0" }));
    assert_eq!(status.unwrap()["status"], "not_started");

    let refused = |desk: &mut Desk, method, params| {
        let error = desk.call(method, params).unwrap_err();
        assert!(error.contains("tab 'tab-0' has not started"), "{error}");
    };
    for name in ["tab-0".to_owned(), tab_id(0)] {
        refused(&mut desk, "tab.read", json!({ "target": name }));
    }
    let all = json!({ "to": "@all", "message": "to all" });
    let answer = desk.call("msg.send", all).unwrap();
    assert_eq!(answer["deliveries"].as_array().unwrap().len(), 1);
    assert_eq!(answer["not_started"], 3);

    let mode = json!({ "target": "tab-0", "mode": "off" });
    desk.call("tab.auto_nudge", mode).unwrap();
    let pin = json!({ "target": "tab-1", "pinned": true });
    assert_eq!(desk.call("tab.pin", pin).unwrap()["pinned"], true);
    let step = json!({ "target": "tab-0", "delta": 1 });
    assert_eq!(desk.call("tab.move", step).unwrap()["moved"], true);
    desk.only([3]);

    let closed = desk.call("tab.close", json!({ "target": "tab-2" }));
    assert_eq!(closed.unwrap()["closed"], true);
    desk.only([3]);

    let focused = desk.call("tab.focus", json!({ "target": "tab-0" }));
    assert_eq!(focused.unwrap()["active"], true);
    desk.only([0, 3]);
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
}

/// Runs the `rusterm` of a tab in the workspace "home".
fn cli(desk: &mut Desk, args: &[&str]) -> (String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rusterm"));
    command
        .args(args)
        .alone()
        .env("HOME", home())
        .env("RUSTERM_SOCKET", &desk.control)
        .env("RUSTERM_WORKSPACE", "home");
    let run = std::thread::spawn(move || command.output().unwrap());
    while !run.is_finished() {
        desk.window().draw();
        desk.window().take_wake(Duration::from_millis(5));
    }
    let done = run.join().unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim_end().to_owned();
    (text(&done.stdout), text(&done.stderr))
}

#[test]
fn the_command_line_names_a_tab_that_has_not_started() {
    let mut desk = Desk::open(&one_workspace(5, 0));
    desk.only([4]);
    desk.wait("the resume", |d| d.typed(4) == Desk::resumed(4));
    let (list, _) = cli(&mut desk, &["tab", "list"]);
    let line = list.lines().next().unwrap();
    assert!(
        line.starts_with("  #-  [home:0]  claude  Not started  tab-0"),
        "{line}"
    );
    let (_, error) = cli(&mut desk, &["tab", "read", "tab-0"]);
    assert_eq!(error, "error: tab 'tab-0' has not started");
    let (sent, _) = cli(&mut desk, &["msg", "send", "@all", "hi"]);
    // The program in tab 4 has no readable input box yet, so its message is queued
    // instead of dropped (docs/message-queue.md).
    let all = "Delivered to 0 tabs. Queued for 1 tab. Not sent to 4 tabs that have not started.";
    assert_eq!(sent.lines().next(), Some(all));
    for (args, said) in [
        (&["tab", "pin", "tab-0"][..], "Pinned tab 'tab-0'"),
        (&["tab", "unpin", "tab-0"], "Unpinned tab 'tab-0'"),
        (
            &["tab", "move", "tab-0", "--to", "1"],
            "Moved tab 'tab-0' to index 1",
        ),
        (&["tab", "close", "tab-1"], "Closed tab 'tab-1'"),
    ] {
        assert_eq!(cli(&mut desk, args).0, said);
    }
    desk.only([4]);
    assert_eq!(
        cli(&mut desk, &["tab", "focus", "tab-2"]).0,
        "Focused tab 'tab-2'"
    );
    desk.only([2, 4]);
}

// ----- opening a folder that has a tab ------------------------------------------------

#[test]
fn a_folder_opened_with_reuse_resumes_its_tab() {
    let (state, folders) = folders("reuse", 4);
    let mut desk = Desk::open(&state);
    desk.only([3]);
    for (n, focus) in [(0, false), (1, true)] {
        let open = json!({ "cwd": folders[n], "reuse_existing": true, "focus": focus });
        let answer = desk.call("tab.open", open).unwrap();
        assert_eq!(answer["reused"], true, "{answer}");
        assert_eq!(answer["tab_id"], json!(tab_id(n)));
        assert_eq!(answer["session_id"], Value::Null);
        desk.wait("the resume", |d| d.typed(n) == Desk::resumed(n));
    }
    desk.only([0, 1, 3]);
    let kept = tabs(&desk.quit());
    for n in [0, 1] {
        assert_eq!(kept[n]["claude_session_id"], json!(conversation(n)));
        assert_eq!(kept[n]["session_name"], json!(format!("tab-{n}")));
    }
}

#[test]
fn a_tab_that_is_starting_is_not_started_again_by_reuse() {
    let (state, folders) = folders("again", 3);
    let mut desk = Desk::open(&state);
    desk.only([2]);
    desk.daemon
        .hold(&["spawn_session"], Duration::from_secs(60));
    desk.press("session-0");
    let open = json!({ "cwd": folders[0], "reuse_existing": true });
    let answer = desk.call("tab.open", open).unwrap();
    assert_eq!(answer["tab_id"], json!(tab_id(0)));
    desk.daemon.release();
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
    desk.only([0, 2]);
    assert_eq!(desk.daemon.asked("spawn_session", None), 2);
}

#[test]
fn a_command_does_not_go_into_a_tab_that_resumes_its_conversation() {
    let (state, folders) = folders("command", 3);
    let mut desk = Desk::open(&state);
    desk.only([2]);
    let open = json!({ "cwd": folders[0], "reuse_existing": true, "cmd": "make" });
    let error = desk.call("tab.open", open.clone()).unwrap_err();
    assert!(error.contains("tab 'tab-0' has not started"), "{error}");
    desk.only([2]);
    // Nor in front of the resume line.
    desk.daemon
        .hold(&["spawn_session"], Duration::from_secs(60));
    desk.press("session-0");
    let error = desk.call("tab.open", open).unwrap_err();
    assert!(error.contains("tab 'tab-0' has not started"), "{error}");
    desk.daemon.release();
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
}

#[test]
fn reuse_takes_a_tab_that_runs_before_one_that_has_not_started() {
    let mut desk = Desk::open(&one_workspace(3, 0));
    desk.only([2]);
    let open = json!({ "cwd": home(), "reuse_existing": true });
    let answer = desk.call("tab.open", open).unwrap();
    assert_eq!(answer["tab_id"], json!(tab_id(2)));
    assert!(answer["session_id"].is_u64());
    desk.only([2]);
}

#[test]
fn the_folders_of_tabs_that_have_not_started_are_open() {
    let group = home().join("group");
    for repo in ["api", "web"] {
        std::fs::create_dir_all(group.join(repo).join(".git")).unwrap();
    }
    let mut state = one_workspace(2, 0);
    state["workspaces"][0]["folder"] = json!(group);
    state["workspaces"][0]["tabs"][0]["folder"] = json!(group.join("api"));
    let mut desk = Desk::open(&state);
    desk.only([1]);
    let found = desk.call("workspace.discover", json!({})).unwrap();
    let repos = found["repos"].as_array().unwrap();
    assert_eq!(repos[0]["name"], "api");
    assert_eq!(repos[0]["open_session_ids"], json!([]));
    assert_eq!(repos[0]["not_started_tab_ids"], json!([tab_id(0)]));
    assert_eq!(repos[1]["not_started_tab_ids"], json!([]));
    // The picker shows the tab, and opens no second one.
    desk.press("quick-open-tab");
    desk.press("quick-tab-row-1");
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
    desk.only([0, 1]);
    assert_eq!(tabs(&desk.quit()).len(), 2);
}

// ----- closing, and a window that ends early -------------------------------------------

#[test]
fn a_workspace_with_tabs_that_have_not_started_is_not_closed_without_a_question() {
    let state = saved(vec![
        workspace("one", 1, vec![claude(0), claude(1)]),
        workspace("two", 0, vec![claude(2)]),
    ]);
    let mut desk = Desk::open(&state);
    desk.wait("the resume", |d| d.typed(1) == Desk::resumed(1));
    desk.draw_for(A_WHILE);
    desk.press("close-workspace");
    assert!(desk.has("close-workspace-dialog"));
    let texts = desk.texts();
    // Nothing is active, so nothing is said to stop.
    assert!(texts.contains("Close workspace \"one\"?"), "{texts}");
    desk.press("close-workspace-dialog-cancel");
    assert_eq!(tabs(&desk.quit()).len(), 2);
}

#[test]
fn a_tab_that_is_starting_counts_when_its_workspace_is_closed() {
    let state = saved(vec![
        workspace("one", 1, vec![claude(0), claude(1)]),
        workspace("two", 0, vec![claude(2)]),
    ]);
    let mut desk = Desk::open(&state);
    desk.wait("the resume", |d| d.typed(1) == Desk::resumed(1));
    desk.draw_for(A_WHILE);
    desk.daemon
        .hold(&["spawn_session"], Duration::from_secs(60));
    desk.press("session-0");
    desk.press("close-workspace");
    assert!(desk.has("close-workspace-dialog"));
    desk.press("close-workspace-dialog-cancel");
    desk.daemon.release();
}

/// The window does not know its shell yet, but `rustermd` starts it.
#[test]
fn a_window_whose_first_tab_is_starting_is_not_closed_without_the_question() {
    let mut desk = Desk::new(&one_workspace(2, 0));
    desk.daemon
        .hold(&["spawn_session"], Duration::from_secs(60));
    desk.start_window();
    desk.draw_for(Duration::from_millis(200));
    let closes = desk.window().runtime_mut().request_close().unwrap();
    assert!(!closes);
    desk.window().draw();
    assert!(desk.has("quit-dialog"));
    desk.press("quit-cancel");
    desk.daemon.release();
    desk.wait("the resume", |d| d.typed(1) == Desk::resumed(1));
}

#[test]
fn a_tab_that_waits_for_a_conversation_waits_as_long_as_another_tab_has_it() {
    let mut waits = claude(1);
    waits.as_object_mut().unwrap().remove("claude_session_id");
    waits["waiting_claude_session_id"] = json!(conversation(0));
    let mut desk = Desk::open(&saved(vec![workspace("home", 0, vec![claude(0), waits])]));
    let still_waits = |state: &Value| {
        let tab = &tabs(state)[1];
        assert_eq!(tab["waiting_claude_session_id"], json!(conversation(0)));
        assert_eq!(tab["session_name"], "tab-1");
    };
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
    // Shown while the other one runs.
    desk.press("session-1");
    desk.wait("the notice", |d| d.has("resume-notice"));
    assert_eq!(desk.typed(1), "");
    still_waits(&desk.quit());
    // And the next window.
    desk.start_window();
    desk.draw_for(A_WHILE);
    still_waits(&desk.quit());
    desk.start_window();
    desk.call("tab.close", json!({ "session_id": tab_id(0) }))
        .unwrap();
    desk.draw_for(A_WHILE);
    let state = desk.quit();
    let left = &tabs(&state)[0];
    assert_eq!(left["waiting_claude_session_id"], json!(conversation(0)));
}

/// A shell of the tab `n` that an earlier window has left.
fn left_shell(desk: &Desk, n: usize) -> u64 {
    let options = sh(&desk.script()).env("RUSTERM_TAB_ID", tab_id(n));
    let request = rusterm::daemon::SpawnSessionRequest::from_options("home".into(), options, false);
    let direct = DaemonClient::connect(&desk.daemon.direct).unwrap();
    direct.spawn_session(request).unwrap().id
}

#[test]
fn a_shell_that_an_earlier_window_left_before_the_resume_line_gets_it() {
    let mut state = one_workspace(5, 0);
    for n in 0..4 {
        state["workspaces"][0]["tabs"][n]["resume_pending"] = json!(true);
    }
    let mut desk = Desk::new(&state).hold();
    left_shell(&desk, 0);
    // The user has used this one since.
    let used = left_shell(&desk, 1);
    let direct = DaemonClient::connect(&desk.daemon.direct).unwrap();
    direct.write_user(used, b"ls\r").unwrap();
    // `tab send` left a text in this one. It does not count as input.
    let sent = left_shell(&desk, 2);
    desk.wait_for_shells([0, 1, 2]);
    direct.send_control_input(sent, "make", false).unwrap();
    desk.start_window();
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
    desk.only([0, 1, 2, 4]);
    assert_eq!(desk.typed(1), "ls\n");
    assert_eq!(desk.typed(2), "");
    // Its Claude has not reported yet: another window does not type it again.
    desk.quit();
    desk.start_window();
    desk.draw_for(A_WHILE * 3);
    desk.let_go();
    desk.draw_for(A_WHILE);
    assert_eq!(desk.typed(0), Desk::resumed(0));
}

#[test]
fn a_command_for_a_profile_that_is_not_in_view_starts_none_of_its_tabs() {
    let second = vec![claude(1), claude(2), claude(3), claude(4)];
    let mut desk = Desk::open(&two_profiles(vec![claude(0)], 3, second));
    desk.only([0]);
    let pin = json!({ "session_id": tab_id(1), "pinned": true });
    desk.call("tab.pin", pin).unwrap();
    let step = json!({ "session_id": tab_id(2), "delta": 1 });
    desk.call("tab.move", step).unwrap();
    let close = json!({ "session_id": tab_id(3) });
    desk.call("tab.close", close).unwrap();
    desk.only([0]);
    // Named itself, it starts.
    let focus = json!({ "session_id": tab_id(4) });
    desk.call("tab.focus", focus).unwrap();
    desk.only([0, 4]);
}

// ----- a text for a tab that has not started ------------------------------------------

/// Runs in a tab in place of Claude Code, and notes what is submitted.
#[test]
#[ignore = "the stand-in for Claude Code"]
fn stand_in() {
    use std::io::{Read, Write};
    let Ok(file) = std::env::var("SENT") else {
        return;
    };
    let mut claude = FakeClaude::default();
    // Whether the folder is trusted.
    claude.question = std::path::Path::new(&file).with_file_name("asks").exists();
    let is = |what: &str| std::path::Path::new(&file).with_file_name(what).exists();
    let (lingers, slow, works) = (is("lingers"), is("slow"), is("works"));
    claude.inline = is("inline");
    let (send, keys) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = [0; 65536];
        let mut all = String::new();
        while let Ok(n @ 1..) = std::io::stdin().read(&mut bytes) {
            let _ = send.send(bytes[..n].to_vec());
            all.push_str(&String::from_utf8_lossy(&bytes[..n]));
            // It shuts down: what comes now is left for the shell.
            if lingers && all.contains("exit") && all.ends_with('\r') {
                return;
            }
        }
    });
    loop {
        // SAFETY: the call fills a plain struct that is ours.
        let size = unsafe {
            let mut size: libc::winsize = std::mem::zeroed();
            libc::ioctl(0, libc::TIOCGWINSZ, &mut size);
            size
        };
        (claude.columns, claude.rows) = (usize::from(size.ws_col), usize::from(size.ws_row));
        let mut out = std::io::stdout();
        let _ = out.write_all(claude.screen().as_bytes());
        let _ = out.flush();
        let ready = file.replace("/sent.", "/ready.");
        std::fs::write(ready, "").unwrap();
        match keys.recv_timeout(Duration::from_millis(200)) {
            Ok(bytes) => {
                claude.key(&bytes);
                std::fs::write(&file, claude.sent.join("\n")).unwrap();
                let last = claude.sent.last().map(String::as_str);
                if matches!(last, Some("exit" | "ANSWER 'n'")) {
                    if lingers {
                        // Its empty box stays for a moment.
                        let _ = out.write_all(claude.screen().as_bytes());
                        let _ = out.flush();
                        std::thread::sleep(Duration::from_millis(500));
                    }
                    return;
                }
                // The answer lets it work on.
                claude.working = works && matches!(last, Some("ANSWER 'y'"));
                if slow && bytes.ends_with(b"\r") {
                    std::thread::sleep(Duration::from_millis(700));
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Tab 3 is shown and resumed; the programs that start next do not get ready.
fn held_desk(state: &Value) -> Desk {
    let mut desk = Desk::new(state).with_input_box();
    desk.start_window();
    desk.only([3]);
    desk.wait("the resume", |d| d.typed(3) == Desk::resumed(3));
    desk.hold()
}

#[test]
fn a_text_starts_the_tab_and_is_sent_when_claude_is_ready() {
    let mut desk = held_desk(&one_workspace(4, 0));
    for (target, text) in [("tab-0".to_owned(), "first"), (tab_id(0), "second")] {
        let send = json!({ "target": target, "text": text });
        let answer = desk.call("tab.send", send).unwrap();
        assert_eq!(answer["starting"], true, "{answer}");
        assert_eq!(answer["sent"], false);
        assert_eq!(answer["name"], "tab-0");
        assert_eq!(answer["tab_id"], json!(tab_id(0)));
    }
    desk.only([0, 3]);
    // The view stays, and the shell gets the resume line alone.
    let list = desk.call("tab.list", json!({})).unwrap();
    assert_eq!(list["tabs"][3]["active"], true);
    assert_eq!(desk.typed(0), Desk::resumed(0));
    desk.let_go();
    desk.wait("both texts", |d| d.sent(0) == "first\nsecond");
    assert_eq!(desk.typed(0), Desk::resumed(0));
    // A text that arrived is in no history, as for any other tab.
    let history = desk.history();
    let of = |(text, ..): &(String, String, String)| text == "first" || text == "second";
    assert!(!history.iter().any(of), "{history:?}");
}

#[test]
fn a_message_is_in_the_history_from_the_start_on() {
    let mut desk = held_desk(&one_workspace(4, 0));
    let message = json!({ "to": "tab-0", "message": "history-1", "from_label": "me" });
    let answer = desk.call("msg.send", message).unwrap();
    let to = &answer["deliveries"][0];
    assert_eq!(to["status"], "starting", "{answer}");
    assert_eq!(to["name"], "tab-0");
    assert_eq!(to["tab_id"], json!(tab_id(0)));
    assert!(to["id"].is_u64());
    desk.becomes("history-1", "starting");
    desk.let_go();
    desk.becomes("history-1", "delivered");
    assert_eq!(desk.sent(0), "[Message from me] history-1");
    let history = desk.history();
    let of = history.iter().filter(|(text, ..)| text == "history-1");
    assert_eq!(of.count(), 1);
}

#[test]
fn a_text_is_dropped_when_claude_does_not_get_ready_in_time() {
    rusterm::start_on_show::set_text_wait(Duration::from_secs(4));
    let mut desk = held_desk(&one_workspace(4, 0));
    let message = json!({ "to": "tab-0", "message": "late-1" });
    desk.call("msg.send", message).unwrap();
    let send = json!({ "target": "tab-0", "text": "late-2" });
    desk.call("tab.send", send).unwrap();
    for text in ["late-1", "late-2"] {
        let why = desk.becomes(text, "failed");
        assert_eq!(why, "Claude was not ready in time");
    }
    desk.let_go();
    desk.draw_for(A_WHILE * 2);
    assert_eq!(desk.sent(0), "");
    assert_eq!(desk.typed(0), Desk::resumed(0));
}

#[test]
fn a_text_is_dropped_when_claude_does_not_come() {
    let mut state = one_workspace(4, 0);
    let tabs = &mut state["workspaces"][0]["tabs"];
    tabs[0]["claude_session_id"] = json!(conversation(3000));
    tabs[1]["folder"] = json!("/tmp/rt-show-no-such-folder");
    let mut desk = held_desk(&state);
    let _holder = Holder::of(3000);
    let send = |desk: &mut Desk, n: usize| {
        let message = json!({ "to": format!("tab-{n}"), "message": format!("gone-{n}") });
        desk.call("msg.send", message).unwrap();
    };
    send(&mut desk, 0);
    let why = desk.becomes("gone-0", "failed");
    assert_eq!(why, "its conversation was not resumed");
    // Its plain shell got nothing.
    assert_eq!(desk.typed(0), "");
    send(&mut desk, 1);
    let why = desk.becomes("gone-1", "failed");
    assert_eq!(why, "its shell did not start");
    send(&mut desk, 2);
    desk.call("tab.close", json!({ "target": "tab-2" }))
        .unwrap();
    let why = desk.becomes("gone-2", "failed");
    assert_eq!(why, "the tab was closed");
}

#[test]
fn a_text_for_a_tab_that_is_starting_waits_too() {
    let mut desk = held_desk(&one_workspace(4, 0));
    desk.press("session-0");
    desk.wait("the resume line", |d| d.typed(0) == Desk::resumed(0));
    desk.draw_for(A_WHILE);
    let send = json!({ "target": "tab-0", "text": "patient" });
    assert_eq!(desk.call("tab.send", send).unwrap()["starting"], true);
    desk.draw_for(A_WHILE);
    assert_eq!(desk.typed(0), Desk::resumed(0));
    desk.let_go();
    desk.wait("the text", |d| d.sent(0) == "patient");
}

#[test]
fn a_message_to_all_starts_no_tab() {
    let mut desk = held_desk(&one_workspace(4, 0));
    let all = json!({ "to": "@all", "message": "to all" });
    let answer = desk.call("msg.send", all).unwrap();
    assert_eq!(answer["not_started"], 3);
    assert_eq!(answer["deliveries"][0]["status"], "delivered", "{answer}");
    desk.only([3]);
}

#[test]
fn the_command_line_says_that_the_tab_was_started() {
    let mut desk = held_desk(&one_workspace(4, 0));
    let (said, _) = cli(&mut desk, &["tab", "send", "tab-0", "hello"]);
    let text = "Started tab 'tab-0'. The text is sent when Claude is ready.";
    assert_eq!(said, text);
    let (said, _) = cli(&mut desk, &["msg", "send", "tab-1", "hello"]);
    let text = "Started tab 'tab-1'. The message is delivered when Claude is ready.";
    assert_eq!(said, text);
    desk.only([0, 1, 3]);
}

#[test]
fn keys_without_enter_wait_too_and_keep_their_place() {
    let mut desk = held_desk(&one_workspace(4, 0));
    for (text, enter) in [("abc", false), ("", true)] {
        let send = json!({ "target": "tab-0", "text": text, "enter": enter });
        assert_eq!(desk.call("tab.send", send).unwrap()["starting"], true);
    }
    desk.let_go();
    desk.wait("the text", |d| d.sent(0) == "abc");
    assert_eq!(desk.typed(0), Desk::resumed(0));
}

#[test]
fn a_text_does_not_go_into_what_is_left_when_claude_has_ended() {
    let mut desk = held_desk(&one_workspace(4, 0));
    for text in ["exit", "too-late"] {
        let send = json!({ "target": "tab-0", "text": text });
        desk.call("tab.send", send).unwrap();
    }
    desk.let_go();
    desk.becomes("too-late", "failed");
    desk.draw_for(A_WHILE);
    assert_eq!(desk.sent(0), "exit");
    // The shell runs on.
    assert_eq!(desk.typed(0), Desk::resumed(0));
    assert_eq!(desk.sessions(), 2);
}

/// A Claude that shuts down shows its box for a moment, and what is typed then
/// goes to the shell (#258).
#[test]
fn a_text_does_not_go_to_a_claude_that_shuts_down() {
    let mut desk = held_desk(&one_workspace(4, 0));
    std::fs::write(desk.dir.join("lingers"), "").unwrap();
    for text in ["exit", "down-1\ndown-2", "down-3"] {
        let send = json!({ "target": "tab-0", "text": text });
        desk.call("tab.send", send).unwrap();
    }
    desk.let_go();
    desk.becomes("down-1\ndown-2", "failed");
    desk.becomes("down-3", "failed");
    desk.draw_for(A_WHILE * 2);
    assert_eq!(desk.sent(0), "exit");
    assert_eq!(desk.typed(0), Desk::resumed(0));
}

/// It worked already before the text that ends it: that is no sign of life.
#[test]
fn a_claude_that_was_at_work_before_the_text_is_not_taken_for_alive() {
    let mut desk = asking_desk();
    for flag in ["lingers", "works"] {
        std::fs::write(desk.dir.join(flag), "").unwrap();
    }
    for text in ["exit", "down-4\ndown-5"] {
        let send = json!({ "target": "tab-0", "text": text });
        desk.call("tab.send", send).unwrap();
    }
    desk.let_go();
    desk.wait_for_question(0);
    desk.draw_for(A_WHILE);
    desk.keys(0, "y");
    desk.becomes("down-4\ndown-5", "failed");
    desk.draw_for(A_WHILE);
    assert_eq!(desk.sent(0), "ANSWER 'y'\nexit");
    assert_eq!(desk.typed(0), Desk::resumed(0));
}

/// The box is not in view then, and Claude is there all the same.
#[test]
fn a_text_reaches_a_claude_whose_view_the_user_has_scrolled() {
    rusterm::start_on_show::set_text_wait(Duration::from_secs(10));
    let mut desk = held_desk(&one_workspace(4, 0));
    std::fs::write(desk.dir.join("inline"), "").unwrap();
    for text in ["view-1", "view-2"] {
        let send = json!({ "target": "tab-0", "text": text });
        desk.call("tab.send", send).unwrap();
    }
    desk.let_go();
    desk.wait("the first text", |d| d.sent(0) == "view-1");
    let number = desk.number(0);
    let direct = DaemonClient::connect(&desk.daemon.direct).unwrap();
    direct.scroll(number, 50).unwrap();
    assert!(direct.snapshot(number).unwrap().scroll_offset > 0);
    desk.wait("both texts", |d| d.sent(0) == "view-1\nview-2");
}

/// Its shell runs on for as long as the close can be undone.
#[test]
fn a_text_does_not_go_into_a_tab_that_was_closed_while_it_waited() {
    let mut desk = held_desk(&one_workspace(4, 0));
    for text in ["shut-1", "shut-2", "shut-3"] {
        let send = json!({ "target": "tab-0", "text": text });
        desk.call("tab.send", send).unwrap();
    }
    desk.let_go();
    desk.wait("the first text", |d| d.sent(0) == "shut-1");
    desk.draw_for(Duration::from_millis(600));
    desk.call("tab.close", json!({ "target": "tab-0" }))
        .unwrap();
    for text in ["shut-2", "shut-3"] {
        assert_eq!(desk.becomes(text, "failed"), "the tab was closed");
    }
    desk.draw_for(A_WHILE * 3);
    assert_eq!(desk.sent(0), "shut-1");
    assert_eq!(desk.typed(0), Desk::resumed(0));
}

#[test]
fn a_slow_claude_gets_each_text_once() {
    let mut desk = held_desk(&one_workspace(4, 0));
    std::fs::write(desk.dir.join("slow"), "").unwrap();
    for text in ["slow-1", "slow-2", "slow-3"] {
        let send = json!({ "target": "tab-0", "text": text });
        desk.call("tab.send", send).unwrap();
    }
    desk.let_go();
    desk.wait("the texts", |d| d.sent(0).ends_with("slow-3"));
    desk.draw_for(A_WHILE);
    assert_eq!(desk.sent(0), "slow-1\nslow-2\nslow-3");
    assert_eq!(desk.typed(0), Desk::resumed(0));
}

/// The Claude that starts next asks whether the folder is trusted.
fn asking_desk() -> Desk {
    let desk = held_desk(&one_workspace(4, 0));
    std::fs::write(desk.dir.join("asks"), "").unwrap();
    desk
}

#[test]
fn a_text_does_not_go_into_the_shell_when_the_user_says_no_to_claude() {
    let mut desk = asking_desk();
    let message = json!({ "to": "tab-0", "message": "after-no" });
    desk.call("msg.send", message).unwrap();
    desk.let_go();
    desk.wait_for_question(0);
    desk.keys(0, "n");
    let why = desk.becomes("after-no", "failed");
    assert_eq!(why, "the program has ended, or the tab was closed");
    desk.draw_for(A_WHILE);
    assert_eq!(desk.sent(0), "ANSWER 'n'");
    assert_eq!(desk.typed(0), Desk::resumed(0));
}

#[test]
fn a_text_waits_for_the_answer_of_the_user_and_arrives_once() {
    let mut desk = asking_desk();
    let message = json!({ "to": "tab-0", "message": "after-yes", "from_label": "me" });
    desk.call("msg.send", message).unwrap();
    desk.let_go();
    desk.wait_for_question(0);
    desk.draw_for(A_WHILE);
    assert_eq!(desk.sent(0), "");
    desk.keys(0, "y");
    desk.becomes("after-yes", "delivered");
    desk.draw_for(A_WHILE);
    assert_eq!(desk.sent(0), "ANSWER 'y'\n[Message from me] after-yes");
}

#[test]
fn held_keys_do_not_answer_a_question() {
    let mut desk = asking_desk();
    for (text, enter) in [("", true), ("abc", false), ("", true)] {
        let send = json!({ "target": "tab-0", "text": text, "enter": enter });
        assert_eq!(desk.call("tab.send", send).unwrap()["starting"], true);
    }
    desk.let_go();
    desk.wait_for_question(0);
    desk.draw_for(A_WHILE);
    assert_eq!(desk.sent(0), "");
    desk.keys(0, "y");
    desk.wait("the keys", |d| d.sent(0) == "ANSWER 'y'\nabc");
}

#[test]
fn a_text_starts_a_tab_of_a_profile_that_is_not_in_view() {
    let second = vec![claude(1), claude(2)];
    let state = two_profiles(vec![claude(0)], 1, second);
    let mut desk = Desk::new(&state).with_input_box();
    desk.start_window();
    desk.only([0]);
    let send = json!({ "target": tab_id(1), "text": "far" });
    assert_eq!(desk.call("tab.send", send).unwrap()["starting"], true);
    desk.wait("the text", |d| d.sent(1) == "far");
    desk.only([0, 1]);
    assert_eq!(desk.name("session-0"), "tab-0");
}

#[test]
fn a_text_waits_for_a_tab_that_was_reopened() {
    let mut desk = held_desk(&one_workspace(4, 0));
    desk.call("tab.close", json!({ "target": "tab-0" }))
        .unwrap();
    desk.call("tab.reopen", json!({})).unwrap();
    let send = json!({ "target": tab_id(0), "text": "again" });
    assert_eq!(desk.call("tab.send", send).unwrap()["starting"], true);
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
    desk.let_go();
    desk.wait("the text", |d| d.sent(0) == "again");
}

#[test]
fn a_text_waits_for_a_shell_that_an_earlier_window_left() {
    let mut state = one_workspace(4, 0);
    state["workspaces"][0]["tabs"][0]["resume_pending"] = json!(true);
    let mut desk = Desk::new(&state).with_input_box().hold();
    left_shell(&desk, 0);
    desk.start_window();
    let send = json!({ "target": "tab-0", "text": "left" });
    assert_eq!(desk.call("tab.send", send).unwrap()["starting"], true);
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
    desk.let_go();
    desk.wait("the text", |d| d.sent(0) == "left");
}

/// A shell that an earlier window left, and that marks no prompt: nothing is
/// typed into it, and there is no notice (#258).
#[test]
fn a_refusal_for_a_shell_without_a_prompt_says_what_to_do_and_ends() {
    const WHAT_TO_DO: &str = "run claude --resume in the tab and wait until it is ready";
    rusterm::start_on_show::set_text_wait(Duration::from_secs(20));
    let mut state = one_workspace(4, 0);
    for n in [0, 1] {
        state["workspaces"][0]["tabs"][n]["resume_pending"] = json!(true);
    }
    let mut desk = Desk::new(&state).with_input_box();
    std::fs::write(desk.dir.join("unmarked"), "").unwrap();
    left_shell(&desk, 0);
    left_shell(&desk, 1);
    desk.wait_for_shells([0, 1]);
    // Another window knows nothing of the first refusal, and finds it again.
    for text in ["unmarked-1", "unmarked-2"] {
        desk.start_window();
        let send = json!({ "target": tab_id(0), "text": text });
        assert_eq!(desk.call("tab.send", send).unwrap()["starting"], true);
        let why = desk.becomes(text, "failed");
        assert!(why.contains(WHAT_TO_DO), "{why}");
        let send = json!({ "target": tab_id(0), "text": "later" });
        let error = desk.call("tab.send", send).unwrap_err();
        assert!(error.contains(WHAT_TO_DO), "{error}");
        if text == "unmarked-1" {
            desk.quit();
        }
    }
    assert_eq!(desk.typed(0), "");
    // It ends when a Claude runs in the tab.
    desk.keys(0, "claude\r");
    desk.wait("Claude", |d| d.ready(0));
    desk.draw_for(A_WHILE);
    let send = json!({ "target": tab_id(0), "text": "now" });
    let answer = desk.call("tab.send", send).unwrap();
    assert_eq!(answer["sent"], true, "{answer}");
    assert_eq!(desk.sent(0), "now");
    // Or when the user uses the tab as a plain shell.
    let send = json!({ "target": tab_id(1), "text": "s" });
    let error = desk.call("tab.send", send.clone()).unwrap_err();
    assert!(error.contains(WHAT_TO_DO), "{error}");
    desk.press("session-1");
    desk.window().draw();
    let runtime = desk.window().runtime_mut();
    runtime.dispatch(Event::Text("l".into())).unwrap();
    desk.draw_for(A_WHILE);
    desk.call("tab.send", send).unwrap();
    desk.wait("the text", |d| d.typed(1) == "ls\n");
}

const NOT_REPORTED: &str = "Claude has not reported in this tab; look at it first";

#[test]
fn a_text_that_comes_after_the_time_is_refused_until_claude_reports() {
    rusterm::start_on_show::set_text_wait(Duration::from_secs(3));
    let mut desk = held_desk(&one_workspace(4, 0));
    let send = |text: &str| json!({ "target": "tab-0", "text": text });
    desk.call("tab.send", send("in-time")).unwrap();
    desk.becomes("in-time", "failed");
    // A sender that hears of it tries again.
    let error = desk.call("tab.send", send("again-1")).unwrap_err();
    assert!(error.contains(NOT_REPORTED), "{error}");
    let keys = json!({ "target": "tab-0", "text": "", "enter": true });
    let error = desk.call("tab.send", keys).unwrap_err();
    assert!(error.contains(NOT_REPORTED), "{error}");
    let message = json!({ "to": "tab-0", "message": "again-2" });
    let answer = desk.call("msg.send", message).unwrap();
    assert_eq!(answer["deliveries"][0]["status"], "failed", "{answer}");
    assert_eq!(answer["deliveries"][0]["reason"], NOT_REPORTED);
    desk.draw_for(A_WHILE);
    assert_eq!(desk.typed(0), Desk::resumed(0));
    desk.let_go();
    desk.wait("Claude", |d| d.ready(0));
    desk.draw_for(A_WHILE);
    let answer = desk.call("tab.send", send("now")).unwrap();
    assert_eq!(answer["sent"], true, "{answer}");
    assert_eq!(desk.sent(0), "now");
}

#[test]
fn a_text_is_refused_while_the_notice_says_that_nothing_was_resumed() {
    let mut state = one_workspace(4, 0);
    for n in [0, 1] {
        state["workspaces"][0]["tabs"][n]["claude_session_id"] = json!(conversation(3100 + n));
    }
    let mut desk = held_desk(&state);
    let _holders = [Holder::of(3100), Holder::of(3101)];
    let send = |n: usize, text: &str| json!({ "target": tab_id(n), "text": text });
    for n in [0, 1] {
        desk.press(&format!("session-{n}"));
        desk.wait("the notice", |d| d.has("resume-notice"));
        let error = desk.call("tab.send", send(n, "no")).unwrap_err();
        assert!(
            error.contains("its conversation was not resumed"),
            "{error}"
        );
        assert_eq!(desk.typed(n), "");
    }
    // The user says that it is a plain shell now.
    desk.press("resume-notice-dismiss");
    desk.call("tab.send", send(1, "make")).unwrap();
    desk.wait("the text", |d| d.typed(1) == "make\n");
    // Or uses it as one.
    desk.press("session-0");
    desk.window().draw();
    let runtime = desk.window().runtime_mut();
    runtime.dispatch(Event::Text("ls".into())).unwrap();
    desk.key(Key::Enter);
    desk.wait("the keys", |d| d.typed(0) == "ls\n");
    desk.draw_for(A_WHILE);
    // The stand-in reads one line only.
    let answer = desk.call("tab.send", send(0, "make")).unwrap();
    assert_eq!(answer["sent"], true, "{answer}");
}

#[test]
fn a_text_waits_for_a_claude_that_was_resumed_in_the_notice() {
    let mut state = one_workspace(4, 0);
    state["workspaces"][0]["tabs"][0]["claude_session_id"] = json!(conversation(3200));
    let mut desk = held_desk(&state);
    let holder = Holder::of(3200);
    desk.press("session-0");
    desk.wait("the notice", |d| d.has("resume-notice"));
    drop(holder);
    // The button needs to know that the prompt is empty.
    desk.draw_for(A_WHILE * 2);
    desk.press("resume-check");
    desk.wait("the button", |d| d.has("resume-now"));
    desk.draw_for(A_WHILE);
    desk.press("resume-now");
    let send = json!({ "target": tab_id(0), "text": "pressed" });
    assert_eq!(
        desk.call("tab.send", send.clone()).unwrap()["starting"],
        true
    );
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(3200));
    assert_eq!(desk.call("tab.send", send).unwrap()["starting"], true);
    desk.let_go();
    desk.wait("both texts", |d| d.sent(0) == "pressed\npressed");
    assert_eq!(desk.typed(0), Desk::resumed(3200));
}

#[test]
fn a_text_waits_for_a_claude_that_an_earlier_window_has_asked_for() {
    let mut desk = held_desk(&one_workspace(4, 0));
    desk.press("session-0");
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
    let lost = json!({ "target": tab_id(0), "text": "lost" });
    assert_eq!(desk.call("tab.send", lost).unwrap()["starting"], true);
    // What was held goes with the window.
    desk.quit();
    desk.start_window();
    desk.draw_for(A_WHILE);
    let send = json!({ "target": tab_id(0), "text": "next" });
    assert_eq!(desk.call("tab.send", send).unwrap()["starting"], true);
    desk.draw_for(A_WHILE);
    assert_eq!(desk.typed(0), Desk::resumed(0));
    desk.let_go();
    desk.wait("the text", |d| d.sent(0) == "next");
    desk.draw_for(A_WHILE);
    assert_eq!(desk.sent(0), "next");
    assert_eq!(desk.typed(0), Desk::resumed(0));
}

#[test]
fn only_so_many_texts_wait_for_a_tab() {
    let mut desk = held_desk(&one_workspace(4, 0));
    let send = |n: usize| json!({ "target": "tab-0", "text": format!("many-{n}") });
    for n in 0..50 {
        desk.call("tab.send", send(n)).unwrap();
    }
    let error = desk.call("tab.send", send(50)).unwrap_err();
    assert!(error.contains("50 texts wait for this tab"), "{error}");
    let message = json!({ "to": "tab-0", "message": "many-51" });
    let answer = desk.call("msg.send", message).unwrap();
    assert_eq!(answer["deliveries"][0]["status"], "failed", "{answer}");
}

#[test]
fn the_history_of_a_tab_has_a_message_that_waits() {
    let mut desk = held_desk(&one_workspace(4, 0));
    let message = json!({ "to": "tab-0", "message": "history-2" });
    desk.call("msg.send", message).unwrap();
    let mut of = |n: usize| {
        let of = json!({ "session_id": tab_id(n) });
        let all = desk.call("msg.history", of).unwrap()["messages"].clone();
        let all = all.as_array().unwrap().clone();
        all.iter().any(|m| m["message"] == "history-2")
    };
    assert!(of(0));
    assert!(!of(1));
    // The number came after the message.
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
    let number = desk.number(0);
    let of = json!({ "session_id": number });
    let all = desk.call("msg.history", of).unwrap();
    // The history is that of the whole test program.
    let mut all = all["messages"].as_array().unwrap().iter();
    assert!(all.any(|m| m["message"] == "history-2"));
}

// ----- texts for a tab that a control command starts --------------------------------

/// A text for a tab that is not started goes one way: held for a saved Claude
/// tab, and typed into the new shell of a plain tab.
#[test]
fn a_claude_tab_holds_its_text_and_a_plain_tab_gets_it_in_its_shell() {
    let mut state = one_workspace(4, 0);
    let plain = &mut state["workspaces"][0]["tabs"][1];
    plain.as_object_mut().unwrap().remove("claude_session_id");
    let mut desk = held_desk(&state);
    let held = json!({ "target": "tab-0", "text": "for claude" });
    assert_eq!(desk.call("tab.send", held).unwrap()["starting"], true);
    let typed = json!({ "target": tab_id(1), "text": "for the shell" });
    let answer = desk.call("tab.send", typed).unwrap();
    assert_eq!(answer["starting"], Value::Null, "{answer}");
    desk.wait("the line", |d| d.typed(1) == "for the shell\n");
    desk.let_go();
    desk.wait("the text", |d| d.sent(0) == "for claude");
    desk.draw_for(A_WHILE);
    assert_eq!(desk.typed(0), Desk::resumed(0));
    assert_eq!(desk.typed(1), "for the shell\n");
    assert_eq!(desk.sent(0), "for claude");
    assert_eq!(desk.sent(1), "");
    // Neither failed. The history is the one of every test here.
    let history = desk.history();
    let of = |(text, ..): &(String, String, String)| text.starts_with("for ");
    assert!(!history.iter().any(of), "{history:?}");
}

/// The answer to a held text does not wait for `rustermd`.
#[test]
fn a_held_text_is_answered_while_the_shell_is_not_there() {
    let mut desk = held_desk(&one_workspace(4, 0));
    desk.daemon
        .hold(&["spawn_session"], Duration::from_secs(600));
    let send = json!({ "target": "tab-0", "text": "early" });
    let answer = desk.call("tab.send", send).unwrap();
    assert_eq!(answer["starting"], true, "{answer}");
    assert_eq!(answer["session_id"], Value::Null);
    assert_eq!(desk.started(), [3]);
    desk.daemon.release();
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
    desk.let_go();
    desk.wait("the text", |d| d.sent(0) == "early");
}

#[test]
fn a_text_for_a_tab_that_reuse_has_started_waits_for_claude() {
    let (state, folders) = folders("reuse-text", 4);
    let mut desk = held_desk(&state);
    desk.daemon
        .hold(&["spawn_session"], Duration::from_secs(600));
    let open = json!({ "cwd": folders[0], "reuse_existing": true, "focus": false });
    assert_eq!(desk.call("tab.open", open).unwrap()["reused"], true);
    let send = json!({ "target": "tab-0", "text": "reused" });
    assert_eq!(desk.call("tab.send", send).unwrap()["starting"], true);
    desk.daemon.release();
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
    desk.let_go();
    desk.wait("the text", |d| d.sent(0) == "reused");
    assert_eq!(desk.typed(0), Desk::resumed(0));
}

type Answer = mpsc::Receiver<Result<Value, String>>;

/// Closes the saved tab 0, and asks for it again while `rustermd` makes no
/// shell. A message to it is held from then on; its answer comes with that of
/// the reopen, which is still to come.
fn reopening_with_a_message(desk: &mut Desk, text: &str) -> Answer {
    desk.call("tab.close", json!({ "target": "tab-0" }))
        .unwrap();
    desk.daemon
        .hold(&["spawn_session"], Duration::from_secs(600));
    let (send, reopened) = mpsc::channel();
    let control = desk.control.clone();
    std::thread::spawn(move || {
        let answer = rusterm::control::send_request(&control, "tab.reopen", json!({}));
        let _ = send.send(answer.map_err(|error| error.to_string()));
    });
    // Before the window has the reopen, there is no tab with this id.
    let message = json!({ "to": tab_id(0), "message": text, "from_label": "me" });
    let deadline = Instant::now() + PATIENCE;
    loop {
        match desk.call("msg.send", message.clone()) {
            Ok(answer) => {
                assert_eq!(answer["deliveries"][0]["status"], "starting", "{answer}");
                return reopened;
            }
            Err(error) => assert!(Instant::now() < deadline, "{error}"),
        }
    }
}

fn answered(desk: &mut Desk, answer: &Answer) -> Result<Value, String> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        desk.window().take_wake(Duration::from_millis(5));
        if let Ok(answer) = answer.try_recv() {
            return answer;
        }
        assert!(Instant::now() < deadline, "no answer");
    }
}

#[test]
fn a_text_waits_while_reopen_waits_for_the_shell_of_the_tab() {
    let mut desk = held_desk(&one_workspace(4, 0));
    let reopened = reopening_with_a_message(&mut desk, "first");
    let send = json!({ "target": tab_id(0), "text": "second" });
    assert_eq!(desk.call("tab.send", send).unwrap()["starting"], true);
    desk.daemon.release();
    answered(&mut desk, &reopened).unwrap();
    desk.wait("the resume", |d| d.typed(0) == Desk::resumed(0));
    desk.let_go();
    desk.wait("both texts", |d| {
        d.sent(0) == "[Message from me] first\nsecond"
    });
    assert_eq!(desk.typed(0), Desk::resumed(0));
}

#[test]
fn a_text_is_dropped_when_the_reopen_that_it_waits_for_fails() {
    let mut desk = held_desk(&one_workspace(4, 0));
    // It is asked more than once before the window gives up.
    for _ in 0..8 {
        desk.daemon.cut("spawn_session", Cut::Before);
    }
    let reopened = reopening_with_a_message(&mut desk, "lost");
    desk.daemon.release();
    answered(&mut desk, &reopened).unwrap_err();
    assert_eq!(desk.becomes("lost", "failed"), "the tab was closed");
}

#[test]
fn the_quit_question_counts_a_tab_that_starts_and_a_shell_on_the_way() {
    let mut desk = held_desk(&one_workspace(4, 0));
    desk.daemon
        .hold(&["spawn_session"], Duration::from_secs(600));
    let send = json!({ "target": "tab-0", "text": "waits" });
    assert_eq!(desk.call("tab.send", send).unwrap()["starting"], true);
    let control = desk.control.clone();
    std::thread::spawn(move || {
        let open = json!({ "cwd": home() });
        let _ = rusterm::control::send_request(&control, "tab.open", open);
    });
    // One that runs, one that starts and one that is asked for.
    let deadline = Instant::now() + PATIENCE;
    loop {
        let window = desk.window();
        window.take_wake(Duration::from_millis(20));
        assert!(!window.runtime_mut().request_close().expect("close"));
        window.draw();
        let said = desk.name("quit-dialog-summary");
        let window = desk.window();
        window.runtime_mut().dispatch(Event::Cancel).unwrap();
        window.draw();
        if said.contains("3 個執行中") {
            break;
        }
        assert!(Instant::now() < deadline, "{said}");
    }
    desk.daemon.release();
}

/// Run by the test below, which reads its log.
#[test]
#[ignore = "run by the test of the log"]
fn a_window_ends_during_a_reopen() {
    if std::env::var_os(ALONE).is_none() {
        return;
    }
    let mut desk = held_desk(&one_workspace(4, 0));
    let _reopened = reopening_with_a_message(&mut desk, "secret");
    let kept = tabs(&desk.quit());
    let ids: Vec<_> = kept.iter().map(|tab| tab["tab_id"].clone()).collect();
    assert!(ids.contains(&json!(tab_id(0))), "{ids:?}");
    assert_eq!(desk.typed(0), "");
    desk.daemon.release();
}

#[test]
fn a_window_that_ends_during_a_reopen_logs_the_text_that_waited() {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_window_ends_during_a_reopen"])
        .args(["--ignored", "--nocapture"])
        .env(ALONE, "1")
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{log}");
    assert!(!log.contains("secret"), "{log}");
    let lost = format!(
        "a text for the tab {} was not sent: the window has ended",
        tab_id(0)
    );
    assert_eq!(log.matches(&lost).count(), 1, "{log}");
}
