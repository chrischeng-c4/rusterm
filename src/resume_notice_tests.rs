//! The notice in a tab whose conversation was not resumed (docs/rename.md
//! 5.1). Every folder and process is made up.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use surface_app::Runtime;
use surface_wgpu::TextSystem;
use weave_desktop::testing::Harness;
use weave_desktop::{action, WeaveApp};

use super::*;
use crate::home::Alone;
use crate::profiles::{AuthSource, Binding, DEFAULT};
use crate::resume_guard::tests::{both, fake_claude, first, ids, open, rusterm, said, tab, Home};
use crate::resume_guard::tests::{moved, PROFILE};
use crate::resume_guard::Guard;
use crate::terminal::Prompt;
use crate::{Program, Rusterm, Shared};

const JOB: &str = r#"{"sessionId":"x","kind":"bg","jobId":"j1"}"#;

fn binding(profile: &str) -> Binding {
    Binding {
        profile_id: profile.to_owned(),
        auth_source: AuthSource::Native,
    }
}

/// What the notice of the conversation `id` says.
fn notice_of(home: &Home, profile: &str, id: &str) -> Notice {
    let places = home.places();
    let mut guard = Guard::of(&places, profile);
    let answer = guard.ask(id);
    let state = guard.state(&answer);
    Notice::new(id, state, &binding(profile), places.home.as_deref())
}

fn unknown(id: &str) -> State {
    State::Unknown {
        end: Some(id.to_owned()),
    }
}

fn text(notice: &Notice) -> String {
    notice.text(None)
}

// ----- who has it, and what to run ---------------------------------------------

#[test]
fn a_held_conversation_shows_the_attach_command() {
    let home = Home::new();
    home.said("x");
    home.process("default", 9001, JOB, &["claude"], Some("/p"));
    let notice = notice_of(&home, DEFAULT, "x");
    assert_eq!(
        notice.title(),
        "This tab’s Claude conversation still runs in the background"
    );
    assert_eq!(
        text(&notice),
        "It was not opened a second time. To open it here, run: claude attach j1"
    );
    assert_eq!(notice.command.as_deref(), Some("claude attach j1"));
    // Also when the job was started from the conversation, or went on from it.
    let other = r#"{"sessionId":"other","kind":"bg","jobId":"j2"}"#;
    let args = ["claude", "--resume", "x"];
    home.process("default", 9001, other, &args, Some("/p"));
    let notice = notice_of(&home, DEFAULT, "x");
    assert_eq!(notice.command.as_deref(), Some("claude attach j2"));
}

#[test]
fn a_job_of_a_profile_names_its_folder() {
    let home = Home::new();
    // The job runs in the old folder of the profile, or in the default one.
    for (folder, shown) in [
        (".rusterm", format!("~/.rusterm/profiles/{PROFILE}/claude")),
        (".rusterm", format!("~/.rusterm/profiles/{PROFILE}/claude")),
        ("default", "~/.claude".to_owned()),
    ] {
        home.write(folder, "x", &[said("user")]);
        home.process(folder, 9001, JOB, &["claude"], Some("/p"));
        let notice = notice_of(&home, PROFILE, "x");
        assert_eq!(
            notice.command,
            Some(format!("CLAUDE_CONFIG_DIR={shown} claude attach j1"))
        );
        let file = home.config(folder).join("sessions/9001.json");
        fs::remove_file(file).unwrap();
    }
}

#[test]
fn a_holder_that_is_no_job_is_not_called_background() {
    let home = Home::new();
    home.held("x");
    let notice = notice_of(&home, DEFAULT, "x");
    assert_eq!(
        notice.title(),
        "This tab’s Claude conversation is still open somewhere else"
    );
    assert_eq!(
        text(&notice),
        "It was not opened a second time. Close it there, then check again."
    );
    assert_eq!(notice.command, None);
    // A `claude` that has no session file yet.
    home.processes.0.lock().unwrap().clear();
    home.running(9002, &["claude", "--resume", "x"], Some("/p"));
    assert_eq!(notice_of(&home, DEFAULT, "x").state, State::Elsewhere);
}

#[test]
fn an_unknown_conversation_names_the_command_and_the_risk() {
    let home = Home::new();
    home.said("x");
    unsure_beside(&home);
    let notice = notice_of(&home, DEFAULT, "x");
    assert_eq!(
        notice.title(),
        "This tab’s Claude conversation was not resumed"
    );
    let app = crate::names::APP;
    assert_eq!(
        text(&notice),
        format!(
            "{app} could not tell whether it still runs. Only if you are sure that it has \
             ended, run: claude --resume x"
        )
    );
    home.write(".rusterm", "x", &[said("user")]);
    assert_eq!(
        notice_of(&home, PROFILE, "x").command,
        Some(format!(
            "CLAUDE_CONFIG_DIR=~/.{}/profiles/{PROFILE}/claude claude --resume x",
            crate::names::CLI
        ))
    );
}

#[test]
fn an_unsafe_id_gives_no_command() {
    let home = Home::new();
    home.said("x");
    for job in ["-rf", "a b", "a;b", "$(a)", ""] {
        let body = serde_json::json!({ "sessionId": "x", "kind": "bg", "jobId": job });
        home.process("default", 9001, &body.to_string(), &["claude"], Some("/p"));
        let notice = notice_of(&home, DEFAULT, "x");
        assert_eq!(notice.command, None, "{job}");
        assert_eq!(text(&notice), "It was not opened a second time.", "{job}");
    }
    let notice = Notice::new("-x", unknown("-x"), &binding(DEFAULT), None);
    assert_eq!(notice.command, None);
    let app = crate::names::APP;
    assert_eq!(
        text(&notice),
        format!("{app} could not tell whether it still runs.")
    );
}

#[test]
fn a_folder_is_quoted_where_the_shell_needs_it() {
    let home = Some(Path::new("/h"));
    for (folder, written) in [
        ("/h/.claude", "~/.claude"),
        ("/h/a b/claude", "~/'a b'/claude"),
        ("/h/it's/claude", r"~/'it'\''s'/claude"),
        ("/h/~x", "~/'~x'"),
        ("/other/$a/claude", "/other/'$a'/claude"),
        ("/hh/claude", "/hh/claude"),
    ] {
        assert_eq!(for_the_shell(Path::new(folder), home), written);
    }
}

/// The copied line, run by each shell with a stand-in for `claude`.
#[test]
fn the_copied_line_reaches_claude_with_the_whole_folder() {
    use std::process::{Command, Stdio};
    let mut shells = vec![PathBuf::from("/bin/zsh"), PathBuf::from("/bin/bash")];
    let rush = crate::home::of_the_user().join(".local/bin/rush");
    if rush.is_file() {
        shells.push(rush);
    } else {
        eprintln!("without rush");
    }
    let base = Home::new();
    for name in ["plain", "it's a b"] {
        let home = base.root.join(name);
        let bin = base.root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&home).unwrap();
        let claude = bin.join("claude");
        let script = "#!/bin/sh\nprintf '%s|%s' \"$CLAUDE_CONFIG_DIR\" \"$*\"\n";
        fs::write(&claude, script).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(&claude, mode).unwrap();
        // The special part is below the home folder, and above it.
        for config in [
            home.join(".rusterm/profiles/p/claude"),
            home.join("it's a b/claude"),
        ] {
            let state = State::Job {
                job: "j1".into(),
                config: config.clone(),
            };
            let line = Notice::new("x", state, &binding(PROFILE), Some(&home)).command;
            for shell in &shells {
                let out = Command::new(shell)
                    .args(["-c", line.as_deref().unwrap()])
                    .alone()
                    .env("HOME", &home)
                    .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                    .stdin(Stdio::null())
                    .output()
                    .unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout),
                    format!("{}|attach j1", config.display()),
                    "{line:?} in {}: {}",
                    shell.display(),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
    }
}

