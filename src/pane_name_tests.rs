use serde_json::json;

use super::{apply_saved, checked};
use crate::claude_session::ClaudeSessionInfo;
use crate::resume_guard::tests::{kept, listed, open, rusterm, Home};
use crate::stop_check::Seen;
use crate::{locate, Program, Rusterm, Session, Status, Workspace};
use crate::{restore_closed_tab, take_closed_tab, ClosedTab};

fn claude(id: &str, name: Option<&str>) -> ClaudeSessionInfo {
    ClaudeSessionInfo {
        id: id.to_owned(),
        name: name.map(str::to_owned),
        resumed: None,
        derived: false,
    }
}

fn pane(id: u64, folder: &str) -> Session {
    let mut pane = Session::new(folder, None, Program::Claude, Status::Running);
    pane.live = Some(id);
    pane
}

fn window(panes: Vec<Session>) -> Rusterm {
    Rusterm::new(vec![Workspace::new("ws", panes)])
}

fn seen(shown: &mut Rusterm, id: &str, name: Option<&str>) {
    let info = claude(id, name);
    shown.session_changed(1, None, None, Some(&info), false);
}

fn name(shown: &Rusterm) -> Option<&str> {
    shown.workspaces[0].sessions[0].session_name.as_deref()
}

#[test]
fn the_latest_change_counts() {
    let mut shown = window(vec![pane(1, "/x/a")]);
    seen(&mut shown, "one", Some("from-claude"));
    assert_eq!(name(&shown), Some("from-claude"));
    shown.name_pane(1, "mine").unwrap();
    assert_eq!(name(&shown), Some("mine"));
    // Claude still has its own name: nothing changed there.
    seen(&mut shown, "one", Some("from-claude"));
    seen(&mut shown, "one", None);
    seen(&mut shown, "one", Some("from-claude"));
    assert_eq!(name(&shown), Some("mine"));
    // A `/rename`.
    seen(&mut shown, "one", Some("renamed"));
    assert_eq!(name(&shown), Some("renamed"));
    shown.name_pane(1, "mine again").unwrap();
    seen(&mut shown, "one", Some("renamed"));
    assert_eq!(name(&shown), Some("mine again"));
}

#[test]
fn a_rename_to_the_name_of_the_pane_is_remembered() {
    let mut shown = window(vec![pane(1, "/x/a")]);
    seen(&mut shown, "one", Some("old"));
    shown.name_pane(1, "mine").unwrap();
    let same = claude("one", Some("mine"));
    assert!(shown.is_outdated(1, None, None, Some(&same)));
    seen(&mut shown, "one", Some("mine"));
    assert!(!shown.is_outdated(1, None, None, Some(&same)));
    shown.name_pane(1, "later").unwrap();
    seen(&mut shown, "one", Some("mine"));
    assert_eq!(name(&shown), Some("later"));
}

#[test]
fn a_name_that_was_taken_away_stays_away_until_a_rename() {
    let mut shown = window(vec![pane(1, "/x/a")]);
    seen(&mut shown, "one", Some("old"));
    let id = shown.workspaces[0].sessions[0].tab_id().to_owned();
    shown.clear_name(&id);
    seen(&mut shown, "one", Some("old"));
    assert_eq!(name(&shown), None);
    let saved = serde_json::from_value(serde_json::to_value(shown.saved()).unwrap()).unwrap();
    let mut again = Rusterm::restored(&saved, |path| path.display().to_string());
    again.workspaces[0].sessions[0].live = Some(1);
    seen(&mut again, "one", Some("old"));
    assert_eq!(name(&again), None);
    seen(&mut again, "one", Some("renamed"));
    assert_eq!(name(&again), Some("renamed"));
}

