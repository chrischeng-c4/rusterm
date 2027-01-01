//! The guard of docs/rename.md 4.6, at each place that types `--resume`, and
//! the waiting id. Every folder and process is made up.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use weave_desktop::testing::Harness;
use weave_desktop::{Setup, WeaveApp};
use weave_reactive::signal;

use super::test::{set_places, Fake};
use super::*;
use crate::claude_session::ClaudeSessionInfo;
use crate::daemon::{DaemonStatus, SessionInfo};
use crate::home::Alone;
use crate::resume_notice::Kind;
use crate::sessions::Sessions;
use crate::start_claude::Click;
use crate::store::Saved;
use crate::{
    reopen_closed_tab_now, view_of, Clipboard, ClosedTab, Launch, Program, Rusterm, Session,
    Shared, Status, Workspace,
};

/// A home folder of its own, with made-up processes.
pub(crate) struct Home {
    pub root: PathBuf,
    pub processes: Arc<Fake>,
}

impl Drop for Home {
    fn drop(&mut self) {
        set_places(None);
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub(crate) const PROFILE: &str = "0123456789abcdef0123456789abcdef";

impl Home {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("hg-guard-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".claude/sessions")).unwrap();
        fs::create_dir_all(root.join(".claude/projects/-p")).unwrap();
        let home = Self {
            root,
            processes: Arc::default(),
        };
        set_places(Some(home.places()));
        home
    }

    pub(crate) fn places(&self) -> Places {
        Places {
            sessions: Some(self.root.join(".claude/sessions")),
            home: Some(self.root.clone()),
            processes: self.processes.clone(),
        }
    }

    fn guard(&self) -> Guard {
        Guard::of(&self.places(), "default")
    }

    pub(crate) fn config(&self, folder: &str) -> PathBuf {
        match folder {
            "default" => self.root.join(".claude"),
            name => self.root.join(format!("{name}/profiles/{PROFILE}/claude")),
        }
    }

    /// The transcript of `id` in `folder`, written two minutes ago.
    pub(crate) fn write(&self, folder: &str, id: &str, lines: &[String]) -> PathBuf {
        let dir = self.config(folder).join("projects/-p");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.jsonl"));
        fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
        age(&path, 120);
        path
    }

    pub(crate) fn said(&self, id: &str) -> PathBuf {
        self.write("default", id, &[said("user")])
    }

    pub(crate) fn moved(&self, from: &str, to: &str) {
        self.write("default", from, &[said("user"), moved(from, to)]);
    }

    /// A living process with a session file.
    pub(crate) fn process(
        &self,
        folder: &str,
        pid: u32,
        body: &str,
        args: &[&str],
        cwd: Option<&str>,
    ) {
        let dir = self.config(folder).join("sessions");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{pid}.json")), body).unwrap();
        self.running(pid, args, cwd);
    }

    /// A living process without a session file.
    pub(crate) fn running(&self, pid: u32, args: &[&str], cwd: Option<&str>) {
        let args = args.iter().map(|a| (*a).to_owned()).collect();
        let entry = (args, cwd.map(PathBuf::from));
        self.processes.0.lock().unwrap().insert(pid, entry);
    }

    /// A conversation that a living terminal has.
    pub(crate) fn held(&self, id: &str) {
        self.said(id);
        let body = format!(r#"{{"sessionId":"{id}"}}"#);
        self.process("default", 9001, &body, &["claude"], Some("/p"));
    }

    /// A conversation of which nothing can be told: a broken record.
    pub(crate) fn unknown(&self, id: &str) {
        let broken = r#"{"type":"continued-in"}"#.to_owned();
        self.write("default", id, &[said("user"), broken]);
    }
}

pub(crate) fn said(who: &str) -> String {
    format!(r#"{{"type":"{who}","message":{{"content":"hi"}}}}"#)
}

pub(crate) fn moved(from: &str, to: &str) -> String {
    format!(r#"{{"type":"continued-in","sessionId":"{from}","continuedInSessionId":"{to}"}}"#)
}

pub(crate) fn age(path: &Path, seconds: u64) {
    stamp(path, SystemTime::now() - Duration::from_secs(seconds));
}

fn stamp(path: &Path, time: SystemTime) {
    let file = fs::OpenOptions::new().append(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

fn append(path: &Path, line: &str) {
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(file, "{line}").unwrap();
}

fn end(answer: Answer) -> String {
    match answer {
        Answer::Free(free) => free.end,
        other => panic!("not free: {other:?}"),
    }
}

// The guard.

#[test]
fn a_conversation_that_nothing_has_is_free() {
    let home = Home::new();
    home.said("x");
    assert_eq!(end(home.guard().ask("x")), "x");
    // One with no transcript is as today: Claude says what it thinks of it.
    assert_eq!(end(home.guard().ask("never-said")), "never-said");
}

#[test]
fn x_is_saved_and_its_job_is_alive() {
    let home = Home::new();
    home.moved("x", "y");
    home.said("y");
    let job = r#"{"sessionId":"y","kind":"bg","jobId":"j1"}"#;
    home.process("default", 9001, job, &["claude"], Some("/p"));
    assert_eq!(home.guard().ask("x"), Answer::Held);
}

#[test]
fn y_is_saved_and_the_terminal_of_x_is_alive() {
    let home = Home::new();
    home.moved("x", "y");
    home.said("y");
    home.process(
        "default",
        9001,
        r#"{"sessionId":"x"}"#,
        &["claude"],
        Some("/p"),
    );
    assert_eq!(home.guard().ask("y"), Answer::Held);
}

#[test]
fn a_job_that_was_started_from_the_chain_holds_it() {
    let home = Home::new();
    home.said("x");
    home.said("other");
    let job = r#"{"sessionId":"other","kind":"bg","jobId":"j1"}"#;
    let args = ["claude", "--resume", "x"];
    home.process("default", 9001, job, &args, Some("/q"));
    assert_eq!(home.guard().ask("x"), Answer::Held);
}

#[test]
fn a_surviving_child_of_an_old_shell_holds_its_conversation() {
    let home = Home::new();
    home.said("x");
    // It has no session file yet, or writes none.
    home.running(9001, &["claude", "--resume", "x"], Some("/p"));
    assert_eq!(home.guard().ask("x"), Answer::Held);
}

#[test]
fn a_session_file_of_a_process_that_is_gone_holds_nothing() {
    let home = Home::new();
    home.said("x");
    let dir = home.config("default").join("sessions");
    fs::write(dir.join("9001.json"), r#"{"sessionId":"x"}"#).unwrap();
    fs::write(dir.join("9002.json"), "half").unwrap();
    assert_eq!(end(home.guard().ask("x")), "x");
    home.running(9002, &["claude"], Some("/p"));
    assert_eq!(home.guard().ask("x"), Answer::Unknown);
}

#[test]
fn more_than_eight_moves_and_a_broken_record_are_unknown() {
    let home = Home::new();
    for n in 0..10 {
        home.moved(&format!("m{n}"), &format!("m{}", n + 1));
    }
    home.said("m10");
    assert_eq!(home.guard().ask("m0"), Answer::Unknown);
    home.unknown("x");
    assert_eq!(home.guard().ask("x"), Answer::Unknown);
    home.moved("y", "lost");
    assert_eq!(home.guard().ask("y"), Answer::Unknown);
}

#[test]
fn a_transcript_whose_end_says_nothing_is_unknown() {
    let home = Home::new();
    let noise = format!(r#"{{"type":"mode","note":"{}"}}"#, "n".repeat(1 << 20));
    let lines: Vec<String> = std::iter::once(said("user"))
        .chain(std::iter::repeat_n(noise, 5))
        .collect();
    home.write("default", "x", &lines);
    assert_eq!(home.guard().ask("x"), Answer::Unknown);
}

#[test]
fn an_empty_process_table_and_an_unreadable_file_are_never_free() {
    struct None_;
    impl Processes for None_ {
        fn table(&self) -> Vec<(u32, u32)> {
            Vec::new()
        }
        fn args(&self, _: u32) -> Vec<String> {
            Vec::new()
        }
        fn cwd(&self, _: u32) -> Option<PathBuf> {
            None
        }
        fn start(&self, _: u32) -> Option<i64> {
            None
        }
    }
    let home = Home::new();
    let path = home.said("x");
    let folders = vec![home.config("default")];
    assert_eq!(
        Guard::new(folders, Arc::new(None_)).ask("x"),
        Answer::Unknown
    );
    let none = fs::Permissions::from_mode(0o000);
    let all = fs::Permissions::from_mode(0o755);
    for locked in [
        path,
        home.config("default").join("projects"),
        home.config("default").join("projects/-p"),
        home.config("default").join("sessions"),
    ] {
        fs::set_permissions(&locked, none.clone()).unwrap();
        let answer = home.guard().ask("x");
        fs::set_permissions(&locked, all.clone()).unwrap();
        assert_eq!(answer, Answer::Unknown, "{}", locked.display());
    }
}

#[test]
fn a_chain_across_the_old_and_the_new_folder_is_joined() {
    let home = Home::new();
    home.write(".hangar", "x", &[said("user"), moved("x", "y")]);
    home.write(".rusterm", "y", &[said("user"), moved("y", "z")]);
    home.write(".hangar", "z", &[said("user")]);
    let mut guard = Guard::of(&home.places(), PROFILE);
    assert_eq!(end(guard.ask("x")), "z");
}

#[test]
fn a_copy_that_was_left_behind_is_no_second_end() {
    let home = Home::new();
    // The copy was made before the job moved on in the old folder.
    home.write(".rusterm", "x", &[said("user")]);
    home.write(".hangar", "x", &[said("user"), moved("x", "y")]);
    home.write(".hangar", "y", &[said("user")]);
    let mut guard = Guard::of(&home.places(), PROFILE);
    assert_eq!(end(guard.ask("x")), "y");
}

#[test]
fn two_ends_are_unknown() {
    let home = Home::new();
    home.write(".hangar", "x", &[said("user"), moved("x", "y")]);
    home.write(".rusterm", "x", &[said("user"), moved("x", "z")]);
    home.write(".hangar", "y", &[said("user")]);
    home.write(".rusterm", "z", &[said("user")]);
    let mut guard = Guard::of(&home.places(), PROFILE);
    assert_eq!(guard.ask("x"), Answer::Unknown);
}

#[test]
fn a_profile_whose_job_is_in_the_old_folder_is_held() {
    let home = Home::new();
    home.write(".rusterm", "x", &[said("user")]);
    home.write(".hangar", "x", &[said("user")]);
    let job = r#"{"sessionId":"x","kind":"bg","jobId":"j1"}"#;
    home.process(".hangar", 9001, job, &["claude"], Some("/p"));
    let mut guard = Guard::of(&home.places(), PROFILE);
    assert_eq!(guard.ask("x"), Answer::Held);
}

#[test]
fn what_the_old_folder_has_more_of_is_brought_before_the_resume() {
    let home = Home::new();
    home.write(".rusterm", "x", &[said("user")]);
    home.write(".hangar", "x", &[said("user"), said("assistant")]);
    home.write(".hangar", "only-old", &[said("user")]);
    let into = home.config(".rusterm");
    let mut guard = Guard::of(&home.places(), PROFILE);
    for id in ["x", "only-old"] {
        let Answer::Free(free) = guard.ask(id) else {
            panic!("{id} is not free");
        };
        guard.bring(&into, &free.chain).unwrap();
        let name = format!("projects/-p/{id}.jsonl");
        assert_eq!(
            fs::read(into.join(&name)).unwrap(),
            fs::read(home.config(".hangar").join(&name)).unwrap()
        );
    }
}

/// An unsure Claude: its transcript says it moved to a session that is not
/// there.
fn unsure(home: &Home, cwd: Option<&str>) {
    home.said("x");
    home.moved("w", "lost");
    home.process("default", 9001, r#"{"sessionId":"w"}"#, &["claude"], cwd);
}

#[test]
fn an_unsure_claude_in_the_same_project_makes_it_unknown() {
    let home = Home::new();
    unsure(&home, Some("/p"));
    assert_eq!(home.guard().ask("x"), Answer::Unknown);
}

#[test]
fn an_unsure_claude_in_another_project_does_not_matter() {
    let home = Home::new();
    unsure(&home, Some("/elsewhere"));
    assert_eq!(end(home.guard().ask("x")), "x");
}

#[test]
fn an_unsure_claude_without_a_folder_counts() {
    let home = Home::new();
    unsure(&home, None);
    assert_eq!(home.guard().ask("x"), Answer::Unknown);
}

// What was written lately is watched.

#[test]
fn only_a_recent_write_is_watched() {
    let home = Home::new();
    let path = home.said("x");
    age(&path, 61);
    let Answer::Free(old) = home.guard().ask("x") else {
        panic!("not free");
    };
    assert_eq!(old.written, None);
    age(&path, 1);
    let Answer::Free(new) = home.guard().ask("x") else {
        panic!("not free");
    };
    assert!(new.written.is_some());
    assert_eq!(end(home.guard().confirm("x", &new)), "x");
}

#[test]
fn a_transcript_that_changes_or_shrinks_or_is_of_the_future_is_unknown() {
    let home = Home::new();
    let path = home.said("x");
    age(&path, 1);
    let Answer::Free(free) = home.guard().ask("x") else {
        panic!("not free");
    };
    append(&path, &said("assistant"));
    assert_eq!(home.guard().confirm("x", &free), Answer::Unknown);
    let time = fs::metadata(&path).unwrap().modified().unwrap();
    let Answer::Free(free) = home.guard().ask("x") else {
        panic!("not free");
    };
    fs::write(&path, format!("{}\n", said("user"))).unwrap();
    stamp(&path, time);
    assert_eq!(home.guard().confirm("x", &free), Answer::Unknown);
    stamp(&path, SystemTime::now() + Duration::from_secs(600));
    assert_eq!(home.guard().ask("x"), Answer::Unknown);
}

#[test]
fn a_write_after_the_holders_ended_is_unknown() {
    let home = Home::new();
    let path = home.said("x");
    age(&path, 5);
    let before = SystemTime::now() - Duration::from_secs(10);
    let after = SystemTime::now() - Duration::from_secs(2);
    assert_eq!(home.guard().holders_gone(before).ask("x"), Answer::Unknown);
    let Answer::Free(free) = home.guard().holders_gone(after).ask("x") else {
        panic!("not free");
    };
    // Nothing is left to watch for.
    assert_eq!(free.written, None);
}

// The places that type `--resume`, and the waiting id.

pub(crate) fn tab(claude: Option<&str>, waiting: Option<&str>) -> Session {
    let program = if claude.is_some() {
        Program::Claude
    } else {
        Program::Shell
    };
    let mut session = Session::new("~", None, program, Status::Idle);
    session.session_name = Some("Build room".to_owned());
    session.pinned = true;
    session.claude_session_id = claude.map(str::to_owned);
    session.waiting_claude_session_id = waiting.map(str::to_owned);
    session
}

pub(crate) fn rusterm(tabs: Vec<Session>) -> Rusterm {
    Rusterm::new(vec![Workspace::new("home", tabs)])
}

pub(crate) type Ids = (Option<String>, Option<String>);

pub(crate) fn ids(tab: &Session) -> Ids {
    (
        tab.claude_session_id.clone(),
        tab.waiting_claude_session_id.clone(),
    )
}

pub(crate) fn both(claude: Option<&str>, waiting: Option<&str>) -> Ids {
    (claude.map(str::to_owned), waiting.map(str::to_owned))
}

type Kept = std::rc::Rc<std::cell::RefCell<Option<(Shared, std::rc::Rc<Sessions>)>>>;

/// A window over `shown`. With `bin`, its shells run and find the `claude`
/// there; without, they cannot be started.
pub(crate) fn open(
    shown: Rusterm,
    bin: Option<PathBuf>,
) -> (Harness, Shared, std::rc::Rc<Sessions>) {
    open_with(shown, bin, |_, _| {})
}

/// The same, for a test that gives the window a channel of its own.
pub(crate) fn open_with(
    shown: Rusterm,
    bin: Option<PathBuf>,
    setup: impl FnOnce(&mut Setup, Shared) + 'static,
) -> (Harness, Shared, std::rc::Rc<Sessions>) {
    let kept: Kept = Default::default();
    let out = std::rc::Rc::clone(&kept);
    let harness = Harness::open(1280., 800., move |wake| {
        WeaveApp::new(
            move || wake.wake(),
            move |cx: &mut Setup| {
                let (woken, _) = cx.channel();
                let (answered, _) = cx.channel();
                let (telemetry, _) = cx.channel();
                let (sys, _) = cx.channel();
                let launch = move || {
                    let Some(bin) = bin.clone() else {
                        return Err("no shell".to_owned());
                    };
                    let mut options = crate::terminal::SpawnOptions::new("/bin/sh", "/tmp")
                        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
                    options.alone();
                    if bin.join("prompt.sh").exists() {
                        options = options.args([bin.join("prompt.sh")]);
                    }
                    Ok(Launch {
                        options,
                        fallback: false,
                    })
                };
                let sessions = std::rc::Rc::new(Sessions::new(
                    launch,
                    Clipboard::memory(),
                    woken,
                    answered,
                    telemetry,
                    sys,
                    Arc::new(|_, _| {}),
                ));
                let state = signal(shown);
                *out.borrow_mut() = Some((state, std::rc::Rc::clone(&sessions)));
                setup(cx, state);
                view_of(cx, state, Some(sessions), None)
            },
        )
    });
    let (state, sessions) = kept.borrow().clone().unwrap();
    (harness, state, sessions)
}

/// What the tabs hold after the resume of a launch.
pub(crate) fn launched(tabs: Vec<Session>) -> Rusterm {
    // A shell that knows no `claude`.
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some("/var/empty".into()));
    let mut shown = rusterm(tabs);
    shown.resume_every_tab(&sessions);
    shown
}

pub(crate) fn first(rusterm: &Rusterm) -> &Session {
    &rusterm.workspaces[0].sessions[0]
}

/// The tab is a plain shell that keeps `x`, with its name and pin.
fn waits(tab: &Session, x: &str) {
    assert_eq!(ids(tab), both(None, Some(x)));
    assert_eq!(tab.program, Program::Shell);
    assert!(!tab.resume_pending);
    assert_eq!(tab.session_name.as_deref(), Some("Build room"));
    assert!(tab.pinned);
}

#[test]
fn a_cold_start_does_not_resume_a_held_conversation() {
    let home = Home::new();
    home.held("x");
    waits(first(&launched(vec![tab(Some("x"), None)])), "x");
    // Also at the next start, from the waiting id.
    waits(first(&launched(vec![tab(None, Some("x"))])), "x");
}

#[test]
fn a_cold_start_does_not_resume_an_unknown_one() {
    let home = Home::new();
    home.unknown("x");
    waits(first(&launched(vec![tab(Some("x"), None)])), "x");
}

#[test]
fn a_cold_start_resumes_a_waiting_id_that_is_free() {
    let home = Home::new();
    home.said("x");
    let shown = launched(vec![tab(None, Some("x"))]);
    assert_eq!(ids(first(&shown)), both(Some("x"), Some("x")));
    assert!(first(&shown).resume_pending);
}

#[test]
fn of_two_ids_the_newer_is_resumed_and_the_other_waits() {
    let home = Home::new();
    let old = home.said("old");
    age(&old, 900);
    home.said("new");
    let shown = launched(vec![tab(Some("new"), Some("old"))]);
    assert_eq!(ids(first(&shown)), both(Some("new"), Some("old")));
    let shown = launched(vec![tab(Some("old"), Some("new"))]);
    assert_eq!(ids(first(&shown)), both(Some("new"), Some("old")));
}

#[test]
fn of_two_ids_none_is_lost_when_the_newer_one_is_watched_first() {
    let home = Home::new();
    let old = home.said("old");
    age(&old, 900);
    age(&home.said("new"), 1);
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some("/var/empty".into()));
    let mut shown = rusterm(vec![tab(Some("old"), Some("new"))]);
    super::test::WAITS.with(|waits| waits.set(0));
    shown.resume_every_tab(&sessions);
    assert_eq!(super::test::WAITS.with(std::cell::Cell::get), 1);
    assert_eq!(ids(first(&shown)), both(Some("new"), Some("old")));
}

#[test]
fn of_two_ids_none_is_lost_when_the_newer_is_held() {
    let home = Home::new();
    let old = home.said("old");
    age(&old, 900);
    home.held("new");
    let shown = launched(vec![tab(Some("new"), Some("old"))]);
    assert_eq!(ids(first(&shown)), both(Some("new"), Some("old")));
    assert!(first(&shown).resume_pending);
}

#[test]
fn the_end_of_the_chain_is_resumed_and_saved() {
    let home = Home::new();
    home.moved("x", "y");
    home.said("y");
    let shown = launched(vec![tab(Some("x"), None)]);
    assert_eq!(ids(first(&shown)), both(Some("y"), None));
    let saved = serde_json::to_string(&shown.saved()).unwrap();
    assert!(saved.contains(r#""claude_session_id":"y""#), "{saved}");
}

#[test]
fn two_ids_with_one_end_resume_it_once() {
    let home = Home::new();
    home.moved("x", "y");
    home.said("y");
    let shown = launched(vec![tab(Some("x"), None), tab(Some("y"), None)]);
    let resumed: Vec<_> = shown.workspaces[0]
        .sessions
        .iter()
        .filter_map(|s| s.claude_session_id.as_deref())
        .collect();
    assert_eq!(resumed, ["y"]);
}

#[test]
fn a_tab_that_loses_its_own_conversation_keeps_the_one_it_waits_for() {
    let home = Home::new();
    home.said("x");
    home.said("y");
    let shown = launched(vec![tab(Some("x"), None), tab(Some("x"), Some("y"))]);
    assert_eq!(ids(first(&shown)), both(Some("x"), None));
    assert_eq!(resumed_ids(&shown), ["x", "y"]);
}

/// What the check of a tab with two ids found, told by hand.
fn told_of_two(profile: &str, typed: bool) -> Rusterm {
    let home = Home::new();
    age(&home.said("own"), 3600);
    home.said("x");
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some("/var/empty".into()));
    let mut shown = rusterm(vec![tab(Some("own"), Some("x"))]);
    shown.start_every_tab(&sessions);
    // Only now: a shell of a profile makes a folder in the real home folder.
    shown.profile.id = profile.to_owned();
    let mut wait = shown.pending_resume.pop().unwrap();
    wait.binding.profile_id = profile.to_owned();
    let sent = crate::resume_once::Found::Sent {
        saved: "x".to_owned(),
        end: "x".to_owned(),
        waiting: Some("own".to_owned()),
        typed,
    };
    shown.resume_confirmed(vec![(wait, sent)], &sessions);
    shown
}

#[test]
fn of_two_ids_none_is_lost_when_the_line_was_not_typed() {
    let shown = told_of_two("default", false);
    assert_eq!(ids(first(&shown)), both(Some("own"), Some("x")));
    assert!(first(&shown).resume_pending);
}

/// Rusterm resumed x, and its Claude ends at the sign-in.
#[test]
fn of_two_ids_none_is_lost_when_the_resumed_one_ends_before_the_sign_in() {
    let shown = told_of_two(PROFILE, true);
    assert_eq!(ids(first(&shown)), both(Some("x"), Some("own")));
    let shown = after(shown, false, info("x", Some("x")));
    assert_eq!(ids(first(&shown)), both(Some("x"), Some("own")));
    let shown = after(shown, false, None);
    assert_eq!(ids(first(&shown)), both(Some("own"), Some("x")));
    // Without a sign-in to wait for, the user has ended it.
    let shown = after(told_of_two("default", true), false, info("x", None));
    let shown = after(shown, false, None);
    assert_eq!(ids(first(&shown)), both(None, Some("own")));
}

fn closed(shown: &mut Rusterm, session: Session) {
    shown.closed_tabs.push(ClosedTab {
        workspace_name: "home".to_owned(),
        workspace_folder: None,
        tab_index: 1,
        session,
        closed_at: Instant::now(),
    });
}

/// Looks at what waits to be asked, and types what is free.
fn asked(rusterm: &mut Rusterm, sessions: &Sessions) {
    let pending = std::mem::take(&mut rusterm.pending_resume);
    rusterm.resume_confirmed(crate::resume_once::look(pending), sessions);
}

/// Reopens a closed tab that holds `claude`, and returns it as it is after the
/// guard was asked, with whether a `claude` was started in it.
fn reopened(home: &Home, claude: Option<&str>, waiting: Option<&str>) -> (Session, bool) {
    let (bin, log) = fake_claude(home);
    let mut shown = rusterm(vec![tab(None, None)]);
    closed(&mut shown, tab(claude, waiting));
    let (_harness, state, sessions) = open(shown, Some(bin));
    let answer = reopen_closed_tab_now(state, &Some(sessions.clone())).unwrap();
    // Nothing was typed when the answer was made.
    assert!(!answer.resumed_claude);
    assert!(answer.checking);
    state.1.update(|h| asked(h, &sessions));
    let tab = state.0.with(|h| {
        let ws = &h.workspaces[0];
        ws.sessions[ws.selected].clone()
    });
    // A resume that was typed is waited for: a busy computer takes its time.
    if tab.claude_session_id.is_some() && tab.resume_pending {
        return (tab, !started(&log, 1).is_empty());
    }
    (tab, !after_a_while(&log).is_empty())
}

#[test]
fn a_reopened_tab_does_not_resume_a_held_conversation() {
    let home = Home::new();
    home.held("x");
    let (tab, resumed) = reopened(&home, Some("x"), None);
    assert!(!resumed);
    assert_eq!(ids(&tab), both(None, Some("x")));
}

/// It is a plain shell then, without an id and without a notice (#258).
#[test]
fn a_reopened_tab_whose_conversation_another_tab_has_refuses_texts() {
    use crate::held_text::TextFor;
    let home = Home::new();
    home.said("x");
    let (bin, _) = fake_claude(&home);
    let mut shown = rusterm(vec![tab(Some("x"), None)]);
    closed(&mut shown, tab(Some("x"), None));
    let id = shown.closed_tabs[0].session.tab_id.clone();
    let (_harness, state, sessions) = open(shown, Some(bin));
    let answer = reopen_closed_tab_now(state, &Some(sessions.clone())).unwrap();
    assert!(!answer.checking);
    let text_for = || state.0.with(|h| h.text_for(&id, &sessions));
    let refused = matches!(text_for(), TextFor::Refused(why) if why.contains("another tab has it"));
    assert!(refused, "{:?}", text_for());
    let live = sessions.live(answer.session_id.unwrap()).unwrap();
    live.transport().write_user(b"l").unwrap();
    assert_eq!(text_for(), TextFor::Goes);
}

#[test]
fn a_reopened_tab_does_not_resume_an_unknown_one() {
    let home = Home::new();
    home.unknown("x");
    let (tab, resumed) = reopened(&home, Some("x"), None);
    assert!(!resumed);
    assert_eq!(ids(&tab), both(None, Some("x")));
}

#[test]
fn waiting_id_comes_back_with_a_reopened_tab() {
    let home = Home::new();
    home.held("x");
    let (tab, _) = reopened(&home, None, Some("x"));
    assert_eq!(ids(&tab), both(None, Some("x")));
}

/// A tab that only waits has not got it (#257).
#[test]
fn a_reopened_tab_gets_its_conversation_when_another_one_only_waits() {
    for (claude, waiting) in [(Some("x"), None), (None, Some("x"))] {
        let home = Home::new();
        home.said("x");
        let (bin, log) = fake_claude(&home);
        let mut shown = rusterm(vec![tab(None, Some("x"))]);
        closed(&mut shown, tab(claude, waiting));
        let (_harness, state, sessions) = open(shown, Some(bin));
        let answer = reopen_closed_tab_now(state, &Some(sessions.clone())).unwrap();
        assert!(answer.checking);
        state.1.update(|h| asked(h, &sessions));
        assert_eq!(started(&log, 1), ["--resume x"]);
        // The other one starts now. It goes on waiting, and x runs once.
        state.1.update(|h| h.resume_every_tab(&sessions));
        assert_eq!(after_a_while(&log), ["--resume x"]);
        state.0.with(|h| {
            let tabs = &h.workspaces[0].sessions;
            let back = tabs.iter().find(|tab| tab.claude_session_id.is_some());
            assert_eq!(ids(back.unwrap()), both(Some("x"), waiting));
            let other = tabs.iter().find(|tab| tab.claude_session_id.is_none());
            assert_eq!(ids(other.unwrap()), both(None, Some("x")));
        });
    }
}

/// Both are looked at in the same moment: one gets it, the other waits on.
#[test]
fn a_reopened_tab_and_one_that_waits_resume_a_conversation_once() {
    for reopened_first in [true, false] {
        let home = Home::new();
        home.said("x");
        let (bin, log) = fake_claude(&home);
        let mut shown = rusterm(vec![tab(None, Some("x"))]);
        closed(&mut shown, tab(Some("x"), None));
        let (_harness, state, sessions) = open(shown, Some(bin));
        // Its check is on the way when the other tab comes back.
        state.1.update(|h| h.start_every_tab(&sessions));
        reopen_closed_tab_now(state, &Some(sessions.clone())).unwrap();
        state.1.update(|h| {
            assert_eq!(h.pending_resume.len(), 2);
            if reopened_first {
                h.pending_resume.reverse();
            }
            asked(h, &sessions);
        });
        assert_eq!(started(&log, 1), ["--resume x"], "{reopened_first}");
        assert_eq!(after_a_while(&log).len(), 1, "{reopened_first}");
        state.0.with(|h| {
            let mut all: Vec<_> = h.workspaces[0].sessions.iter().map(ids).collect();
            all.sort();
            let one_each = [both(None, Some("x")), both(Some("x"), None)];
            assert_eq!(all, one_each, "{reopened_first}");
        });
    }
}

/// The line of the tab that waits is on its way to its shell.
#[test]
fn a_reopened_tab_waits_when_the_other_one_resumes_it_just_now() {
    let home = Home::new();
    home.said("x");
    let (bin, log) = fake_claude(&home);
    let mut shown = rusterm(vec![tab(None, Some("x"))]);
    closed(&mut shown, tab(Some("x"), None));
    let waits = first(&shown).tab_id.clone();
    let (_harness, state, sessions) = open(shown, Some(bin));
    reopen_closed_tab_now(state, &Some(sessions.clone())).unwrap();
    state.1.update(|h| {
        assert_eq!(h.typed.reserve("x", &waits), Some(true));
        asked(h, &sessions);
    });
    assert!(after_a_while(&log).is_empty());
    state.0.with(|h| {
        for tab in &h.workspaces[0].sessions {
            assert_eq!(ids(tab), both(None, Some("x")));
        }
    });
}

/// The line that the Resume button types now.
fn pressed(claude: &str) -> Option<String> {
    let shown = rusterm(vec![tab(None, None)]);
    let id = shown.workspaces[0].sessions[0].tab_id.clone();
    crate::start_claude::resume_now(&shown, &id, claude)
        .and_then(|click: Click| click.line().ok())
        .map(|(_, line)| line)
}

#[test]
fn the_resume_button_does_not_type_a_held_conversation() {
    let home = Home::new();
    home.held("x");
    assert_eq!(pressed("x"), None);
}

#[test]
fn the_resume_button_does_not_type_an_unknown_one() {
    let home = Home::new();
    home.unknown("x");
    assert_eq!(pressed("x"), None);
}

#[test]
fn the_resume_button_types_the_end_of_the_chain() {
    let home = Home::new();
    home.moved("x", "y");
    home.said("y");
    assert_eq!(pressed("x").as_deref(), Some("claude --resume y"));
}

pub(crate) fn after(mut shown: Rusterm, exit: bool, claude: Option<ClaudeSessionInfo>) -> Rusterm {
    shown.workspaces[0].sessions[0].live = Some(1);
    let exit = exit.then_some(crate::terminal::ExitStatus::Signal(1));
    shown.session_changed(1, exit, None, claude.as_ref(), false);
    shown
}

pub(crate) fn info(id: &str, resumed: Option<&str>) -> Option<ClaudeSessionInfo> {
    Some(ClaudeSessionInfo {
        id: id.to_owned(),
        name: None,
        resumed: resumed.map(str::to_owned),
        derived: false,
        auto: false,
        inner: false,
    })
}

#[test]
fn waiting_id_survives_a_plain_shell() {
    let _home = Home::new();
    let shown = after(rusterm(vec![tab(None, Some("x"))]), false, None);
    assert_eq!(ids(first(&shown)), both(None, Some("x")));
}

#[test]
fn waiting_id_survives_an_exit() {
    let _home = Home::new();
    let shown = after(rusterm(vec![tab(Some("x"), Some("x"))]), true, None);
    assert_eq!(ids(first(&shown)), both(None, Some("x")));
}

#[test]
fn waiting_id_is_cleared_when_the_conversation_is_taken_up() {
    let home = Home::new();
    home.moved("x", "y");
    home.said("y");
    let waiting = || rusterm(vec![tab(None, Some("x"))]);
    for (seen, left) in [("x", None), ("y", None), ("other", Some("x"))] {
        let shown = after(waiting(), false, info(seen, None));
        assert_eq!(ids(first(&shown)), both(Some(seen), left), "{seen}");
    }
}

#[test]
fn resume_then_clear_before_the_next_scan_clears_the_waiting_id() {
    let _home = Home::new();
    let shown = rusterm(vec![tab(None, Some("x"))]);
    let shown = after(shown, false, info("fresh", Some("x")));
    assert_eq!(ids(first(&shown)), both(Some("fresh"), None));
}

#[test]
fn waiting_id_stays_while_a_profile_was_not_seen_signed_in() {
    let _home = Home::new();
    let custom = || {
        let mut shown = rusterm(vec![tab(None, Some("x"))]);
        shown.profile.id = PROFILE.to_owned();
        shown
    };
    let shown = after(custom(), false, info("x", None));
    assert_eq!(ids(first(&shown)), both(Some("x"), Some("x")));
    let mut signed_in = custom();
    signed_in.signed_in.insert(PROFILE.to_owned());
    let shown = after(signed_in, false, info("x", None));
    assert_eq!(ids(first(&shown)), both(Some("x"), None));
}

/// The user runs the command for the second conversation in the tab (#281).
#[test]
fn a_tab_with_two_ids_keeps_both_when_it_takes_up_the_second() {
    let home = Home::new();
    home.said("own");
    home.said("x");
    for pending in [true, false] {
        for seen in [info("x", Some("x")), info("fresh", Some("x"))] {
            let mut two = tab(Some("own"), Some("x"));
            two.resume_pending = pending;
            let shown = after(rusterm(vec![two]), false, seen.clone());
            let id = seen.unwrap().id;
            assert_eq!(ids(first(&shown)), both(Some(&id), Some("own")));
        }
    }
    // Its own one is an earlier part of what it took up.
    home.moved("own", "x");
    let shown = rusterm(vec![tab(Some("own"), Some("x"))]);
    let shown = after(shown, false, info("x", Some("x")));
    assert_eq!(ids(first(&shown)), both(Some("x"), None));
}

#[test]
fn a_tab_with_two_ids_keeps_both_while_a_profile_was_not_seen_signed_in() {
    let home = Home::new();
    home.said("own");
    home.said("x");
    let taken_up = || {
        let mut two = tab(Some("own"), Some("x"));
        two.resume_pending = true;
        let mut shown = rusterm(vec![two]);
        shown.profile.id = PROFILE.to_owned();
        let shown = after(shown, false, info("x", Some("x")));
        assert_eq!(ids(first(&shown)), both(Some("x"), Some("own")));
        shown
    };
    // Its Claude ends: perhaps it only asked for the sign-in.
    let shown = after(taken_up(), false, None);
    assert_eq!(ids(first(&shown)), both(Some("own"), Some("x")));
    assert!(first(&shown).resume_pending);
    // The same shell goes on, and nothing is lost.
    let shown = after(shown, false, None);
    assert_eq!(ids(first(&shown)), both(Some("own"), Some("x")));
    // Signed in, it is a conversation that the user has ended.
    let mut shown = taken_up();
    shown.signed_in_answer(PROFILE.to_owned(), true);
    let shown = after(shown, false, None);
    assert_eq!(ids(first(&shown)), both(None, Some("own")));
}

/// The next window does not know that the profile was not seen signed in: the
/// Claude that ends then is one that the user has ended. The limit is in
/// docs/rename.md 4.6.
#[test]
fn a_restart_of_the_window_keeps_both_ids_of_a_tab_that_took_up_the_second() {
    let home = Home::new();
    home.said("own");
    home.said("x");
    let mut shown = rusterm(vec![tab(Some("own"), Some("x"))]);
    shown.profile.id = PROFILE.to_owned();
    let shown = after(shown, false, info("x", Some("x")));
    let mut next = Rusterm::restored(&shown.saved(), |_| "~".to_owned());
    assert_eq!(next.profile.id, PROFILE);
    assert_eq!(ids(first(&next)), both(Some("x"), Some("own")));
    next = after(next, false, info("x", Some("x")));
    assert_eq!(ids(first(&next)), both(Some("x"), Some("own")));
    next = after(next, false, None);
    assert_eq!(ids(first(&next)), both(None, Some("own")));
}

/// `/resume` inside Claude: the process still names what it was started with.
#[test]
fn a_change_inside_claude_keeps_both_ids() {
    let home = Home::new();
    for id in ["own", "x", "fresh"] {
        home.said(id);
    }
    let polled = |mut shown: Rusterm, id: &str, resumed: &str, want: Ids| {
        for poll in 1..3 {
            shown = after(shown, false, info(id, Some(resumed)));
            assert_eq!(ids(first(&shown)), want, "{id} {resumed} {poll}");
            let seen = info(id, Some(resumed));
            assert!(!shown.is_outdated(1, None, None, seen.as_ref()));
        }
        shown
    };
    let own_waits = || both(Some("x"), Some("own"));
    let x_waits = || both(Some("own"), Some("x"));
    for started_with in ["own", "x"] {
        let shown = rusterm(vec![tab(Some("own"), Some("x"))]);
        let shown = polled(shown, "x", started_with, own_waits());
        let shown = polled(shown, "own", started_with, x_waits());
        let shown = polled(shown, "x", started_with, own_waits());
        // `/clear` ends x, and says nothing about the other one.
        polled(
            shown,
            "fresh",
            started_with,
            both(Some("fresh"), Some("own")),
        );
    }
    // A new window finds the tab after the change.
    let shown = rusterm(vec![tab(Some("x"), Some("own"))]);
    let shown = polled(shown, "x", "own", own_waits());
    polled(shown, "fresh", "own", both(Some("fresh"), Some("own")));
}

#[test]
fn a_waiting_id_that_was_cleared_away_goes_with_the_sign_in() {
    let _home = Home::new();
    let mut shown = rusterm(vec![tab(None, Some("x"))]);
    shown.profile.id = PROFILE.to_owned();
    for _ in 0..2 {
        shown = after(shown, false, info("fresh", Some("x")));
        assert_eq!(ids(first(&shown)), both(Some("fresh"), Some("x")));
    }
    shown.signed_in_answer(PROFILE.to_owned(), true);
    let shown = after(shown, false, info("fresh", Some("x")));
    assert_eq!(ids(first(&shown)), both(Some("fresh"), None));
}

#[test]
fn an_id_that_comes_back_is_not_taken_from_another_tab() {
    let home = Home::new();
    home.said("own");
    home.said("x");
    let mut shown = rusterm(vec![tab(Some("own"), Some("x")), tab(None, None)]);
    shown.profile.id = PROFILE.to_owned();
    let mut shown = after(shown, false, info("x", Some("x")));
    // Reopened meanwhile.
    shown.workspaces[0].sessions[1].claude_session_id = Some("own".to_owned());
    let shown = after(shown, false, None);
    assert_eq!(ids(first(&shown)), both(None, Some("x")));
    let other = &shown.workspaces[0].sessions[1];
    assert_eq!(ids(other), both(Some("own"), None));
}

/// The shells stop, and the values of Claude stay as they are.
#[test]
fn a_stop_changes_none_of_two_ids() {
    let home = Home::new();
    home.said("own");
    home.said("x");
    for profile in ["default", PROFILE] {
        for seen in [info("x", Some("x")), None] {
            let mut shown = rusterm(vec![tab(Some("own"), Some("x"))]);
            shown.profile.id = profile.to_owned();
            shown.workspaces[0].sessions[0].live = Some(1);
            shown.session_changed(1, None, None, seen.as_ref(), true);
            assert_eq!(ids(first(&shown)), both(Some("own"), Some("x")));
        }
    }
}

#[test]
fn waiting_id_round_trips() {
    let shown = rusterm(vec![tab(None, Some("x")), tab(Some("y"), None)]);
    let text = serde_json::to_string(&shown.saved()).unwrap();
    let saved: Saved = serde_json::from_str(&text).unwrap();
    let back = Rusterm::restored(&saved, |_| "~".to_owned());
    assert_eq!(ids(first(&back)), both(None, Some("x")));
    assert_eq!(first(&back).program, Program::Shell);
    assert_eq!(ids(&back.workspaces[0].sessions[1]), both(Some("y"), None));
}

fn restored(tab: &str) -> Rusterm {
    let text = format!(
        r#"{{"version":1,"selected":0,"workspaces":[
            {{"name":"a","folder":null,"selected":0,"tabs":[{tab}]}}]}}"#
    );
    let saved: Saved = serde_json::from_str(&text).unwrap();
    Rusterm::restored(&saved, |_| "~".to_owned())
}

#[test]
fn a_file_without_the_waiting_id_loads() {
    let shown = restored(r#"{"folder":"/","claude_session_id":"x"}"#);
    assert_eq!(ids(first(&shown)), both(Some("x"), None));
}

#[test]
fn unsafe_waiting_id_is_dropped() {
    let shown = restored(r#"{"folder":"/","waiting_claude_session_id":"a; rm -rf /"}"#);
    assert_eq!(ids(first(&shown)), both(None, None));
}

#[test]
fn a_copied_tab_has_no_waiting_id() {
    let mut shown = rusterm(vec![tab(None, Some("x"))]);
    let mut other = crate::ProfileState::default();
    other.profile.id = PROFILE.to_owned();
    shown.profiles.push(other);
    shown.profile_index = 1;
    shown.workspaces.clear();
    assert_eq!(shown.copy_workspaces(0, &[0]), 1);
    assert_eq!(ids(first(&shown)), both(None, None));
}

#[test]
fn one_conversation_one_tab_with_a_waiting_one() {
    let home = Home::new();
    home.said("x");
    // The tab that shows it comes before the one that waits for it, which
    // goes on waiting: the other one can close (#217).
    let shown = launched(vec![tab(None, Some("x")), tab(Some("x"), None)]);
    let tabs = &shown.workspaces[0].sessions;
    assert_eq!(ids(&tabs[0]), both(None, Some("x")));
    assert_eq!(ids(&tabs[1]), both(Some("x"), None));
    assert!(shown.shows_in_a_tab("x"));
    // One that only waits for it has not got it (#257).
    assert!(!rusterm(vec![tab(None, Some("x"))]).shows_in_a_tab("x"));
    // Of two that wait, one.
    let shown = launched(vec![tab(None, Some("x")), tab(None, Some("x"))]);
    let tabs = &shown.workspaces[0].sessions;
    assert_eq!(ids(&tabs[1]), both(None, None));
}

#[test]
fn the_tab_that_leaves_forgets_both() {
    let mut left = tab(Some("x"), Some("x"));
    crate::resume_once::leave_the_conversation(&mut left);
    assert_eq!(ids(&left), both(None, None));
}

#[test]
fn a_tab_that_waits_goes_on_when_another_one_shows_it() {
    let mut shown = rusterm(vec![tab(Some("x"), None), tab(None, Some("x"))]);
    shown.workspaces[0].sessions[0].live = Some(1);
    // With a shell or without one. The guard asks before each resume (#217).
    for live in [None, Some(2)] {
        shown.workspaces[0].sessions[1].live = live;
        assert!(!shown.holds_elsewhere(1, "x"));
        shown.claim_claude(1, "x", &|_| crate::stop_check::Seen::Runs(None));
        assert_eq!(ids(&shown.workspaces[0].sessions[1]), both(None, Some("x")));
    }
}

#[test]
fn a_waiting_tab_is_not_missing() {
    let mut shown = rusterm(vec![tab(None, Some("x"))]);
    shown.workspaces[0].sessions[0].live = Some(1);
    assert!(shown.not_resumable(&[1]).names.is_empty());
}

#[test]
fn the_count_includes_waiting_tabs() {
    let shown = rusterm(vec![tab(None, Some("x")), tab(None, None)]);
    let counts = shown.saved_counts();
    assert_eq!((counts.resumable, counts.others), (1, 1));
}

#[test]
fn resume_is_not_offered_for_a_waiting_id() {
    let shown = rusterm(vec![tab(None, Some("x")), tab(None, None)]);
    let other = shown.workspaces[0].sessions[1].tab_id.clone();
    assert_eq!(crate::start_claude::open_elsewhere(&shown, &other), ["x"]);
    let own = shown.workspaces[0].sessions[0].tab_id.clone();
    assert!(crate::start_claude::open_elsewhere(&shown, &own).is_empty());
}

#[test]
fn the_snapshot_has_the_waiting_id() {
    let shown = rusterm(vec![tab(None, Some("x"))]);
    let snapshot = shown.daemon_layout().snapshot.unwrap().to_string();
    assert!(
        snapshot.contains(r#""waiting_claude_session_id":"x""#),
        "{snapshot}"
    );
}

#[test]
fn tab_list_shows_the_waiting_id() {
    let shown = rusterm(vec![tab(None, Some("x"))]);
    let (_harness, _, sessions) = open(rusterm(Vec::new()), None);
    let listed = crate::tab_info_json(&shown, &sessions, 0, 0).unwrap();
    assert_eq!(listed["waiting_claude_session_id"], "x");
    assert_eq!(listed["claude_session_id"], serde_json::Value::Null);
}

pub(crate) fn listed(tab_id: Option<String>) -> DaemonStatus {
    DaemonStatus {
        protocol_version: 2,
        daemon_pid: 1,
        uptime_secs: 0,
        sessions: vec![SessionInfo {
            binding: Default::default(),
            id: 7,
            tab_id,
            workspace: "a".to_owned(),
            folder: "/".into(),
            branch: None,
            fallback: None,
            pid: None,
            exit: None,
            status: None,
            user_input_seq: 0,
        }],
        layout: None,
    }
}

pub(crate) fn kept(tab: &str) -> Saved {
    let text = format!(
        r#"{{"version":1,"selected":0,"workspaces":[
            {{"name":"a","folder":null,"selected":0,"tabs":[{tab}]}}]}}"#
    );
    serde_json::from_str(&text).unwrap()
}

#[test]
fn waiting_id_survives_a_reattach() {
    let _home = Home::new();
    let tab_id = "00000000-0000-4000-8000-000000000001";
    let saved = kept(&format!(
        r#"{{"tab_id":"{tab_id}","folder":"/","waiting_claude_session_id":"x"}}"#
    ));
    let (_harness, _, sessions) = open(rusterm(Vec::new()), None);
    let status = listed(Some(tab_id.to_owned()));
    let shown = Rusterm::reattach_from_daemon(&status, &sessions, Some(&saved));
    assert_eq!(ids(first(&shown)), both(None, Some("x")));
}

#[test]
fn a_waiting_tab_is_not_taken_by_folder() {
    let _home = Home::new();
    let saved = kept(r#"{"folder":"/","waiting_claude_session_id":"x"}"#);
    let (_harness, _, sessions) = open(rusterm(Vec::new()), None);
    let shown = Rusterm::reattach_from_daemon(&listed(None), &sessions, Some(&saved));
    let tabs = &shown.workspaces[0].sessions;
    assert_eq!(tabs.len(), 2);
    assert_eq!(ids(&tabs[0]), both(None, Some("x")));
}

// What waits for the second look.

/// A `claude` that notes each start.
pub(crate) fn fake_claude(home: &Home) -> (PathBuf, PathBuf) {
    let bin = home.root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let log = home.root.join("claude.log");
    let fake = bin.join("claude");
    let script = format!("#!/bin/sh\necho \"$@\" >> {}\n", log.display());
    fs::write(&fake, script).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

fn started(log: &Path, count: usize) -> Vec<String> {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let lines: Vec<String> = fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        if lines.len() >= count || Instant::now() > until {
            return lines;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Gives the shells time to run what was typed, and says what `claude` got.
fn after_a_while(log: &Path) -> Vec<String> {
    std::thread::sleep(Duration::from_millis(700));
    started(log, 0)
}

#[test]
fn forty_conversations_written_just_now_are_all_resumed_after_one_wait() {
    let home = Home::new();
    let (bin, log) = fake_claude(&home);
    let tabs: Vec<Session> = (0..40)
        .map(|n| {
            let id = format!("c{n}");
            age(&home.said(&id), 1);
            tab(Some(&id), None)
        })
        .collect();
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some(bin));
    let mut shown = rusterm(tabs);
    // The window is not held up: nothing is waited for on this thread.
    super::test::WAITS.with(|waits| waits.set(0));
    shown.start_every_tab(&sessions);
    assert_eq!(super::test::WAITS.with(std::cell::Cell::get), 0);
    assert!(
        after_a_while(&log).is_empty(),
        "typed before the second look"
    );
    let pending = std::mem::take(&mut shown.pending_resume);
    assert_eq!(pending.len(), 40);
    let clock = Instant::now();
    // Here, not on a thread of its own, so that the waits can be counted.
    shown.resume_confirmed(crate::resume_once::look(pending), &sessions);
    assert_eq!(super::test::WAITS.with(std::cell::Cell::get), 1);
    assert!(clock.elapsed() >= WATCH);
    assert_eq!(started(&log, 40).len(), 40);
}

#[test]
fn a_conversation_that_is_still_written_is_not_resumed() {
    let home = Home::new();
    let (bin, log) = fake_claude(&home);
    let path = home.said("x");
    age(&path, 1);
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some(bin));
    let mut shown = rusterm(vec![tab(Some("x"), None)]);
    shown.start_every_tab(&sessions);
    let pending = std::mem::take(&mut shown.pending_resume);
    // Its writer goes on while the conversation is watched.
    let writer = std::thread::spawn(move || {
        std::thread::sleep(WATCH / 2);
        append(&path, &said("assistant"));
    });
    shown.resume_confirmed(crate::resume_once::look(pending), &sessions);
    writer.join().unwrap();
    waits(first(&shown), "x");
    assert!(after_a_while(&log).is_empty());
}

#[test]
fn an_old_conversation_is_typed_at_once() {
    let home = Home::new();
    let (bin, log) = fake_claude(&home);
    home.said("x");
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some(bin));
    let mut shown = rusterm(vec![tab(Some("x"), None)]);
    super::test::WAITS.with(|waits| waits.set(0));
    shown.resume_every_tab(&sessions);
    assert_eq!(super::test::WAITS.with(std::cell::Cell::get), 0);
    assert!(shown.pending_resume.is_empty());
    assert_eq!(started(&log, 1), ["--resume x"]);
}

#[test]
fn nothing_is_typed_into_a_tab_that_the_user_used_or_closed_while_it_waited() {
    let home = Home::new();
    let (bin, log) = fake_claude(&home);
    for id in ["typed", "closed"] {
        age(&home.said(id), 1);
    }
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some(bin));
    let mut shown = rusterm(vec![tab(Some("typed"), None), tab(Some("closed"), None)]);
    shown.start_every_tab(&sessions);
    let pending = std::mem::take(&mut shown.pending_resume);
    let used = shown.workspaces[0].sessions[0].live.unwrap();
    let live = sessions.live(used).unwrap();
    live.transport().write_user(b"l").unwrap();
    shown.workspaces[0].sessions.remove(1);
    shown.resume_confirmed(crate::resume_once::look(pending), &sessions);
    waits(first(&shown), "typed");
    assert!(after_a_while(&log).is_empty());
    // The user can resume it from the notice.
    let notice = shown.notice(&first(&shown).tab_id).unwrap();
    assert_eq!(notice.state, crate::resume_notice::State::Free);
}

/// Its Claude was seen in the tab before the answer came (#217).
#[test]
fn a_conversation_that_runs_in_its_own_tab_by_now_stays_in_it() {
    use crate::resume_once::Found;
    let home = Home::new();
    let (bin, _log) = fake_claude(&home);
    home.said("x");
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some(bin));
    let x = || "x".to_owned();
    let found = [
        Found::Free {
            saved: x(),
            end: x(),
            waiting: None,
        },
        Found::Sent {
            saved: x(),
            end: x(),
            waiting: None,
            typed: false,
        },
        Found::Kept(x(), crate::resume_notice::State::Elsewhere),
    ];
    for (n, found) in found.into_iter().enumerate() {
        let mut shown = rusterm(vec![tab(Some("x"), None)]);
        shown.start_every_tab(&sessions);
        let wait = shown.pending_resume.pop().unwrap();
        let live = sessions.live(first(&shown).live.unwrap()).unwrap();
        *live.claude_slot().lock().unwrap() = Some(ClaudeSessionInfo {
            id: x(),
            name: None,
            resumed: None,
            derived: false,
            auto: false,
            inner: false,
        });
        shown.resume_confirmed(vec![(wait, found)], &sessions);
        assert_eq!(ids(first(&shown)), both(Some("x"), None), "{n}");
        assert!(shown.notice(&first(&shown).tab_id).is_none(), "{n}");
        assert!(first(&shown).starting.is_none(), "{n}");
        assert_eq!(live.transport().user_input_seq(), 0, "{n}");
    }
}

#[test]
fn a_start_types_no_conversation_that_another_tab_resumes_just_now() {
    let home = Home::new();
    let (bin, log) = fake_claude(&home);
    age(&home.said("x"), 1);
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some(bin));
    let mut shown = rusterm(vec![tab(Some("x"), None)]);
    shown.start_every_tab(&sessions);
    let pending = std::mem::take(&mut shown.pending_resume);
    assert!(shown.typed.reserve("x", "another tab").is_some());
    shown.resume_confirmed(crate::resume_once::look(pending), &sessions);
    waits(first(&shown), "x");
    assert!(after_a_while(&log).is_empty());
    let notice = shown.notice(&first(&shown).tab_id).unwrap();
    assert_eq!(notice.state, crate::resume_notice::State::Elsewhere);
}

#[test]
fn the_resume_button_types_a_recent_conversation_after_the_watch() {
    let home = Home::new();
    let (bin, log) = fake_claude(&home);
    // A shell at a marked prompt that notes what is typed.
    let prompt = format!(
        "stty raw -echo\nprintf '\\033]133;A\\007$ \\033]133;B\\007\\033[?2004h'\n\
         exec cat >> {}\n",
        log.display()
    );
    fs::write(bin.join("prompt.sh"), prompt).unwrap();
    age(&home.said("x"), 1);
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some(bin));
    let mut shown = rusterm(vec![tab(None, None)]);
    let id = shown.workspaces[0].sessions[0].tab_id.clone();
    let started = sessions.start_in(&id, None, Some("home"), true, &Default::default());
    shown.workspaces[0].sessions[0].live = started.live;
    let live = sessions.live(started.live.unwrap()).unwrap();
    // The shell is at its prompt by then.
    let until = Instant::now() + Duration::from_secs(60);
    while live.transport().prompt() != crate::terminal::Prompt::Ready {
        assert!(Instant::now() < until, "{:?}", live.transport().prompt());
        std::thread::sleep(Duration::from_millis(20));
    }
    let click = crate::start_claude::resume_now(&shown, &id, "x").unwrap();
    let transport = Some(live.transport().clone());
    let press = crate::resume_notice::Press::new(Kind::Listed, click, started.live, transport);
    let answer = std::thread::spawn(move || press.run());
    assert!(
        after_a_while(&log).is_empty(),
        "typed before the second look"
    );
    shown.told(answer.join().unwrap());
    let until = Instant::now() + Duration::from_secs(60);
    let typed = || fs::read_to_string(&log).unwrap_or_default();
    while !typed().contains("claude --resume x\r") {
        assert!(Instant::now() < until, "{:?}", typed());
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_reopened_tab_watches_a_recent_conversation_before_it_types() {
    let home = Home::new();
    age(&home.said("x"), 1);
    let clock = Instant::now();
    let (_, started) = reopened(&home, Some("x"), None);
    assert!(started);
    assert!(clock.elapsed() >= WATCH);
}

#[test]
fn a_sign_in_that_is_confirmed_clears_the_waiting_id() {
    let _home = Home::new();
    let mut shown = rusterm(vec![tab(Some("x"), Some("x")), tab(None, Some("y"))]);
    shown.profile.id = PROFILE.to_owned();
    shown.signed_in_answer(PROFILE.to_owned(), false);
    assert!(shown.signed_in.is_empty());
    shown.signed_in_answer(PROFILE.to_owned(), true);
    let tabs = &shown.workspaces[0].sessions;
    assert_eq!(ids(&tabs[0]), both(Some("x"), None));
    assert_eq!(ids(&tabs[1]), both(None, Some("y")));
}

const OTHER: &str = "11111111-2222-4333-8444-555555555555";

#[test]
fn a_resume_of_another_profile_does_not_touch_a_default_tab() {
    let home = Home::new();
    home.said("x");
    // Its session file is in the other profile's folder.
    home.write(".hangar", OTHER, &[said("user")]);
    let body = format!(r#"{{"sessionId":"{OTHER}"}}"#);
    let args = ["claude", "--resume", OTHER];
    home.process(".hangar", 9001, &body, &args, Some("/p"));
    assert_eq!(end(home.guard().ask("x")), "x");
}

#[test]
fn a_resume_that_has_no_session_file_yet_holds_only_what_it_opens() {
    let home = Home::new();
    home.said("x");
    home.running(9001, &["claude", "--resume", OTHER], Some("/p"));
    assert_eq!(end(home.guard().ask("x")), "x");
    // What it opens went on to the asked conversation.
    home.moved(OTHER, "x");
    assert_eq!(home.guard().ask("x"), Answer::Held);
    // A name or a search says nothing about which conversation it is.
    home.running(9001, &["claude", "--resume", "my-work"], Some("/p"));
    assert_eq!(home.guard().ask("x"), Answer::Unknown);
}

#[test]
fn a_tab_that_was_not_resumed_says_why_and_can_be_checked_again() {
    let home = Home::new();
    let (bin, log) = fake_claude(&home);
    // A shell at a marked prompt that notes what is typed.
    let prompt = format!(
        "stty raw -echo\nprintf '\\033]133;A\\007$ \\033]133;B\\007\\033[?2004h'\n\
         exec cat >> {}\n",
        log.display()
    );
    fs::write(bin.join("prompt.sh"), prompt).unwrap();
    home.held("x");
    home.unknown("y");
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some(bin));
    let mut shown = rusterm(vec![tab(Some("x"), None), tab(Some("y"), None)]);
    shown.resume_every_tab(&sessions);
    let id = shown.workspaces[0].sessions[0].tab_id.clone();
    let other = shown.workspaces[0].sessions[1].tab_id.clone();
    assert_eq!(shown.not_resumed(&id), Some(("x", Why::Held)));
    assert_eq!(shown.not_resumed(&other), Some(("y", Why::Unknown)));
    assert!(shown.check_again(&id, &sessions));
    assert_eq!(shown.not_resumed(&id), Some(("x", Why::Held)));
    home.processes.0.lock().unwrap().clear();
    let live = shown.workspaces[0].sessions[0].live.unwrap();
    let live = sessions.live(live).unwrap();
    let until = Instant::now() + Duration::from_secs(60);
    while live.transport().prompt() != crate::terminal::Prompt::Ready {
        assert!(Instant::now() < until, "{:?}", live.transport().prompt());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(shown.check_again(&id, &sessions));
    assert_eq!(shown.not_resumed(&id), None);
    assert_eq!(ids(first(&shown)), both(None, Some("x")));
    assert_eq!(fs::read_to_string(&log).unwrap_or_default(), "");
    assert!(shown.resume_again(&id, &sessions));
    assert_eq!(ids(first(&shown)), both(Some("x"), Some("x")));
    let until = Instant::now() + Duration::from_secs(60);
    let typed = || fs::read_to_string(&log).unwrap_or_default();
    while !typed().contains("claude --resume x\r") {
        assert!(Instant::now() < until, "{:?}", typed());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!shown.check_again(&id, &sessions));
}

#[test]
fn a_waiting_tab_that_was_attached_says_why_too() {
    let home = Home::new();
    home.held("x");
    let mut running = tab(None, Some("x"));
    running.live = Some(1);
    let shown = launched(vec![running]);
    let id = first(&shown).tab_id.clone();
    assert_eq!(shown.not_resumed(&id), Some(("x", Why::Held)));
}

/// A conversation whose session file, with `body`, has the id of a process
/// that runs: this one.
fn file_of_this_process(home: &Home, body: &str) -> PathBuf {
    let pid = std::process::id();
    home.process("default", pid, body, &["claude"], Some("/p"));
    let dir = home.config("default").join("sessions");
    dir.join(format!("{pid}.json"))
}

/// The start of this process as `ps` writes it, in local time or in UTC.
fn started_here(utc: bool) -> String {
    let mut ps = std::process::Command::new("/bin/ps");
    ps.args(["-o", "lstart=", "-p", &std::process::id().to_string()]);
    ps.env("LC_ALL", "C");
    if utc {
        ps.env("TZ", "UTC");
    }
    let out = ps.output().unwrap().stdout;
    String::from_utf8(out).unwrap().trim().to_owned()
}

#[test]
fn a_session_file_of_an_earlier_process_with_the_same_id_holds_nothing() {
    let home = Home::new();
    home.said("x");
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let now = now.unwrap().as_millis();
    let boot = crate::claude_session::mac_start().unwrap() * 1000;
    let own = crate::claude_session::process_start(std::process::id()).unwrap() * 1000;
    let cases = [
        // Ids begin anew with the Mac. A few seconds off says nothing.
        (format!(r#""startedAt":{}"#, boot - 10_000), false),
        (format!(r#""startedAt":{}"#, boot + 10_000), true),
        (format!(r#""startedAt":{}"#, own - 3_000), true),
        (
            r#""procStart":"Mon Jan  1 00:00:00 2001""#.to_owned(),
            false,
        ),
        (format!(r#""procStart":"{}""#, started_here(false)), true),
        (format!(r#""procStart":"{}""#, started_here(true)), true),
        (r#""startedAt":1000000000001"#.to_owned(), false),
        (format!(r#""startedAt":{now}"#), true),
    ];
    for (field, held) in cases {
        file_of_this_process(&home, &format!(r#"{{"sessionId":"x",{field}}}"#));
        let answer = home.guard().ask("x");
        assert_eq!(answer == Answer::Held, held, "{field}: {answer:?}");
    }
    // One that cannot be understood: of this process while it is new.
    let path = file_of_this_process(&home, "half");
    assert_eq!(home.guard().ask("x"), Answer::Unknown);
    stamp(
        &path,
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000),
    );
    assert_eq!(end(home.guard().ask("x")), "x");
}

#[test]
fn comparing_copies_reads_their_ends_only() {
    let home = Home::new();
    let line = said(&"u".repeat(1000));
    let long: Vec<String> = std::iter::repeat_n(line.clone(), 300).collect();
    for n in 0..60 {
        let id = format!("c{n}");
        home.write(".hangar", &id, &long);
        home.write(".rusterm", &id, &long[..250]);
    }
    super::test::READ.with(|read| read.set(0));
    let mut guard = Guard::of(&home.places(), PROFILE);
    for n in 0..60 {
        assert_eq!(end(guard.ask(&format!("c{n}"))), format!("c{n}"));
    }
    let read = super::test::READ.with(std::cell::Cell::get);
    assert!(read > 0 && read <= 60 * 4 * 64 * 1024, "{read}");
    // A copy that went on by itself differs at its end.
    let mut own = long[..200].to_vec();
    own.push(said("assistant"));
    home.write(".rusterm", "c0", &own);
    let mut guard = Guard::of(&home.places(), PROFILE);
    assert_eq!(guard.ask("c0"), Answer::Unknown);
}

#[test]
fn a_resume_typed_at_once_does_not_hold_the_tab_that_is_looked_at_again() {
    let home = Home::new();
    home.write("default", OTHER, &[said("user")]);
    let recent = "22222222-2222-4333-8444-555555555555";
    age(&home.said(recent), 1);
    let mut guard = home.guard();
    let Answer::Free(before) = guard.ask(recent) else {
        panic!("not free");
    };
    // The first `claude` runs by the second look, with no session file yet.
    home.running(9001, &["claude", "--resume", OTHER], Some("/p"));
    assert_eq!(end(home.guard().confirm(recent, &before)), recent);
}

#[test]
fn the_sign_in_is_asked_one_at_a_time_and_a_minute_after_a_no() {
    let _home = Home::new();
    let mut shown = rusterm(vec![tab(None, None)]);
    let now = Instant::now();
    assert!(shown.may_ask_sign_in(PROFILE, now));
    shown.sign_in_asked.insert(PROFILE.to_owned(), None);
    assert!(!shown.may_ask_sign_in(PROFILE, now + Duration::from_secs(600)));
    shown.signed_in_answer(PROFILE.to_owned(), false);
    assert!(!shown.may_ask_sign_in(PROFILE, Instant::now() + Duration::from_secs(59)));
    assert!(shown.may_ask_sign_in(PROFILE, Instant::now() + Duration::from_secs(61)));
}

// ----- the first start after the move -----------------------------------------

#[test]
fn after_the_move_a_conversation_that_was_just_saved_is_resumed_at_once() {
    let home = Home::new();
    let (bin, log) = fake_claude(&home);
    age(&home.said("x"), 3);
    age(&home.said("y"), 1);
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some(bin));
    let mut shown = rusterm(vec![tab(Some("x"), None), tab(Some("y"), None)]);
    // The old tabs ended two seconds ago: `y` has another writer.
    shown.holders_gone = Some(std::time::SystemTime::now() - Duration::from_secs(2));
    super::test::WAITS.with(|waits| waits.set(0));
    shown.resume_every_tab(&sessions);
    let watched = super::test::WAITS.with(std::cell::Cell::get);
    assert_eq!(watched, 0, "nothing is watched");
    assert!(shown.pending_resume.is_empty(), "nothing is watched");
    assert_eq!(started(&log, 1), ["--resume x"]);
    waits(&shown.workspaces[0].sessions[1], "y");
    let y = shown.workspaces[0].sessions[1].tab_id.clone();
    assert_eq!(shown.not_resumed(&y), Some(("y", Why::Unknown)));
    // Only this one start knows better than the watch.
    assert_eq!(shown.holders_gone, None);
}

#[test]
fn the_report_of_the_move_counts_what_was_resumed_and_what_was_not() {
    let home = Home::new();
    let (bin, log) = fake_claude(&home);
    age(&home.said("x"), 3);
    age(&home.said("y"), 1);
    let (_harness, _, sessions) = open(rusterm(Vec::new()), Some(bin));
    let mut unknown = tab(Some("y"), None);
    unknown.session_name = Some("api-gateway".into());
    let mut failed = tab(Some("w"), None);
    failed.path = Some("/tmp/rusterm-no-such-folder".into());
    let mut shown = rusterm(vec![tab(Some("x"), None), unknown, tab(None, None), failed]);
    shown.holders_gone = Some(std::time::SystemTime::now() - Duration::from_secs(2));
    // The window makes its report while the first tabs start.
    let report = crate::move_in::Report {
        sign_in_again: true,
        ..Default::default()
    };
    shown.start_every_tab(&sessions);
    shown.arrive(&report, true, &sessions);
    let at_first = shown.arrived.clone().unwrap();
    assert_eq!((at_first.tabs, at_first.resumed), (4, 0));
    let pending = std::mem::take(&mut shown.pending_resume);
    shown.resume_confirmed(crate::resume_once::look(pending), &sessions);
    let _ = started(&log, 1);
    let held = shown.workspaces[0].sessions[2].tab_id.clone();
    shown.workspaces[0].sessions[2].waiting_claude_session_id = Some("z".into());
    let state = crate::resume_notice::State::Elsewhere;
    let notice = crate::resume_notice::Notice::new("z", state, &Default::default(), None);
    shown.notices.insert(held, notice);
    // It follows what the tabs do.
    shown.arrived = shown.newer_report(&sessions);
    assert_eq!(shown.newer_report(&sessions), None);
    assert_eq!(
        shown.arrived,
        Some(crate::move_view::Arrived {
            tabs: 4,
            resumed: 1,
            held: 1,
            unknown: vec!["api-gateway".into()],
            sign_in_again: true,
            statistics_lost: true,
            unmerged: None,
        })
    );
}

#[test]
fn the_report_of_the_move_is_in_place_of_the_tabs_until_it_was_seen() {
    let mut shown = rusterm(vec![tab(None, None)]);
    shown.arrived = Some(crate::move_view::Arrived {
        tabs: 1,
        ..Default::default()
    });
    let mut harness = Harness::open(1280., 800., move |wake| {
        crate::app(move || wake.wake(), shown)
    });
    harness.draw();
    let has = |harness: &Harness, id: &str| harness.runtime().dom().by_id(id).is_some();
    assert!(!has(&harness, "workspace-0"));
    harness
        .runtime_mut()
        .activate("move-show")
        .expect("Show my tabs");
    harness.draw();
    assert!(has(&harness, "workspace-0"));
    assert!(!has(&harness, "move-show"));
}

// ----- the tab's own conversation, when the newer one is not free (#217) -------

/// The next window over what `shown` saves, with its tabs resumed.
fn restarted(shown: &Rusterm) -> Rusterm {
    let saved = serde_json::to_string(&shown.saved()).unwrap();
    let saved: Saved = serde_json::from_str(&saved).unwrap();
    let back = Rusterm::restored(&saved, |_| "~".to_owned());
    launched(back.workspaces[0].sessions.clone())
}

/// The conversations that the tabs resume, sorted.
fn resumed_ids(shown: &Rusterm) -> Vec<&str> {
    let tabs = shown.workspaces[0].sessions.iter();
    let mut ids: Vec<_> = tabs
        .filter(|tab| tab.program == Program::Claude)
        .filter_map(|tab| tab.claude_session_id.as_deref())
        .collect();
    ids.sort_unstable();
    ids
}

#[test]
fn of_two_ids_its_own_is_resumed_when_another_tab_has_the_newer_one() {
    let home = Home::new();
    age(&home.said("own"), 3600);
    age(&home.said("x"), 600);
    let has = || tab(Some("x"), None);
    let both_ids = || tab(Some("own"), Some("x"));
    for (tabs, at) in [(vec![has(), both_ids()], 1), (vec![both_ids(), has()], 0)] {
        let mut shown = launched(tabs);
        // Also over a second restart, and a third.
        for start in 1..4 {
            let tab = &shown.workspaces[0].sessions[at];
            assert_eq!(ids(tab), both(Some("own"), Some("x")), "{at} {start}");
            assert_eq!(tab.program, Program::Claude, "{at} {start}");
            assert!(tab.resume_pending, "{at} {start}");
            let other = &shown.workspaces[0].sessions[1 - at];
            assert_eq!(other.claude_session_id.as_deref(), Some("x"));
            assert_eq!(resumed_ids(&shown), ["own", "x"], "{at} {start}");
            shown = restarted(&shown);
        }
    }
}

#[test]
fn of_two_ids_its_own_is_resumed_when_the_newer_one_is_held() {
    let home = Home::new();
    age(&home.said("own"), 3600);
    home.held("x");
    let mut shown = launched(vec![tab(Some("own"), Some("x"))]);
    for start in 1..4 {
        assert_eq!(ids(first(&shown)), both(Some("own"), Some("x")), "{start}");
        assert_eq!(first(&shown).program, Program::Claude, "{start}");
        assert_eq!(resumed_ids(&shown), ["own"], "{start}");
        shown = restarted(&shown);
    }
}

#[test]
fn of_two_ids_its_own_is_resumed_when_the_newer_one_cannot_be_checked() {
    let home = Home::new();
    age(&home.said("own"), 3600);
    // A time in the future is unknown.
    stamp(
        &home.said("x"),
        SystemTime::now() + Duration::from_secs(3600),
    );
    let mut shown = launched(vec![tab(Some("own"), Some("x"))]);
    for start in 1..4 {
        assert_eq!(ids(first(&shown)), both(Some("own"), Some("x")), "{start}");
        assert_eq!(resumed_ids(&shown), ["own"], "{start}");
        assert!(shown.notice(&first(&shown).tab_id).is_none(), "{start}");
        shown = restarted(&shown);
    }
}

#[test]
fn of_two_ids_the_notice_names_the_newer_one_when_none_can_be_checked() {
    let home = Home::new();
    let later = |seconds| SystemTime::now() + Duration::from_secs(seconds);
    stamp(&home.said("own"), later(1800));
    stamp(&home.said("x"), later(3600));
    let shown = launched(vec![tab(Some("own"), Some("x"))]);
    assert_eq!(ids(first(&shown)), both(Some("own"), Some("x")));
    assert!(first(&shown).resume_pending);
    let notice = shown.notice(&first(&shown).tab_id).unwrap();
    assert_eq!(notice.id, "x");
    assert_eq!(notice.command.as_deref(), Some("claude --resume x"));
}

/// The newer one was free at the first look only.
#[test]
fn of_two_ids_its_own_is_resumed_when_the_newer_one_is_still_written() {
    // Its own one was written just now too, or long ago.
    for (written, watched) in [(3600, 1), (30, 2)] {
        let home = Home::new();
        age(&home.said("own"), written);
        let path = home.said("x");
        age(&path, 1);
        let (_harness, _, sessions) = open(rusterm(Vec::new()), Some("/var/empty".into()));
        let mut shown = rusterm(vec![tab(Some("own"), Some("x"))]);
        shown.start_every_tab(&sessions);
        // It writes all the time, so no look has to come at a certain moment.
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ended = Arc::clone(&done);
        let writer = std::thread::spawn(move || {
            let line = format!("{}\n", said("assistant"));
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            while !ended.load(Ordering::SeqCst) {
                file.write_all(line.as_bytes()).unwrap();
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        super::test::WAITS.with(|waits| waits.set(0));
        asked(&mut shown, &sessions);
        done.store(true, Ordering::SeqCst);
        writer.join().unwrap();
        assert_eq!(super::test::WAITS.with(std::cell::Cell::get), watched);
        assert_eq!(ids(first(&shown)), both(Some("own"), Some("x")));
        assert_eq!(resumed_ids(&shown), ["own"]);
        assert!(shown.notice(&first(&shown).tab_id).is_none());
    }
}

#[test]
fn of_two_ids_none_is_resumed_or_lost_when_both_are_held() {
    let home = Home::new();
    age(&home.said("own"), 3600);
    home.held("x");
    let body = r#"{"sessionId":"own"}"#;
    home.process("default", 9002, body, &["claude"], Some("/p"));
    let mut shown = launched(vec![tab(Some("own"), Some("x"))]);
    for start in 1..3 {
        assert_eq!(ids(first(&shown)), both(Some("own"), Some("x")), "{start}");
        assert_eq!(first(&shown).program, Program::Shell, "{start}");
        assert!(first(&shown).resume_pending, "{start}");
        shown = restarted(&shown);
    }
}

/// The user took up x in the tab (#281). The starts after it do not go back
/// and forth between the two.
#[test]
fn of_two_ids_the_starts_after_a_change_agree() {
    // The one that was written last comes back, as at every start.
    for (own, x, comes) in [(3600, 600, "x"), (600, 3600, "own")] {
        let home = Home::new();
        age(&home.said("own"), own);
        age(&home.said("x"), x);
        let shown = rusterm(vec![tab(Some("own"), Some("x"))]);
        let mut shown = after(shown, false, info("x", Some("x")));
        assert_eq!(ids(first(&shown)), both(Some("x"), Some("own")));
        let other = if comes == "x" { "own" } else { "x" };
        for start in 1..4 {
            shown = restarted(&shown);
            let now = ids(first(&shown));
            assert_eq!(now, both(Some(comes), Some(other)), "{start}");
            assert_eq!(resumed_ids(&shown), [comes], "{start}");
        }
    }
}

/// `tab send` leaves a text at the prompt while the transcript is watched. The
/// resume line would be run together with it.
#[test]
fn a_text_that_is_sent_while_the_conversation_is_watched_stops_the_line() {
    use crate::resume_once::{Found, Look, Pending};
    use crate::terminal::{Prompt, SpawnOptions, Terminal};
    use crate::transport::{InProcessTransport, SessionTransport};
    let home = Home::new();
    // Written just now, so it is watched.
    age(&home.said("x"), 1);
    // A shell with an empty prompt, as a line editor marks it.
    let script = r"stty -icanon -echo; printf '$ \033]133;B\007\033[?2004h'; read line";
    let mut options = SpawnOptions::new("/bin/sh", "/tmp");
    options.args = vec!["-c".into(), script.into()];
    let terminal = Terminal::spawn(options, || {}).unwrap();
    let shell = Arc::new(InProcessTransport::new(terminal));
    let deadline = Instant::now() + Duration::from_secs(20);
    while shell.prompt() != Prompt::Ready {
        assert!(Instant::now() < deadline, "{:?}", shell.prompt());
        std::thread::sleep(Duration::from_millis(20));
    }
    let shown = rusterm(vec![tab(Some("x"), None)]);
    let pending = Pending {
        tab_id: first(&shown).tab_id.clone(),
        live: 1,
        binding: shown.profile.binding(),
        places: crate::resume_guard::Places::current(),
        input_seq: shell.user_input_seq(),
        user_keys: shell.user_keys(),
        seen: Some("x".to_owned()),
        look: Look::First {
            tab: Box::new(first(&shown).clone()),
            held: Default::default(),
            gone: None,
            left: Some(shell.clone()),
        },
    };
    let sender = Arc::clone(&shell);
    let sent = std::thread::spawn(move || {
        std::thread::sleep(WATCH / 4);
        sender.send_control_input("make", false).unwrap();
    });
    super::test::WAITS.with(|waits| waits.set(0));
    let found = crate::resume_once::look(vec![pending]);
    sent.join().unwrap();
    assert_eq!(super::test::WAITS.with(std::cell::Cell::get), 1);
    assert_eq!(shell.prompt(), Prompt::Typed);
    assert!(matches!(found[0].1, Found::InUse), "typed after `make`");
}

/// The same when its own conversation comes in place of the newer one.
#[test]
fn a_text_that_is_sent_meanwhile_stops_the_line_of_the_own_conversation() {
    use crate::resume_once::{Found, Look, Pending};
    use crate::terminal::{Prompt, SpawnOptions, Terminal};
    use crate::transport::{InProcessTransport, SessionTransport};
    let home = Home::new();
    age(&home.said("own"), 3600);
    let path = home.said("x");
    age(&path, 1);
    let script = r"stty -icanon -echo; printf '$ \033]133;B\007\033[?2004h'; read line";
    let mut options = SpawnOptions::new("/bin/sh", "/tmp");
    options.args = vec!["-c".into(), script.into()];
    let shell = Terminal::spawn(options, || {}).unwrap();
    let shell = Arc::new(InProcessTransport::new(shell));
    let deadline = Instant::now() + Duration::from_secs(20);
    while shell.prompt() != Prompt::Ready {
        assert!(Instant::now() < deadline, "{:?}", shell.prompt());
        std::thread::sleep(Duration::from_millis(20));
    }
    let two = tab(Some("own"), Some("x"));
    let pending = Pending {
        tab_id: two.tab_id.clone(),
        live: 1,
        binding: Default::default(),
        places: crate::resume_guard::Places::current(),
        input_seq: shell.user_input_seq(),
        user_keys: shell.user_keys(),
        seen: Some("own".to_owned()),
        look: Look::First {
            tab: Box::new(two),
            held: Default::default(),
            gone: None,
            left: Some(shell.clone()),
        },
    };
    let sender = Arc::clone(&shell);
    let sent = std::thread::spawn(move || {
        std::thread::sleep(WATCH / 4);
        append(&path, &said("assistant"));
        sender.send_control_input("make", false).unwrap();
    });
    let found = crate::resume_once::look(vec![pending]);
    sent.join().unwrap();
    assert_eq!(shell.prompt(), Prompt::Typed);
    assert!(matches!(found[0].1, Found::InUse), "typed after `make`");
}