// ----- the bar -------------------------------------------------------------------

/// A change that the window did not make itself is seen at a wake only.
fn redraw(window: &mut Harness) {
    window.runtime_mut().wake().expect("a view");
    window.draw();
}

fn has(window: &Harness, id: &str) -> bool {
    window.runtime().dom().by_id(id).is_some()
}

fn is_on(window: &Harness, id: &str) -> bool {
    let dom = window.runtime().dom();
    dom.by_id(id)
        .is_some_and(|node| !dom.get(node).unwrap().is_disabled())
}

fn words(window: &Harness) -> String {
    let dom = window.runtime().dom();
    let mut all = String::new();
    let mut left: Vec<_> = dom.by_id("resume-notice").into_iter().collect();
    while let Some(id) = left.pop() {
        all.push_str(dom.get(id).unwrap().name());
        all.push('\n');
        left.extend(dom.children(id));
    }
    all
}

fn press(window: &mut Harness, id: &str) {
    redraw(window);
    window.runtime_mut().activate(id).expect(id);
    redraw(window);
}

/// A shell at a marked prompt that notes what is typed.
fn prompt_shell(home: &Home) -> (PathBuf, PathBuf) {
    let (bin, log) = fake_claude(home);
    let prompt = format!(
        "stty raw -echo\nprintf '\\033]133;A\\007$ \\033]133;B\\007\\033[?2004h'\n\
         exec cat >> {}\n",
        log.display()
    );
    fs::write(bin.join("prompt.sh"), prompt).unwrap();
    (bin, log)
}

/// A window that started with these tabs.
fn window(home: &Home, tabs: Vec<crate::Session>) -> (Harness, Shared, Rc<Sessions>, PathBuf) {
    let (bin, log) = prompt_shell(home);
    let (mut harness, state, sessions) = open(rusterm(tabs), Some(bin));
    state.1.update(|h| h.resume_every_tab(&sessions));
    redraw(&mut harness);
    (harness, state, sessions, log)
}

fn at_prompt(state: Shared, sessions: &Sessions, tab: usize) {
    let id = state.0.with(|h| h.workspaces[0].sessions[tab].live);
    let live = sessions.live(id.unwrap()).unwrap();
    let until = Instant::now() + Duration::from_secs(60);
    while live.transport().prompt() != Prompt::Ready {
        assert!(Instant::now() < until, "{:?}", live.transport().prompt());
        std::thread::sleep(Duration::from_millis(20));
    }
    set_prompt(state, tab, Prompt::Ready);
}

/// What the thread that watches the shown tab would tell.
fn set_prompt(state: Shared, tab: usize, prompt: Prompt) {
    state.1.update(|h| {
        let id = h.workspaces[0].sessions[tab].tab_id.clone();
        let facts = crate::start_claude::Facts {
            prompt,
            worktree: None,
            recent: Vec::new(),
        };
        h.shell_panel.facts.insert(id, facts);
    });
}

fn typed(log: &Path) -> String {
    fs::read_to_string(log).unwrap_or_default()
}