#[test]
fn a_named_pane_keeps_its_name_in_another_conversation_and_after_claude() {
    let mut shown = window(vec![pane(1, "/x/a")]);
    shown.name_pane(1, "mine").unwrap();
    seen(&mut shown, "one", Some("old"));
    assert_eq!(name(&shown), Some("mine"));
    seen(&mut shown, "two", Some("other"));
    assert_eq!(name(&shown), Some("mine"));
    shown.session_changed(1, None, None, None, false);
    assert_eq!(name(&shown), Some("mine"));
    // A `/rename` in the new conversation still counts.
    seen(&mut shown, "two", Some("other, renamed"));
    assert_eq!(name(&shown), Some("other, renamed"));
}

#[test]
fn a_pane_that_was_never_named_follows_claude_as_before() {
    let mut shown = window(vec![pane(1, "/x/a")]);
    seen(&mut shown, "one", Some("a"));
    seen(&mut shown, "two", Some("b"));
    assert_eq!(name(&shown), Some("b"));
    shown.session_changed(1, None, None, None, false);
    assert_eq!(name(&shown), None);
}

#[test]
fn a_shell_takes_a_name_and_keeps_it() {
    let mut shell = Session::new("/x/a", None, Program::Shell, Status::Idle);
    shell.live = Some(1);
    let mut shown = window(vec![shell]);
    shown.name_pane(1, "-build").unwrap();
    shown.session_changed(1, None, None, None, false);
    assert_eq!(name(&shown), Some("-build"));
}

#[test]
fn the_name_is_kept_by_the_file() {
    let mut shown = window(vec![pane(1, "/x/a")]);
    seen(&mut shown, "one", Some("from-claude"));
    shown.name_pane(1, "mine").unwrap();
    let saved = serde_json::to_value(shown.saved()).unwrap();
    assert_eq!(saved["workspaces"][0]["tabs"][0]["session_name"], "mine");
    let saved = serde_json::from_value(saved).unwrap();
    let mut again = Rusterm::restored(&saved, |path| path.display().to_string());
    again.workspaces[0].sessions[0].live = Some(1);
    seen(&mut again, "one", Some("from-claude"));
    assert_eq!(name(&again), Some("mine"));
    again.session_changed(1, None, None, None, false);
    assert_eq!(name(&again), Some("mine"));
}

#[test]
fn what_a_name_may_not_be() {
    let long = "x".repeat(129);
    let id = "0f8fad5b-d9cb-469f-a165-70867728950e";
    for bad in [
        "",
        "  ",
        "a\nb",
        "a\u{1b}[2J",
        "a\u{202e}b",
        " a",
        "a ",
        "12",
        "1.5",
        "@all",
        id,
        long.as_str(),
    ] {
        assert!(checked(bad).is_err(), "{bad:?}");
    }
    for good in ["-x", "--help", "ws:a", "a b", "it's $HOME `x`", "名稱"] {
        assert_eq!(checked(good).as_deref(), Ok(good));
    }
}

#[test]
fn the_scan_keeps_a_pane_name_too() {
    let mut tab = json!({"session_name": "mine", "named_here": true,
        "claude_name": {"conversation": "one", "name": "old"}});
    apply_saved(&mut tab, &claude("two", Some("other")));
    assert_eq!(tab["session_name"], "mine");
    apply_saved(&mut tab, &claude("two", Some("renamed")));
    assert_eq!(tab["session_name"], "renamed");

    let mut plain = json!({"session_name": "a"});
    apply_saved(&mut plain, &claude("two", Some("b")));
    assert_eq!(plain["session_name"], "b");
}

#[test]
fn a_name_that_two_panes_have_picks_none() {
    let mut first = pane(1, "/x/a");
    first.session_name = Some("ws:dev".to_owned());
    let mut second = pane(2, "/x/b");
    second.session_name = Some("ws:dev".to_owned());
    let shown = window(vec![first, second, pane(3, "/x/c")]);
    let error = locate(&shown, &json!({"target": "ws:dev"})).unwrap_err();
    assert!(error.contains("#1") && error.contains("#2"), "{error}");
}

#[test]
fn a_whole_name_finds_its_pane_in_any_workspace() {
    let mut named = pane(2, "/y/main");
    named.session_name = Some("other:console".to_owned());
    let shown = Rusterm::new(vec![
        Workspace::new("ws", vec![pane(1, "/x/a")]),
        Workspace::new("other", vec![named]),
    ]);
    for target in ["other:console", "other:main"] {
        let found = locate(&shown, &json!({"target": target, "caller_workspace": "ws"}));
        assert_eq!(found, Ok((1, 0, Some(2))), "{target}");
    }
}

/// As the session file of Claude Code says it, when nobody gave a name.
fn made_up(shown: &mut Rusterm, id: &str, name: &str) {
    let info = json!({"id": id, "name": name, "derived": true});
    let info: ClaudeSessionInfo = serde_json::from_value(info).unwrap();
    shown.session_changed(1, None, None, Some(&info), false);
}

#[test]
fn a_derived_name_only_fills_an_empty_name() {
    let mut shown = window(vec![pane(1, "/x/a")]);
    made_up(&mut shown, "one", "main-1a");
    assert_eq!(name(&shown), Some("main-1a"));
    shown.name_pane(1, "mine").unwrap();
    shown.session_changed(1, None, None, None, false);
    made_up(&mut shown, "one", "main-9f");
    assert_eq!(name(&shown), Some("mine"));
    made_up(&mut shown, "two", "main-33");
    assert_eq!(name(&shown), Some("mine"));
    // A `/rename` still counts, and stays over the next made up name.
    seen(&mut shown, "two", Some("renamed"));
    assert_eq!(name(&shown), Some("renamed"));
    made_up(&mut shown, "three", "main-44");
    assert_eq!(name(&shown), Some("renamed"));

    let mut shown = window(vec![pane(1, "/x/a")]);
    seen(&mut shown, "one", Some("by-rename"));
    made_up(&mut shown, "one", "main-1a");
    assert_eq!(name(&shown), Some("by-rename"));
    // Another conversation: the name goes with the one that had it.
    made_up(&mut shown, "two", "main-2b");
    assert_eq!(name(&shown), Some("main-2b"));
    made_up(&mut shown, "three", "main-3c");
    assert_eq!(name(&shown), Some("main-3c"));
}

#[test]
fn a_typed_name_stays_over_a_derived_one_after_a_start_of_the_window() {
    let mut tab = pane(1, "/x/a");
    tab.claude_session_id = Some("one".to_owned());
    tab.session_name = Some("typed".to_owned());
    let mut shown = window(vec![tab]);
    made_up(&mut shown, "one", "main-1a");
    assert_eq!(name(&shown), Some("typed"));
}

#[test]
fn a_saved_tab_keeps_its_name_over_a_derived_one() {
    let info = json!({"id": "one", "name": "main-9f", "derived": true});
    let info: ClaudeSessionInfo = serde_json::from_value(info).unwrap();
    let mut tab = json!({"session_name": "mine", "named_here": true,
        "claude_name": {"conversation": "one", "name": "main-1a"}});
    apply_saved(&mut tab, &info);
    assert_eq!(tab["session_name"], "mine");
    let mut tab = json!({});
    apply_saved(&mut tab, &info);
    assert_eq!(tab["session_name"], "main-9f");
}

#[test]
fn a_name_that_looks_like_another_is_refused() {
    for hidden in ['\u{200b}', '\u{200c}', '\u{2060}', '\u{feff}', '\u{ad}'] {
        assert!(checked(&format!("de{hidden}v")).is_err(), "{hidden:?}");
    }
    for hidden in ['\u{3164}', '\u{e0001}', '\u{e0020}', '\u{e007f}'] {
        assert!(checked(&format!("de{hidden}v")).is_err(), "{hidden:?}");
    }
    // Persian writes it between two letters.
    assert!(checked("\u{645}\u{6cc}\u{200c}\u{631}\u{648}\u{645}").is_ok());
    assert!(checked("\u{645}\u{200c}").is_err());
    assert!(checked("de\u{200d}v").is_err());
    assert!(checked("dev\u{200d}").is_err());
    // It holds the signs of one picture together.
    assert!(checked("\u{1f468}\u{200d}\u{1f469}").is_ok());
}