fn wait_typed(log: &Path, line: &str) {
    let until = Instant::now() + Duration::from_secs(60);
    while !typed(log).contains(line) {
        assert!(Instant::now() < until, "{:?}", typed(log));
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn an_unknown_conversation_has_no_resume_button() {
    let home = Home::new();
    home.said("x");
    unsure_beside(&home);
    let (window, ..) = window(&home, vec![tab(Some("x"), None)]);
    assert!(has(&window, "resume-notice"));
    assert!(is_on(&window, "resume-copy") && is_on(&window, "resume-check"));
    assert!(!has(&window, "resume-now"));
    assert!(words(&window).contains("Dismiss notice"));
}

#[test]
fn a_tab_without_such_a_conversation_has_no_notice() {
    let home = Home::new();
    home.said("x");
    let (window, ..) = window(&home, vec![tab(Some("x"), None), tab(None, None)]);
    assert!(!has(&window, "resume-notice"));
}

#[test]
fn a_check_types_nothing_and_says_when_nothing_changed() {
    let home = Home::new();
    home.held("x");
    let (mut window, state, sessions, log) = window(&home, vec![tab(Some("x"), None)]);
    assert!(!words(&window).contains("Last checked"));
    press(&mut window, "resume-check");
    let said = words(&window);
    let at = said.split("Last checked at ").nth(1).expect(&said);
    let time: Vec<char> = at.chars().take(6).collect();
    assert!(time[2] == ':' && time[5] == '.', "{said}");
    // It ended: the button comes, and nothing is typed for the check.
    home.processes.0.lock().unwrap().clear();
    at_prompt(state, &sessions, 0);
    press(&mut window, "resume-check");
    assert!(words(&window).contains("This tab’s Claude conversation can be resumed"));
    assert!(words(&window).contains("It no longer runs anywhere else."));
    assert!(!words(&window).contains("Last checked"));
    assert!(is_on(&window, "resume-now"));
    assert!(!has(&window, "resume-check") && !has(&window, "resume-copy"));
    assert_eq!(typed(&log), "");
    assert_eq!(state.0.with(|h| ids(first(h))), both(None, Some("x")));
}

#[test]
fn resume_asks_the_guard_again() {
    let home = Home::new();
    home.held("x");
    let (mut window, state, sessions, log) = window(&home, vec![tab(Some("x"), None)]);
    at_prompt(state, &sessions, 0);
    home.processes.0.lock().unwrap().clear();
    press(&mut window, "resume-check");
    // Somebody opened it since.
    home.held("x");
    press(&mut window, "resume-now");
    assert!(words(&window).contains("is still open somewhere else"));
    assert_eq!(typed(&log), "");
    home.processes.0.lock().unwrap().clear();
    press(&mut window, "resume-check");
    press(&mut window, "resume-now");
    wait_typed(&log, "claude --resume x\r");
    assert!(!has(&window, "resume-notice"));
    let tab = state.0.with(|h| first(h).clone());
    assert_eq!(ids(&tab), both(Some("x"), Some("x")));
    assert!(tab.program == Program::Claude && tab.resume_pending);
}

/// The level of another conversation of the tab is not used (#384).
#[test]
fn the_start_resumes_with_the_effort_of_the_conversation() {
    for (efforts, line) in [
        (&[("x", "medium")][..], "claude --resume x --effort medium"),
        (&[("z", "max")][..], "claude --resume x"),
        (&[][..], "claude --resume x"),
    ] {
        let home = Home::new();
        home.said("x");
        let mut tab = tab(Some("x"), None);
        for (id, word) in efforts {
            tab.efforts.insert((*id).to_owned(), (*word).to_owned());
        }
        let (_window, _state, _sessions, log) = window(&home, vec![tab]);
        // The whole line, up to its end: a shell that is not yet raw makes a
        // newline of the Enter.
        let until = Instant::now() + Duration::from_secs(60);
        while !typed(&log).ends_with(['\r', '\n']) {
            assert!(Instant::now() < until, "{:?}", typed(&log));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(typed(&log).trim_end(), line);
    }
}

#[test]
fn the_button_resumes_with_the_effort_of_the_conversation() {
    let home = Home::new();
    home.held("x");
    let mut tab = tab(Some("x"), None);
    tab.efforts.insert("x".to_owned(), "low".to_owned());
    let (mut window, state, sessions, log) = window(&home, vec![tab]);
    at_prompt(state, &sessions, 0);
    home.processes.0.lock().unwrap().clear();
    press(&mut window, "resume-check");
    press(&mut window, "resume-now");
    wait_typed(&log, "claude --resume x --effort low\r");
}

/// A conversation that moved goes on under another id and keeps its level.
#[test]
fn a_moved_conversation_keeps_its_effort_at_the_start() {
    let home = Home::new();
    home.moved("x", "y");
    home.said("y");
    let mut tab = tab(Some("x"), None);
    tab.efforts.insert("x".to_owned(), "low".to_owned());
    let (_window, state, _sessions, log) = window(&home, vec![tab]);
    wait_typed(&log, "claude --resume y --effort low");
    let saved = state
        .0
        .with(|h| h.saved().active.workspaces[0].tabs[0].clone());
    assert_eq!(
        saved.claude_efforts.get("y").map(String::as_str),
        Some("low")
    );
}

#[test]
fn a_moved_conversation_keeps_its_effort_after_a_press() {
    for kind in [Kind::Resume, Kind::Listed] {
        let home = Home::new();
        home.moved("x", "y");
        home.said("y");
        let mut tab = tab(None, None);
        tab.waiting_claude_session_id = Some("x".to_owned());
        tab.efforts.insert("x".to_owned(), "low".to_owned());
        let mut shown = rusterm(vec![tab]);
        let id = shown.workspaces[0].sessions[0].tab_id.clone();
        let (end, line) = shown.click(&id, "x").unwrap().line().unwrap();
        assert_eq!(
            (end.as_str(), line.as_str()),
            ("y", "claude --resume y --effort low")
        );
        shown.note(&id, "x", State::Free, &binding(DEFAULT));
        shown.told(Told {
            kind,
            tab_id: id,
            id: "x".to_owned(),
            live: None,
            outcome: Outcome::Typed(end),
        });
        let efforts = &shown.workspaces[0].sessions[0].efforts;
        assert_eq!(efforts.get("y").map(String::as_str), Some("low"));
    }
}

#[test]
fn resume_is_off_while_the_prompt_is_not_empty() {
    let home = Home::new();
    home.held("x");
    let (mut window, state, _sessions, log) = window(&home, vec![tab(Some("x"), None)]);
    home.processes.0.lock().unwrap().clear();
    press(&mut window, "resume-check");
    for (prompt, reason) in [
        (
            Prompt::Typed,
            "something is typed at the prompt; press Enter or Ctrl+C",
        ),
        (Prompt::Busy, "a program is running in this tab"),
    ] {
        set_prompt(state, 0, prompt);
        redraw(&mut window);
        assert!(!is_on(&window, "resume-now"));
        let text = format!("It no longer runs anywhere else. Resume is off: {reason}.");
        assert!(words(&window).contains(&text), "{}", words(&window));
    }
    assert_eq!(typed(&log), "");
}

/// Both checks could say "free" before either `claude` runs.
#[test]
fn two_tabs_that_resume_one_conversation_type_it_once() {
    let home = Home::new();
    home.moved("x", "y");
    home.said("y");
    let mut shown = rusterm(vec![tab(None, None), tab(None, None)]);
    let tabs: Vec<String> = shown.workspaces[0]
        .sessions
        .iter()
        .map(|tab| tab.tab_id.clone())
        .collect();
    shown.workspaces[0].sessions[0].waiting_claude_session_id = Some("x".into());
    shown.workspaces[0].sessions[1].waiting_claude_session_id = Some("y".into());
    let first = shown.click(&tabs[0], "x").unwrap();
    let second = shown.click(&tabs[1], "y").unwrap();
    // The guard of the second one asked before the first was typed.
    let (end, _) = first.line().unwrap();
    let (also, _) = second.line().unwrap();
    assert_eq!((end.as_str(), also.as_str()), ("y", "y"));
    assert!(first.typed.reserve(&end, &tabs[0]).is_some());
    assert!(second.typed.reserve(&also, &tabs[1]).is_none());
    // The same tab may try again, and one that did not type gives it back.
    assert!(first.typed.reserve(&end, &tabs[0]).is_some());
    first.typed.release(&end);
    assert!(second.typed.reserve(&also, &tabs[1]).is_some());
}

#[test]
fn a_resume_that_another_tab_just_typed_is_refused_with_the_notice() {
    let home = Home::new();
    home.held("x");
    let (mut window, state, sessions, log) = window(&home, vec![tab(Some("x"), None)]);
    at_prompt(state, &sessions, 0);
    home.processes.0.lock().unwrap().clear();
    press(&mut window, "resume-check");
    state
        .0
        .with(|h| assert!(h.typed.reserve("x", "another tab").is_some()));
    press(&mut window, "resume-now");
    assert!(words(&window).contains("is still open somewhere else"));
    assert_eq!(typed(&log), "");
}

#[test]
fn a_check_leaves_a_tab_that_runs_a_program_as_it_is() {
    let home = Home::new();
    home.held("x");
    let (_window, state, sessions, _) = window(&home, vec![tab(Some("x"), None)]);
    let id = state.0.with(|h| first(h).tab_id.clone());
    state.1.update(|h| {
        let tab = &mut h.workspaces[0].sessions[0];
        tab.program = Program::Codex;
        tab.status = crate::Status::Running;
    });
    let before = state.0.with(|h| first(h).clone());
    for held in [true, false] {
        if !held {
            home.processes.0.lock().unwrap().clear();
        }
        state.1.update(|h| assert!(h.check_again(&id, &sessions)));
        let after = state.0.with(|h| first(h).clone());
        assert_eq!(format!("{after:?}"), format!("{before:?}"));
    }
    state.1.update(|h| assert!(h.resume_again(&id, &sessions)));
    let after = state.0.with(|h| first(h).clone());
    assert_eq!(after.program, Program::Codex);
}

#[test]
fn a_dismissed_notice_comes_back_at_the_next_start() {
    let home = Home::new();
    home.held("x");
    let (mut window, state, ..) = window(&home, vec![tab(Some("x"), None)]);
    press(&mut window, "resume-notice-dismiss");
    assert!(!has(&window, "resume-notice"));
    let saved = state.0.with(Rusterm::saved);
    let again = Rusterm::restored(&saved, |path| path.display().to_string());
    let (bin, _) = prompt_shell(&home);
    let (mut window, state, sessions) = open(again, Some(bin));
    state.1.update(|h| h.resume_every_tab(&sessions));
    redraw(&mut window);
    assert!(has(&window, "resume-notice"));
}

#[test]
fn the_notice_goes_when_the_conversation_is_taken_up() {
    let seen = |id: &str, resumed: Option<&str>| crate::claude_session::ClaudeSessionInfo {
        id: id.to_owned(),
        name: None,
        resumed: resumed.map(str::to_owned),
        derived: false,
        auto: false,
        inner: false,
    };
    // In a profile that is not signed in the id stays, and the notice goes.
    for profile in [DEFAULT, PROFILE] {
        let home = Home::new();
        home.held("x");
        let (mut window, state, ..) = window(&home, vec![tab(Some("x"), None)]);
        // Only now: a shell of a profile makes a folder in the real home folder.
        state.1.update(|h| h.profile.id = profile.to_owned());
        redraw(&mut window);
        assert!(has(&window, "resume-notice"));
        let live = state.0.with(|h| first(h).live).unwrap();
        // Another Claude in the tab is not this conversation.
        for (info, there) in [(seen("other", None), true), (seen("x", None), false)] {
            state
                .1
                .update(|h| h.session_changed(live, None, None, Some(&info), false));
            redraw(&mut window);
            assert_eq!(has(&window, "resume-notice"), there, "{profile} {info:?}");
        }
    }
}

#[test]
fn a_reattached_waiting_tab_shows_the_notice() {
    let home = Home::new();
    home.said("free");
    home.held("x");
    let mut tabs = vec![tab(None, Some("x")), tab(None, Some("free"))];
    let (bin, _) = prompt_shell(&home);
    let (mut window, state, sessions) = open(rusterm(Vec::new()), Some(bin));
    // Their shells run on.
    for tab in &mut tabs {
        let started = sessions.start_in(&tab.tab_id, None, Some("home"), true, &binding(DEFAULT));
        tab.live = started.live;
    }
    state.1.update(|h| {
        *h = rusterm(tabs);
        h.resume_every_tab(&sessions);
    });
    redraw(&mut window);
    assert!(words(&window).contains("is still open somewhere else"));
    state.1.update(|h| h.workspaces[0].selected = 1);
    redraw(&mut window);
    assert!(words(&window).contains("can be resumed"));
}

/// A window over a tab whose shell runs on.
fn reattached(home: &Home, mut tab: crate::Session) -> (Harness, Shared, Rc<Sessions>) {
    let (bin, _) = prompt_shell(home);
    let (mut window, state, sessions) = open(rusterm(Vec::new()), Some(bin));
    let started = sessions.start_in(&tab.tab_id, None, Some("home"), true, &binding(DEFAULT));
    tab.live = started.live;
    state.1.update(|h| {
        *h = rusterm(vec![tab]);
        h.resume_every_tab(&sessions);
    });
    redraw(&mut window);
    (window, state, sessions)
}

/// Its Claude was seen in it, so nothing is over its terminal (#257).
#[test]
fn a_reattached_tab_whose_own_claude_runs_has_no_notice() {
    for recent in [false, true] {
        let home = Home::new();
        home.said("own");
        if recent {
            // It is watched first, and its notice would come after that.
            crate::resume_guard::tests::age(&home.said("x"), 1);
        } else {
            home.held("x");
        }
        let (window, state, _sessions) = reattached(&home, tab(Some("own"), Some("x")));
        assert!(!has(&window, "resume-notice"), "{recent}");
        let kept = state.0.with(|h| ids(first(h)));
        assert_eq!(kept, both(Some("own"), Some("x")), "{recent}");
    }
}

/// Neither runs in the tab, until the user resumes its own one there.
#[test]
fn the_notice_goes_when_the_own_conversation_of_the_tab_comes_up() {
    let report = crate::terminal::ProgramStatus {
        state: crate::terminal::State::Working,
        app: Some("claude-code".to_owned()),
        kind: None,
        title: None,
        message: None,
        progress: None,
        subtasks: 0,
        job: None,
    };
    for reports_first in [false, true] {
        let home = Home::new();
        crate::resume_guard::tests::age(&home.said("own"), 3600);
        home.held("x");
        let body = r#"{"sessionId":"own"}"#;
        home.process("default", 9002, body, &["claude"], Some("/p"));
        let (mut window, state, ..) = window(&home, vec![tab(Some("own"), Some("x"))]);
        let live = state.0.with(|h| first(h).live).unwrap();
        assert!(has(&window, "resume-notice"), "{reports_first}");
        let report = reports_first.then_some(&report);
        if reports_first {
            state
                .1
                .update(|h| h.session_changed(live, None, report, None, false));
        }
        let info = seen("own");
        let outdated = |h: &Rusterm| h.is_outdated(live, None, report, Some(&info));
        assert!(state.0.with(outdated), "{reports_first}");
        state
            .1
            .update(|h| h.session_changed(live, None, report, Some(&info), false));
        redraw(&mut window);
        assert!(!has(&window, "resume-notice"), "{reports_first}");
        assert!(!state.0.with(outdated), "{reports_first}");
        let kept = state.0.with(|h| ids(first(h)));
        assert_eq!(kept, both(Some("own"), Some("x")), "{reports_first}");
    }
}

/// Also not after a restart of the window (#281).
#[test]
fn a_tab_that_took_up_its_second_conversation_has_no_notice_about_the_first() {
    let home = Home::new();
    crate::resume_guard::tests::age(&home.said("own"), 3600);
    home.held("x");
    let body = r#"{"sessionId":"own"}"#;
    home.process("default", 9002, body, &["claude"], Some("/p"));
    let (mut window, state, ..) = window(&home, vec![tab(Some("own"), Some("x"))]);
    let live = state.0.with(|h| first(h).live).unwrap();
    let info = seen("x");
    state
        .1
        .update(|h| h.session_changed(live, None, None, Some(&info), false));
    redraw(&mut window);
    assert!(!has(&window, "resume-notice"));
    let now = state.0.with(|h| first(h).clone());
    assert_eq!(ids(&now), both(Some("x"), Some("own")));
    let saved = state.0.with(Rusterm::saved);
    let again = Rusterm::restored(&saved, |path| path.display().to_string());
    let (window, state, _sessions) = reattached(&home, first(&again).clone());
    assert!(!has(&window, "resume-notice"));
    let kept = state.0.with(|h| ids(first(h)));
    assert_eq!(kept, both(Some("x"), Some("own")));
}

/// "Resume" of the notice, whose Claude then ends at the sign-in.
#[test]
fn a_resume_of_the_notice_loses_no_id_before_the_sign_in() {
    let home = Home::new();
    home.said("own");
    home.said("x");
    for (id, other) in [("x", "own"), ("own", "x")] {
        let mut two = tab(Some("own"), Some("x"));
        two.live = Some(1);
        let tab_id = two.tab_id.clone();
        let mut shown = rusterm(vec![two]);
        shown.profile.id = PROFILE.to_owned();
        shown.resumes(&tab_id, id, id.to_owned());
        shown.session_changed(1, None, None, Some(&seen(id)), false);
        assert_eq!(ids(first(&shown)), both(Some(id), Some(other)));
        shown.session_changed(1, None, None, None, false);
        assert_eq!(ids(first(&shown)), both(Some(other), Some(id)));
    }
}

/// A `claude --resume` of this conversation.
fn seen(id: &str) -> crate::claude_session::ClaudeSessionInfo {
    crate::claude_session::ClaudeSessionInfo {
        id: id.to_owned(),
        name: None,
        resumed: Some(id.to_owned()),
        derived: false,
        auto: false,
        inner: false,
    }
}

#[test]
fn a_conversation_written_just_now_is_watched_before_it_is_called_free() {
    let home = Home::new();
    crate::resume_guard::tests::age(&home.said("x"), 1);
    let mut waiting = tab(None, Some("x"));
    let (bin, _) = prompt_shell(&home);
    let (mut window, state, sessions) = open(rusterm(Vec::new()), Some(bin));
    let started = sessions.start_in(&waiting.tab_id, None, Some("home"), true, &binding(DEFAULT));
    waiting.live = started.live;
    let clock = Instant::now();
    state.1.update(|h| {
        *h = rusterm(vec![waiting]);
        h.resume_every_tab(&sessions);
    });
    redraw(&mut window);
    assert!(clock.elapsed() >= crate::resume_guard::WATCH);
    assert!(words(&window).contains("can be resumed"));
}

#[test]
fn a_refused_resume_in_the_inspector_shows_the_notice() {
    let home = Home::new();
    let (mut window, state, sessions, log) = window(&home, vec![tab(None, None)]);
    let id = state.0.with(|h| first(h).tab_id.clone());
    // Its shell runs only once it is shown.
    state.1.update(|h| h.start_shown(&sessions));
    at_prompt(state, &sessions, 0);
    home.held("x");
    state.1.update(|h| h.resume_listed(&id, "x", &sessions));
    redraw(&mut window);
    assert!(words(&window).contains("is still open somewhere else"));
    // The tab waits for nothing: the next start does not resume it there.
    assert_eq!(state.0.with(|h| ids(first(h))), both(None, None));
    assert_eq!(typed(&log), "");
    home.processes.0.lock().unwrap().clear();
    press(&mut window, "resume-check");
    press(&mut window, "resume-now");
    wait_typed(&log, "claude --resume x\r");
    assert!(!has(&window, "resume-notice"));
}

#[test]
fn a_command_is_copied_as_it_is_shown() {
    let home = Home::new();
    home.said("x");
    home.process("default", 9001, JOB, &["claude"], Some("/p"));
    let (mut window, _, sessions, _) = window(&home, vec![tab(Some("x"), None)]);
    press(&mut window, "resume-copy");
    assert_eq!(sessions.copied().as_deref(), Some("claude attach j1"));
    assert!(words(&window).contains("run: claude attach j1"));
}

/// The conversation went on under another id while the notice stood (#281).
#[test]
fn a_command_that_has_gone_on_is_not_copied() {
    let home = Home::new();
    home.said("x");
    unsure_beside(&home);
    let (mut window, _, sessions, _) = window(&home, vec![tab(Some("x"), None)]);
    assert!(words(&window).contains("run: claude --resume x"));
    home.moved("x", "y");
    home.said("y");
    press(&mut window, "resume-copy");
    wait_copied(&sessions, "claude --resume y");
    redraw(&mut window);
    assert!(words(&window).contains("run: claude --resume y"));
}

/// Where it went on cannot be told: nothing is copied, and no command stays.
#[test]
fn a_command_whose_end_cannot_be_told_is_not_copied() {
    let home = Home::new();
    home.said("x");
    unsure_beside(&home);
    let (mut window, _, sessions, _) = window(&home, vec![tab(Some("x"), None)]);
    let broken = r#"{"type":"continued-in"}"#.to_owned();
    home.write("default", "x", &[said("user"), broken]);
    press(&mut window, "resume-copy");
    let until = Instant::now() + Duration::from_secs(20);
    while words(&window).contains("claude --resume") {
        assert!(Instant::now() < until, "{}", words(&window));
        redraw(&mut window);
    }
    assert_eq!(sessions.copied(), None);
}

/// The text is written off the thread of the window.
fn wait_copied(sessions: &Sessions, text: &str) {
    let until = Instant::now() + Duration::from_secs(20);
    while sessions.copied().as_deref() != Some(text) {
        assert!(Instant::now() < until, "{:?}", sessions.copied());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// With the real fonts: the harness has cells in place of letters.
#[test]
fn a_long_command_wraps() {
    let home = PathBuf::from("/h");
    let config = home.join(format!(".rusterm/profiles/{PROFILE}/claude"));
    let job = State::Job {
        job: "0123abcd-0123-4567-89ab-0123456789ab".into(),
        config,
    };
    let mut fonts = TextSystem::default();
    for font in crate::fonts() {
        fonts.add_font(font);
    }
    let mut heights = Vec::new();
    // The terminal of a window of 1280, of 900 and of a very narrow one.
    for width in [1000., 620., 360.] {
        for state in [job.clone(), unknown("x"), State::Elsewhere, State::Free] {
            let mut notice = Notice::new("x", state, &binding(PROFILE), Some(&home));
            notice.checked = Some("14:32".into());
            let app = WeaveApp::new(
                || {},
                move |_| {
                    let notice = notice.clone();
                    move || {
                        let bar = bar(&notice, Some("the prompt is not ready"), &|_| action(|| {}));
                        pane(width, bar)
                    }
                },
            );
            let mut runtime = Runtime::new(app).expect("a window");
            runtime.set_viewport(width, 600.).expect("a view");
            for _ in 0..4 {
                runtime
                    .render_extended(width, 600., &mut fonts)
                    .expect("a frame");
            }
            let wrong = crate::move_view_tests::unreadable(&runtime, &mut fonts, true);
            assert!(wrong.is_empty(), "{width}: {}", wrong.join("\n"));
            let dom = runtime.dom();
            let bar = dom.by_id("resume-notice").unwrap();
            let bounds = runtime.computed().unwrap().nodes[bar.index()].bounds;
            heights.push(bounds.height);
        }
    }
    // The bar grows with the text of the job.
    assert!(heights[8] > heights[0], "{heights:?}");
}

/// The place above the terminal, as wide as the window of the test.
fn pane(width: f32, bar: crate::view::V) -> crate::view::V {
    use surface::{Length, Node, Role, Style};
    let style = Style::column()
        .width(Length::Px(width))
        .height(Length::Px(600.));
    crate::view::V::new(Node::new(Role::Window, "w").id("window").styled(style))
        .children(crate::view::banner_inset(bar))
}

#[test]
fn the_end_of_the_chain_is_resumed_from_the_notice() {
    let home = Home::new();
    home.held("x");
    let (mut window, state, sessions, log) = window(&home, vec![tab(Some("x"), None)]);
    at_prompt(state, &sessions, 0);
    home.processes.0.lock().unwrap().clear();
    home.write("default", "x", &[said("user"), moved("x", "y")]);
    home.said("y");
    press(&mut window, "resume-check");
    press(&mut window, "resume-now");
    wait_typed(&log, "claude --resume y\r");
    assert_eq!(state.0.with(|h| ids(first(h))), both(Some("y"), Some("y")));
}

// ----- answers that come later -----------------------------------------------------

/// A press whose answer is on its way.
fn asked(h: &mut Rusterm, kind: Kind, sessions: &Sessions) -> Told {
    let (id, live) = (first(h).tab_id.clone(), first(h).live);
    let click = h.click(&id, "x").unwrap();
    let transport = Some(sessions.live(live.unwrap()).unwrap().transport().clone());
    if let Some(notice) = h.notices.get_mut(&id) {
        notice.checking = true;
    }
    Press::new(kind, click, live, transport).run()
}

#[test]
fn a_tab_that_was_closed_during_the_check_can_check_again_when_it_is_back() {
    let home = Home::new();
    home.held("x");
    let (_window, state, sessions, _) = window(&home, vec![tab(Some("x"), None)]);
    let id = state.0.with(|h| first(h).tab_id.clone());
    state.1.update(|h| {
        let told = asked(h, Kind::Check, &sessions);
        // One press at a time.
        assert!(!h.check_again(&id, &sessions));
        let closed = h.workspaces[0].sessions.remove(0);
        h.told(told);
        h.workspaces[0].sessions.push(closed);
        assert!(!h.notice(&id).unwrap().checking);
        assert!(h.check_again(&id, &sessions));
    });
}

#[test]
fn nothing_is_typed_into_a_tab_that_was_closed_during_the_press() {
    let home = Home::new();
    home.held("x");
    for kind in [Kind::Resume, Kind::Listed] {
        let (_window, state, sessions, log) = window(&home, vec![tab(Some("x"), None)]);
        at_prompt(state, &sessions, 0);
        home.processes.0.lock().unwrap().clear();
        state.1.update(|h| {
            let told = asked(h, kind, &sessions);
            h.workspaces[0].sessions.remove(0);
            h.told(told);
            // And the conversation is free for the others.
            assert!(h.typed.reserve("x", "another tab").is_some());
        });
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(typed(&log), "");
        home.held("x");
    }
}

#[test]
fn a_late_answer_brings_no_notice_back() {
    let home = Home::new();
    home.held("x");
    let (_window, state, sessions, _) = window(&home, vec![tab(Some("x"), None)]);
    let id = state.0.with(|h| first(h).tab_id.clone());
    state.1.update(|h| {
        // It was dismissed during the check.
        let told = asked(h, Kind::Check, &sessions);
        h.notices.get_mut(&id).unwrap().dismissed = true;
        h.told(told);
        assert!(h.notice(&id).unwrap().dismissed);
        // The conversation was taken up during the check.
        let told = asked(h, Kind::Check, &sessions);
        h.notices.remove(&id);
        h.told(told);
        assert_eq!(h.notice(&id), None);
    });
}

#[test]
fn a_check_copies_nothing_into_a_profile() {
    let home = Home::new();
    home.said("x");
    let mut shown = rusterm(vec![tab(None, Some("x"))]);
    shown.profile.id = PROFILE.to_owned();
    let id = first(&shown).tab_id.clone();
    let press = |kind| Press::new(kind, shown.click(&id, "x").unwrap(), None, None);
    let own = binding(PROFILE).config(&home.root);
    press(Kind::Check).run();
    assert!(!own.exists());
    // Only what is resumed is brought there.
    press(Kind::Resume).run();
    assert!(own.exists());
}

#[test]
fn a_job_is_named_also_when_the_terminal_that_sent_it_is_still_open() {
    let home = Home::new();
    home.moved("x", "y");
    home.said("y");
    let sent = r#"{"sessionId":"x","parkedJobId":"j1"}"#;
    home.process("default", 9001, sent, &["claude"], Some("/p"));
    let job = r#"{"sessionId":"y","kind":"bg","jobId":"j1"}"#;
    home.process("default", 9002, job, &["claude"], Some("/p"));
    // The files come in any order.
    for _ in 0..40 {
        let mut guard = Guard::of(&home.places(), DEFAULT);
        let answer = guard.ask("x");
        let state = guard.state(&answer);
        assert!(
            matches!(&state, State::Job { job, .. } if job == "j1"),
            "{state:?}"
        );
    }
}

#[test]
fn a_notice_of_the_inspector_goes_when_its_job_is_attached_in_the_tab() {
    let home = Home::new();
    let (mut window, state, sessions, _) = window(&home, vec![tab(None, None)]);
    let id = state.0.with(|h| first(h).tab_id.clone());
    state.1.update(|h| h.start_shown(&sessions));
    home.moved("x", "y");
    home.said("y");
    let job = r#"{"sessionId":"y","kind":"bg","jobId":"j1"}"#;
    home.process("default", 9001, job, &["claude"], Some("/p"));
    state.1.update(|h| h.resume_listed(&id, "x", &sessions));
    redraw(&mut window);
    assert!(words(&window).contains("run: claude attach j1"));
    let live = state.0.with(|h| first(h).live).unwrap();
    let info = crate::claude_session::ClaudeSessionInfo {
        id: "y".to_owned(),
        name: None,
        resumed: None,
        derived: false,
        auto: false,
        inner: false,
    };
    state
        .1
        .update(|h| h.session_changed(live, None, None, Some(&info), false));
    redraw(&mut window);
    assert!(!has(&window, "resume-notice"));
}

#[test]
fn a_try_that_types_nothing_keeps_the_reservation_of_the_one_before() {
    let typed = Typed::default();
    assert_eq!(typed.reserve("x", "a"), Some(true));
    assert_eq!(typed.reserve("x", "a"), Some(false));
    assert_eq!(typed.reserve("x", "b"), None);
}

// ----- which id the command names (#197) --------------------------------------------

/// A Claude in the same project whose conversation cannot be told: every other
/// conversation of the project is unknown.
fn unsure_beside(home: &Home) {
    home.moved("w", "lost");
    let body = r#"{"sessionId":"w"}"#;
    home.process("default", 9001, body, &["claude"], Some("/p"));
}

/// The profile folders of the old app.
fn old() -> String {
    format!(".{}", crate::names::OLD.cli)
}

fn resume_in_profile(id: &str) -> Option<String> {
    let folder = format!("~/.rusterm/profiles/{PROFILE}/claude");
    Some(format!("CLAUDE_CONFIG_DIR={folder} claude --resume {id}"))
}

/// The notice of a conversation that is unknown, and that nobody is told how
/// to resume.
fn says_no_command(notice: &Notice) {
    assert!(notice.title().ends_with("was not resumed"));
    assert_eq!(notice.command, None);
    let app = crate::names::APP;
    assert_eq!(
        text(notice),
        format!("{app} could not tell whether it still runs.")
    );
}

#[test]
fn an_unknown_conversation_that_went_on_names_its_end() {
    let home = Home::new();
    home.moved("x", "y");
    home.moved("y", "z");
    home.said("z");
    unsure_beside(&home);
    let notice = notice_of(&home, DEFAULT, "x");
    assert_eq!(notice.command.as_deref(), Some("claude --resume z"));
    // The rest of the words are as before, and the notice is of the saved id.
    let app = crate::names::APP;
    assert_eq!(
        text(&notice),
        format!(
            "{app} could not tell whether it still runs. Only if you are sure that it has \
             ended, run: claude --resume z"
        )
    );
    assert_eq!(notice.id, "x");
    // Also when the files of the processes cannot be read.
    fs::write(home.config("default").join("sessions/9001.json"), "half").unwrap();
    let notice = notice_of(&home, DEFAULT, "x");
    assert_eq!(notice.command.as_deref(), Some("claude --resume z"));
}

/// `--resume` of an older id hides the newer part from the tab.
#[test]
fn no_command_when_the_end_cannot_be_told() {
    let home = Home::new();
    // The next session is not there, its record is broken, or the own one is.
    home.moved("x", "lost");
    home.moved("a", "b");
    home.unknown("b");
    for id in ["x", "a", "b"] {
        says_no_command(&notice_of(&home, DEFAULT, id));
    }
    // Two folders say two different ends.
    home.write(&old(), "p", &[said("user"), moved("p", "q")]);
    home.write(".rusterm", "p", &[said("user"), moved("p", "r")]);
    home.write(&old(), "q", &[said("user")]);
    home.write(".rusterm", "r", &[said("user")]);
    says_no_command(&notice_of(&home, PROFILE, "p"));
    // An end that `claude` would take for an option, and not the id before it.
    home.moved("m", "-n");
    home.said("-n");
    unsure_beside(&home);
    says_no_command(&notice_of(&home, DEFAULT, "m"));
}

#[test]
fn a_tab_whose_end_cannot_be_told_can_check_again() {
    let home = Home::new();
    home.moved("x", "y");
    let (mut window, state, ..) = window(&home, vec![tab(Some("x"), None)]);
    assert!(has(&window, "resume-notice"));
    assert!(!has(&window, "resume-copy") && !has(&window, "resume-now"));
    assert!(is_on(&window, "resume-check"));
    // The tab keeps the id, and the next session is found later.
    assert_eq!(state.0.with(|h| ids(first(h))), both(None, Some("x")));
    home.said("y");
    unsure_beside(&home);
    press(&mut window, "resume-check");
    assert!(words(&window).contains("run: claude --resume y"));
    assert_eq!(state.0.with(|h| ids(first(h))), both(None, Some("x")));
}

#[test]
fn a_profile_gets_a_command_only_for_its_own_whole_transcript() {
    let home = Home::new();
    unsure_beside(&home);
    // The copy in the new folder was made before the conversation went on.
    home.write(".rusterm", "x", &[said("user")]);
    home.write(&old(), "x", &[said("user"), moved("x", "y")]);
    home.write(&old(), "y", &[said("user")]);
    let notice = |id| notice_of(&home, PROFILE, id);
    says_no_command(&notice("x"));
    // A shorter copy of the end is not enough.
    let both = [said("user"), said("assistant")];
    home.write(&old(), "y", &both);
    home.write(".rusterm", "y", &both[..1]);
    says_no_command(&notice("x"));
    home.write(".rusterm", "y", &both);
    assert_eq!(notice("x").command, resume_in_profile("y"));
    home.said("only-default");
    says_no_command(&notice("only-default"));
    // Nothing can be told of any conversation while this cannot be read.
    fs::write(home.config("default").join("sessions/9001.json"), "half").unwrap();
    says_no_command(&notice("never-said"));
    // Without a profile there is one folder only, and Claude says what it thinks.
    let notice = notice_of(&home, DEFAULT, "never-said");
    assert_eq!(
        notice.command.as_deref(),
        Some("claude --resume never-said")
    );
}

/// In a tab of a profile `claude` is the launcher of Rusterm, which sets the
/// folder itself. Runs in a process of its own, with its own home folder.
#[test]
fn the_command_of_a_profile_names_the_folder_that_its_launcher_sets() {
    use std::process::Command;
    const CHILD: &str = "RUSTERM_LAUNCHER_FOLDER_CHILD";
    const NAME: &str = "the_command_of_a_profile_names_the_folder_that_its_launcher_sets";
    if std::env::var_os(CHILD).is_none() {
        let base = Home::new();
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.alone().env("HOME", &base.root).env(CHILD, "yes");
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            child.env("LLVM_PROFILE_FILE", profile);
        }
        let name = format!("resume_notice::tests::{NAME}");
        let out = child.args(["--exact", &name]).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{said}");
        assert!(said.contains("1 passed"), "{said}");
        return;
    }
    let home = Home {
        root: PathBuf::from(std::env::var_os("HOME").unwrap()),
        processes: Default::default(),
    };
    unsure_beside(&home);
    home.write(".rusterm", "x", &[said("user"), moved("x", "y")]);
    home.write(".rusterm", "y", &[said("user")]);
    // An older part of it is in the old folder.
    home.write(&old(), "x", &[said("user")]);
    let command = notice_of(&home, PROFILE, "x").command.unwrap();
    let (folder, line) = command.split_once(' ').unwrap();
    assert_eq!(line, "claude --resume y");
    let folder = folder.strip_prefix("CLAUDE_CONFIG_DIR=~/").unwrap();
    let mut profile = binding(PROFILE);
    profile.auth_source = AuthSource::OAuth;
    // Whatever folder the line gives, the launcher takes its own.
    let mut claude = Command::new("claude");
    claude.env("CLAUDE_CONFIG_DIR", home.config(&old()));
    profile.configure(&mut claude).unwrap();
    let set = claude
        .get_envs()
        .find(|(key, _)| *key == "CLAUDE_CONFIG_DIR");
    let set = Path::new(set.unwrap().1.unwrap()).to_owned();
    assert_eq!(home.root.join(folder), set);
    // It has what the command names.
    assert!(set.join("projects/-p/y.jsonl").is_file());
}

#[test]
fn no_command_when_a_folder_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    unsure_beside(&home);
    let both = [said("user")];
    home.write(".rusterm", "x", &both);
    home.write(&old(), "x", &both);
    home.said("d");
    assert_eq!(
        notice_of(&home, PROFILE, "x").command,
        resume_in_profile("x")
    );
    for (folder, profile, id) in [
        (".rusterm".to_owned(), PROFILE, "x"),
        // The older folder may have more of it.
        (old(), PROFILE, "x"),
        ("default".to_owned(), DEFAULT, "d"),
    ] {
        let locked = home.config(&folder).join("projects");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let notice = notice_of(&home, profile, id);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        says_no_command(&notice);
    }
}

/// The conversation is free, but the profile cannot get its transcript.
#[test]
fn a_copy_that_fails_gives_no_command() {
    use crate::resume_once::{look, Found, Look, Pending};
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    home.write(&old(), "x", &[said("user"), moved("x", "y")]);
    home.write(&old(), "y", &[said("user")]);
    let own = home.config(".rusterm");
    fs::create_dir_all(&own).unwrap();
    fs::set_permissions(&own, fs::Permissions::from_mode(0o500)).unwrap();
    let mut shown = rusterm(vec![tab(None, Some("x"))]);
    shown.profile.id = PROFILE.to_owned();
    let id = first(&shown).tab_id.clone();
    let pressed = shown.click(&id, "x").unwrap().line().unwrap_err();
    let mut found = look(vec![Pending {
        tab_id: id,
        live: 1,
        binding: binding(PROFILE),
        places: home.places(),
        input_seq: 0,
        user_keys: 0,
        seen: None,
        look: Look::First {
            tab: Box::new(first(&shown).clone()),
            held: Default::default(),
            gone: None,
            left: None,
        },
    }]);
    fs::set_permissions(&own, fs::Permissions::from_mode(0o700)).unwrap();
    let Some((_, Found::Kept(saved, started))) = found.pop() else {
        panic!("it is not kept");
    };
    assert_eq!(saved, "x");
    for state in [pressed, started] {
        let notice = Notice::new("x", state, &binding(PROFILE), Some(&home.root));
        says_no_command(&notice);
    }
}

#[test]
fn the_tab_keeps_the_end_after_the_copied_command() {
    let home = Home::new();
    home.moved("x", "y");
    home.said("y");
    unsure_beside(&home);
    let (mut window, state, sessions, log) = window(&home, vec![tab(Some("x"), None)]);
    assert_eq!(state.0.with(|h| ids(first(h))), both(None, Some("x")));
    press(&mut window, "resume-copy");
    let copied = sessions.copied().unwrap();
    assert!(words(&window).contains(&format!("run: {copied}")));
    // The user runs it in the tab.
    let id = copied.strip_prefix("claude --resume ").unwrap().to_owned();
    let info = crate::claude_session::ClaudeSessionInfo {
        id: id.clone(),
        name: None,
        resumed: Some(id),
        derived: false,
        auto: false,
        inner: false,
    };
    let live = state.0.with(|h| first(h).live).unwrap();
    state
        .1
        .update(|h| h.session_changed(live, None, None, Some(&info), false));
    redraw(&mut window);
    assert_eq!(state.0.with(|h| ids(first(h))), both(Some("y"), None));
    assert!(!has(&window, "resume-notice"));
    // Rusterm itself typed nothing.
    assert_eq!(typed(&log), "");
}

#[test]
fn a_check_names_the_new_end() {
    let home = Home::new();
    home.said("x");
    unsure_beside(&home);
    let (mut window, state, ..) = window(&home, vec![tab(Some("x"), None)]);
    assert!(words(&window).contains("run: claude --resume x"));
    home.moved("x", "y");
    home.said("y");
    press(&mut window, "resume-check");
    let said = words(&window);
    assert!(said.contains("run: claude --resume y"), "{said}");
    // Something changed. The next check finds the same.
    assert!(!said.contains("Last checked"), "{said}");
    press(&mut window, "resume-check");
    assert!(words(&window).contains("Last checked"));
    // The tab waits for what it has saved.
    assert_eq!(state.0.with(|h| ids(first(h))), both(None, Some("x")));
}

#[test]
fn a_conversation_that_is_still_written_names_its_end() {
    use std::io::Write;
    let home = Home::new();
    home.moved("x", "y");
    let path = home.said("y");
    crate::resume_guard::tests::age(&path, 1);
    let Answer::Free(free) = Guard::of(&home.places(), DEFAULT).ask("x") else {
        panic!("not free");
    };
    // Its writer goes on while it is watched.
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{}", said("assistant")).unwrap();
    let mut guard = Guard::of(&home.places(), DEFAULT);
    let answer = guard.confirm("x", &free);
    assert_eq!(answer, Answer::Unknown);
    let notice = Notice::new("x", guard.state(&answer), &binding(DEFAULT), None);
    assert_eq!(notice.command.as_deref(), Some("claude --resume y"));
}

/// Review-2 item 5: a stale `Outcome::Typed` reply from an earlier shell must
/// not affect user key tracking on the tab's new shell, so the user's first
/// keypress in the new shell still lifts the refusal.
#[test]
fn stale_press_typed_reply_does_not_offset_user_key_in_new_shell() {
    let home = Home::new();
    home.said("x");
    let (_window, state, sessions, _log) = window(&home, vec![tab(Some("x"), None)]);
    let id = state.0.with(|h| first(h).tab_id.clone());
    let live = state.0.with(|h| first(h).live.unwrap());
    let live = sessions.live(live).unwrap();
    state.1.update(|h| {
        h.await_pressed(&id, &sessions);
        // A stale reply from an earlier shell (different live id) arrives.
        h.is_told(Told {
            kind: Kind::Resume,
            tab_id: id.clone(),
            id: "x".into(),
            live: Some(999_999),
            outcome: Outcome::Typed("x".into()),
        });
        assert!(
            h.awaits_typed(&id) == Some(false),
            "stale Outcome::Typed marked awaits.typed true"
        );
        h.press_failed(&id);
        h.workspaces[0].sessions[0].starting = None;
        h.workspaces[0].sessions[0].claude_session_id = None;
        h.workspaces[0].sessions[0].waiting_claude_session_id = None;
        h.move_texts(&sessions);
    });
    // One real user key in the new shell must lift the refusal.
    live.transport().write_user(b"l").unwrap();
    assert_eq!(
        state.0.with(|h| h.text_for(&id, &sessions)),
        crate::held_text::TextFor::Goes
    );
}

#[test]
fn resumes_propagates_read_only_mark_from_another_tab_to_continuation() {
    let _home = Home::new();
    let mut tab_a = tab(Some("ro-old"), None);
    tab_a.read_only_sessions.insert("ro-old".to_owned());
    let tab_b = tab(None, None);
    let b_id = tab_b.tab_id.clone();
    let mut shown = rusterm(vec![tab_a, tab_b]);

    assert!(shown.is_claude_conversation_read_only(&shown.workspaces[0].sessions[1], "ro-old"));
    shown.resumes(&b_id, "ro-old", "ro-new".to_owned());
    let b = &shown.workspaces[0].sessions[1];
    assert!(b.read_only, "target tab must be marked read_only");
    assert!(
        b.read_only_sessions.contains("ro-old") && b.read_only_sessions.contains("ro-new"),
        "both old and continued conversation ids must stay read_only: {:?}",
        b.read_only_sessions
    );
}

#[test]
fn read_only_agy_notice_disables_resume_button() {
    let home = Home::new();
    home.held("agy-shell");
    let mut ro_tab = tab(Some("agy-shell"), None);
    ro_tab.read_only = true;
    ro_tab
        .read_only_sessions
        .insert(crate::agy_resume::key("agy-ro-1"));
    let (mut window, state, sessions, log) = window(&home, vec![ro_tab]);
    let tab_id = state.0.with(|h| first(h).tab_id.clone());
    at_prompt(state, &sessions, 0);
    for notice_state in [State::Unknown { end: None }, State::Free] {
        state.1.update(|h| {
            h.workspaces[0].sessions[0].program = Program::Shell;
            h.workspaces[0].sessions[0].claude_session_id = None;
            let mut notice = Notice::new(
                "agy-ro-1",
                notice_state.clone(),
                &binding(DEFAULT),
                home.places().home.as_deref(),
            );
            notice.agy = true;
            h.notices.insert(tab_id.clone(), notice);
        });
        redraw(&mut window);
        assert!(
            !is_on(&window, "resume-now"),
            "read-only agy Resume button must be disabled for {notice_state:?}"
        );
        // Pressing Resume directly through press_agy must also type nothing.
        state.1.update(|h| {
            h.press_agy(Kind::Resume, &tab_id, "agy-ro-1".to_owned(), &sessions);
        });
        std::thread::sleep(Duration::from_millis(100));
        redraw(&mut window);
        assert_eq!(typed(&log), "", "read-only agy must never type a line");
    }
}

#[test]
fn resolve_claude_read_only_resume_rejects_outdated_binary() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    let bin = home.root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let claude = bin.join("claude");
    fs::write(&claude, "#!/bin/sh\necho \"2.1.100 (Claude Code)\"\n").unwrap();
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();

    let res = crate::roles::resolve_claude_read_only_resume_with_path(
        true,
        Some(&home.root),
        Some(&home.root),
        &home.root.join("ctl.sock"),
        Some("native"),
        Some(bin.as_os_str()),
    );
    assert!(
        res.is_err(),
        "outdated claude binary must be refused on read-only resume"
    );
}