/// A tab that Rusterm named over a conversation that Claude Code calls `old`.
fn named() -> Session {
    let mut shown = window(vec![pane(1, "/x/a")]);
    seen(&mut shown, "one", Some("old"));
    shown.name_pane(1, "mine").unwrap();
    seen(&mut shown, "one", Some("old"));
    shown.workspaces[0].sessions.remove(0)
}

fn assert_kept(tab: &Session) {
    assert_eq!(tab.session_name.as_deref(), Some("mine"));
    assert!(tab.named_here);
    let claude = tab.claude_name.as_ref().expect("what was seen");
    assert_eq!(claude.name.as_deref(), Some("old"));
}

#[test]
fn a_name_stays_when_the_window_attaches_again() {
    let _home = Home::new();
    let tab_id = "00000000-0000-4000-8000-000000000001";
    let saved = kept(&format!(
        r#"{{"tab_id":"{tab_id}","folder":"/","session_name":"mine","named_here":true,
            "claude_name":{{"conversation":"one","name":"old"}}}}"#
    ));
    let (_harness, _, sessions) = open(rusterm(Vec::new()), None);
    // With the id of its profile, which the terminal has to carry too.
    let restored = Rusterm::restored(&saved, |path| path.display().to_string());
    let saved = restored.saved();
    let mut status = listed(Some(tab_id.to_owned()));
    status.sessions[0].binding = restored.profile.binding();
    let shown = Rusterm::reattach_from_daemon(&status, &sessions, Some(&saved));
    // The terminal went to the tab, which is then made anew from it: else
    // there would be a second tab for it.
    assert_eq!(shown.workspaces[0].sessions.len(), 1);
    assert_kept(&shown.workspaces[0].sessions[0]);
}

#[test]
fn a_reopened_tab_keeps_where_its_name_came_from() {
    let _home = Home::new();
    let (_harness, state, sessions) = open(rusterm(vec![pane(2, "/x/b")]), None);
    let mut closed = named();
    closed.live = None;
    closed.claude_session_id = None;
    state.1.update(|shown| {
        shown.push_closed_tab(ClosedTab {
            workspace_name: "home".to_owned(),
            workspace_folder: None,
            tab_index: 0,
            session: closed,
            closed_at: std::time::Instant::now(),
        });
    });
    let ui = Some(sessions);
    let closed = take_closed_tab(state, &ui).unwrap();
    let started = Session::new("/x/a", None, Program::Shell, Status::Idle);
    restore_closed_tab(state, &ui, closed, Some(started), false);
    state
        .0
        .with(|shown| assert_kept(&shown.workspaces[0].sessions[0]));
}

#[test]
fn a_conversation_that_moved_does_not_take_the_name() {
    let tab = |id: u64, name: Option<&str>, here: bool| {
        let mut tab = pane(id, "/x/a");
        tab.claude_session_id = Some("x".to_owned());
        tab.session_name = name.map(str::to_owned);
        tab.named_here = here;
        tab
    };
    let made_up = |live: u64| -> ClaudeSessionInfo {
        let name = format!("main-{live}");
        serde_json::from_value(json!({"id": "y", "name": name, "derived": true})).unwrap()
    };
    let mut shown = window(vec![
        tab(1, None, false),
        tab(2, Some("mine"), true),
        tab(3, Some("alpha"), false),
        tab(4, None, false),
    ]);
    shown.claim_claude(1, "x", &|live| {
        Seen::Runs((live > 2).then(|| made_up(live)))
    });
    let names: Vec<_> = shown.workspaces[0]
        .sessions
        .iter()
        .map(|tab| tab.session_name.as_deref())
        .collect();
    assert_eq!(names, [None, Some("mine"), Some("main-3"), Some("main-4")]);
}

#[test]
fn clean_sender_label_keeps_one_line_and_rejects_empty() {
    assert_eq!(
        super::clean_sender_label("  worker-1  ").as_deref(),
        Some("worker-1")
    );
    assert_eq!(
        super::clean_sender_label("a\nb\rc\x1b[31m\u{2028}d\u{202e}e").as_deref(),
        Some("abc[31mde")
    );
    assert_eq!(super::clean_sender_label("\n\r\t\x1b"), None);
    assert_eq!(super::clean_sender_label("   "), None);

    // Explicit from_label longer than 128 bytes (including Traditional Chinese
    // crossing the 128-byte boundary) must not be truncated.
    let pad = "a".repeat(126);
    let raw = format!("  {pad}繁體中文\n長標籤\u{202e}-tail  ");
    let expected = format!("{pad}繁體中文長標籤-tail");
    assert!(expected.len() > crate::start_claude::NAME_LIMIT);
    assert_eq!(
        super::clean_sender_label(&raw).as_deref(),
        Some(expected.as_str())
    );
}

#[test]
fn sender_tab_name_is_scoped_to_current_profile_and_sanitized() {
    let _home = Home::new();
    let mut dirty = pane(10, "/x/a");
    dirty.session_name = Some("tab\nbreak\r\x1b[31m\u{2028}end".to_owned());
    let mut empty_ctrl = pane(11, "/x/b");
    empty_ctrl.session_name = Some("\n\r\t".to_owned());
    let unnamed = pane(12, "/x/c");
    let mut other_profile_tab = pane(42, "/x/other");
    other_profile_tab.session_name = Some("other-profile".to_owned());

    let mut shown = window(vec![dirty, empty_ctrl, unnamed]);
    // Put session 42 in a second profile; it must not be visible from the current profile.
    shown.profiles.push(crate::ProfileState {
        profile: crate::profiles::Profile {
            id: "other".to_owned(),
            name: "Other".to_owned(),
            ..Default::default()
        },
        workspaces: vec![Workspace::new("other-ws", vec![other_profile_tab])],
        ..Default::default()
    });

    let (_harness, _, sessions) = open(rusterm(Vec::new()), None);
    assert_eq!(
        crate::sender_tab_name(&shown, &sessions, 10).as_deref(),
        Some("tabbreak[31mend")
    );
    assert_eq!(crate::sender_tab_name(&shown, &sessions, 11), None);
    assert_eq!(crate::sender_tab_name(&shown, &sessions, 12), None);
    assert_eq!(crate::sender_tab_name(&shown, &sessions, 42), None);
    assert_eq!(crate::sender_tab_name(&shown, &sessions, 999), None);
}

#[test]
fn the_name_field_is_for_tabs_that_are_not_private_and_counts_as_a_dialog() {
    let tab = |temporary: bool| {
        let mut tab = crate::Session::new("~/a", None, crate::Program::Shell, crate::Status::Idle);
        tab.tty_parent = temporary.then_some(1);
        tab
    };
    let mut app = crate::Rusterm::new(vec![crate::Workspace::new("home", vec![tab(true)])]);
    assert_eq!(app.begin_name_edit(false), None);
    assert!(!app.has_dialog_open());

    let mut app = crate::Rusterm::new(vec![crate::Workspace::new("home", vec![tab(false)])]);
    assert_eq!(app.begin_name_edit(false).as_deref(), Some("a"));
    assert!(app.has_dialog_open());
    // The tab leaves the view, so the edit ends and does not come back.
    app.workspaces
        .push(crate::Workspace::new("other", vec![tab(false)]));
    app.selected = 1;
    app.end_lost_name_edit();
    app.selected = 0;
    assert!(!app.has_dialog_open());
}

#[test]
fn tab_settings_of_a_tab_that_is_gone_does_not_count_as_open() {
    let tab = crate::Session::new("~/a", None, crate::Program::Shell, crate::Status::Idle);
    let mut app = crate::Rusterm::new(vec![crate::Workspace::new("home", vec![tab])]);
    app.tab_settings_open = true;
    app.tab_settings_for = Some("gone".to_owned());
    app.end_lost_name_edit();
    assert!(!app.has_dialog_open());
}
