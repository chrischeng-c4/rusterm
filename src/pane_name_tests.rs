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
        auto: false,
        inner: false,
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

fn info_json(id: &str, name: Option<&str>, extra: serde_json::Value) -> ClaudeSessionInfo {
    let mut obj = json!({"id": id, "name": name});
    if let Some(extra) = extra.as_object() {
        for (k, v) in extra {
            obj[k] = v.clone();
        }
    }
    serde_json::from_value(obj).unwrap()
}

fn auto_info(id: &str, name: &str) -> ClaudeSessionInfo {
    info_json(id, Some(name), json!({"auto": true}))
}

fn derived_info(id: &str, name: &str) -> ClaudeSessionInfo {
    info_json(id, Some(name), json!({"derived": true}))
}

fn given_info(id: &str, name: &str) -> ClaudeSessionInfo {
    info_json(id, Some(name), json!({}))
}

fn inner_info(id: &str, name: Option<&str>, extra: serde_json::Value) -> ClaudeSessionInfo {
    let mut obj = json!({"inner": true});
    if let Some(extra) = extra.as_object() {
        for (k, v) in extra {
            obj[k] = v.clone();
        }
    }
    info_json(id, name, obj)
}

#[test]
fn an_auto_title_does_not_take_away_a_name_set_in_rusterm() {
    // 1. In the window: named in Rusterm, conversation without name, then auto title.
    let mut shown = window(vec![pane(1, "/x/a")]);
    shown.name_pane(1, "rusterm:worker").unwrap();
    seen(&mut shown, "one", None);
    let auto = auto_info("one", "Auto title");
    shown.session_changed(1, None, None, Some(&auto), false);
    assert_eq!(name(&shown), Some("rusterm:worker"));
    let remembered = shown.workspaces[0].sessions[0]
        .claude_name
        .as_ref()
        .expect("claude_name remembered");
    assert_eq!(
        remembered.name, None,
        "skipped auto title is not remembered"
    );

    // A later real `/rename` to the SAME words as the skipped auto title counts.
    let rename = given_info("one", "Auto title");
    shown.session_changed(1, None, None, Some(&rename), false);
    assert_eq!(name(&shown), Some("Auto title"));

    // 2. For a saved tab (apply_saved).
    let mut tab = json!({
        "session_name": "rusterm:worker",
        "named_here": true,
        "claude_name": {"conversation": "one"}
    });
    apply_saved(&mut tab, &auto);
    assert_eq!(tab["session_name"], "rusterm:worker");
    assert!(tab["claude_name"]["name"].is_null());
    apply_saved(&mut tab, &rename);
    assert_eq!(tab["session_name"], "Auto title");

    // 3. After a restart of the window.
    let mut shown = window(vec![pane(1, "/x/a")]);
    shown.name_pane(1, "rusterm:worker").unwrap();
    seen(&mut shown, "one", None);
    let saved = serde_json::from_value(serde_json::to_value(shown.saved()).unwrap()).unwrap();
    let mut again = Rusterm::restored(&saved, |path| path.display().to_string());
    again.workspaces[0].sessions[0].live = Some(1);
    again.session_changed(1, None, None, Some(&auto), false);
    assert_eq!(name(&again), Some("rusterm:worker"));
}

#[test]
fn every_source_cell_of_rule_2() {
    // Helper to run one cell in the window starting from a known state.
    let window_case = |setup: &dyn Fn(&mut Rusterm), incoming: ClaudeSessionInfo| {
        let mut shown = window(vec![pane(1, "/x/a")]);
        setup(&mut shown);
        shown.session_changed(1, None, None, Some(&incoming), false);
        shown.workspaces[0].sessions[0].session_name.clone()
    };

    // Row 1: Set in Rusterm, first look at a conversation.
    let here_first = |s: &mut Rusterm| s.name_pane(1, "mine").unwrap();
    assert_eq!(
        window_case(&here_first, derived_info("one", "d")).as_deref(),
        Some("mine")
    );
    assert_eq!(
        window_case(&here_first, auto_info("one", "a")).as_deref(),
        Some("mine")
    );
    assert_eq!(
        window_case(&here_first, given_info("one", "g")).as_deref(),
        Some("mine")
    );

    // Row 1 (clear_name): taken away with clear_name, first look at a conversation.
    let cleared_first = |s: &mut Rusterm| {
        let id = s.workspaces[0].sessions[0].tab_id().to_owned();
        s.clear_name(&id);
    };
    assert_eq!(window_case(&cleared_first, derived_info("one", "d")), None);
    assert_eq!(window_case(&cleared_first, auto_info("one", "a")), None);
    assert_eq!(window_case(&cleared_first, given_info("one", "g")), None);

    // Row 2: Set in Rusterm, same conversation shows another name.
    let here_same = |s: &mut Rusterm| {
        s.name_pane(1, "mine").unwrap();
        seen(s, "one", Some("old"));
    };
    assert_eq!(
        window_case(&here_same, derived_info("one", "d")).as_deref(),
        Some("mine")
    );
    assert_eq!(
        window_case(&here_same, auto_info("one", "a")).as_deref(),
        Some("mine")
    );
    assert_eq!(
        window_case(&here_same, given_info("one", "g")).as_deref(),
        Some("g")
    );

    // Row 2 (clear_name): taken away with clear_name, same conversation shows another name.
    let cleared_same = |s: &mut Rusterm| {
        seen(s, "one", Some("old"));
        let id = s.workspaces[0].sessions[0].tab_id().to_owned();
        s.clear_name(&id);
    };
    assert_eq!(window_case(&cleared_same, derived_info("one", "d")), None);
    assert_eq!(window_case(&cleared_same, auto_info("one", "a")), None);
    assert_eq!(
        window_case(&cleared_same, given_info("one", "g")).as_deref(),
        Some("g")
    );

    // Row 3: None, never named in Rusterm.
    let empty = |_: &mut Rusterm| {};
    assert_eq!(
        window_case(&empty, derived_info("one", "d")).as_deref(),
        Some("d")
    );
    assert_eq!(
        window_case(&empty, auto_info("one", "a")).as_deref(),
        Some("a")
    );
    assert_eq!(
        window_case(&empty, given_info("one", "g")).as_deref(),
        Some("g")
    );

    // Row 4: From the same conversation, made up.
    let from_derived = |s: &mut Rusterm| {
        let d = derived_info("one", "d1");
        s.session_changed(1, None, None, Some(&d), false);
    };
    assert_eq!(
        window_case(&from_derived, derived_info("one", "d2")).as_deref(),
        Some("d1")
    );
    assert_eq!(
        window_case(&from_derived, auto_info("one", "a")).as_deref(),
        Some("a")
    );
    assert_eq!(
        window_case(&from_derived, given_info("one", "g")).as_deref(),
        Some("g")
    );

    // Row 5: From the same conversation, automatic.
    let from_auto = |s: &mut Rusterm| {
        let a = auto_info("one", "a1");
        s.session_changed(1, None, None, Some(&a), false);
    };
    assert_eq!(
        window_case(&from_auto, derived_info("one", "d")).as_deref(),
        Some("a1")
    );
    assert_eq!(
        window_case(&from_auto, auto_info("one", "a2")).as_deref(),
        Some("a2")
    );
    assert_eq!(
        window_case(&from_auto, given_info("one", "g")).as_deref(),
        Some("g")
    );

    // Row 6: From the same conversation, given.
    let from_given = |s: &mut Rusterm| {
        let g = given_info("one", "g1");
        s.session_changed(1, None, None, Some(&g), false);
    };
    assert_eq!(
        window_case(&from_given, derived_info("one", "d")).as_deref(),
        Some("g1")
    );
    assert_eq!(
        window_case(&from_given, auto_info("one", "a")).as_deref(),
        Some("g1")
    );
    assert_eq!(
        window_case(&from_given, given_info("one", "g2")).as_deref(),
        Some("g2")
    );

    // Row 7: From another conversation, never named in Rusterm.
    assert_eq!(
        window_case(&from_given, derived_info("two", "d")).as_deref(),
        Some("d")
    );
    assert_eq!(
        window_case(&from_given, auto_info("two", "a")).as_deref(),
        Some("a")
    );
    assert_eq!(
        window_case(&from_given, given_info("two", "g")).as_deref(),
        Some("g")
    );

    // Saved tab cells for names set in Rusterm (rows 1 & 2, and clear_name).
    let saved_case = |tab: serde_json::Value, incoming: ClaudeSessionInfo| {
        let mut tab = tab;
        apply_saved(&mut tab, &incoming);
        tab["session_name"].as_str().map(str::to_owned)
    };
    let here_new = || json!({"session_name": "mine", "named_here": true});
    assert_eq!(
        saved_case(here_new(), derived_info("one", "d")).as_deref(),
        Some("mine")
    );
    assert_eq!(
        saved_case(here_new(), auto_info("one", "a")).as_deref(),
        Some("mine")
    );
    assert_eq!(
        saved_case(here_new(), given_info("one", "g")).as_deref(),
        Some("mine")
    );

    let here_old = || {
        json!({
            "session_name": "mine",
            "named_here": true,
            "claude_name": {"conversation": "one", "name": "old"}
        })
    };
    assert_eq!(
        saved_case(here_old(), derived_info("one", "d")).as_deref(),
        Some("mine")
    );
    assert_eq!(
        saved_case(here_old(), auto_info("one", "a")).as_deref(),
        Some("mine")
    );
    assert_eq!(
        saved_case(here_old(), given_info("one", "g")).as_deref(),
        Some("g")
    );

    let cleared_old = || {
        json!({
            "named_here": true,
            "claude_name": {"conversation": "one", "name": "old"}
        })
    };
    assert_eq!(saved_case(cleared_old(), derived_info("one", "d")), None);
    assert_eq!(saved_case(cleared_old(), auto_info("one", "a")), None);
    assert_eq!(
        saved_case(cleared_old(), given_info("one", "g")).as_deref(),
        Some("g")
    );
}

#[test]
fn an_auto_title_skipped_is_not_remembered_as_a_rename() {
    // Same words as Rusterm name: auto is skipped, later given `/rename` IS remembered.
    let mut shown = window(vec![pane(1, "/x/a")]);
    shown.name_pane(1, "Auto title").unwrap();
    seen(&mut shown, "one", None);
    let auto = auto_info("one", "Auto title");
    shown.session_changed(1, None, None, Some(&auto), false);
    assert_eq!(
        shown.workspaces[0].sessions[0]
            .claude_name
            .as_ref()
            .unwrap()
            .name,
        None
    );
    let given = given_info("one", "Auto title");
    assert!(shown.is_outdated(1, None, None, Some(&given)));
    shown.session_changed(1, None, None, Some(&given), false);
    assert_eq!(
        shown.workspaces[0].sessions[0]
            .claude_name
            .as_ref()
            .unwrap()
            .name
            .as_deref(),
        Some("Auto title")
    );

    // Without Rusterm name: auto title, then user `/rename` to the SAME words,
    // then another auto title must NOT overwrite the user's `/rename`.
    let mut shown = window(vec![pane(1, "/x/a")]);
    let auto1 = auto_info("one", "Same words");
    shown.session_changed(1, None, None, Some(&auto1), false);
    assert_eq!(name(&shown), Some("Same words"));
    let rename = given_info("one", "Same words");
    assert!(shown.is_outdated(1, None, None, Some(&rename)));
    shown.session_changed(1, None, None, Some(&rename), false);
    let auto2 = auto_info("one", "Later auto title");
    shown.session_changed(1, None, None, Some(&auto2), false);
    assert_eq!(name(&shown), Some("Same words"));
}

#[test]
fn an_inner_claude_changes_no_name_in_window_or_saved_tab() {
    // Tab named in Rusterm (e.g. agy or Codex tab).
    let mut shown = window(vec![pane(1, "/x/a")]);
    shown.name_pane(1, "rusterm:worker").unwrap();
    for info in [
        inner_info("inner-1", Some("Auto"), json!({"auto": true})),
        inner_info("inner-1", Some("Named"), json!({})),
        inner_info("inner-1", Some("Renamed"), json!({})),
        inner_info("inner-1", Some("Derived"), json!({"derived": true})),
    ] {
        shown.session_changed(1, None, None, Some(&info), false);
        assert_eq!(name(&shown), Some("rusterm:worker"));
        // Rule 6: conversation id still becomes what detect_if picks.
        assert_eq!(
            shown.workspaces[0].sessions[0].claude_session_id.as_deref(),
            Some("inner-1")
        );
    }
    // Inner ends.
    shown.session_changed(1, None, None, None, false);
    assert_eq!(name(&shown), Some("rusterm:worker"));

    // Tab WITHOUT Rusterm name whose own Claude Code has a name from /rename:
    // stays the same during and after the inner one, while conversation id still updates.
    let mut shown = window(vec![pane(1, "/x/a")]);
    let own = given_info("own", "mine-by-rename");
    shown.session_changed(1, None, None, Some(&own), false);
    assert_eq!(name(&shown), Some("mine-by-rename"));
    let remembered_before = shown.workspaces[0].sessions[0].claude_name.clone();

    let inner_auto = inner_info("inner-1", Some("Inner title"), json!({"auto": true}));
    assert_eq!(
        shown.workspaces[0].sessions[0].session_name.as_deref(),
        Some("mine-by-rename")
    );
    shown.session_changed(1, None, None, Some(&inner_auto), false);
    assert_eq!(name(&shown), Some("mine-by-rename"));
    assert_eq!(
        shown.workspaces[0].sessions[0].claude_name,
        remembered_before
    );
    assert_eq!(
        shown.workspaces[0].sessions[0].claude_session_id.as_deref(),
        Some("inner-1")
    );

    let inner_rename = inner_info("inner-1", Some("Inner rename"), json!({}));
    shown.session_changed(1, None, None, Some(&inner_rename), false);
    assert_eq!(name(&shown), Some("mine-by-rename"));

    // Inner ends: own Claude returns (also with a /rename done while inner ran).
    let own_renamed = given_info("own", "after-inner");
    shown.session_changed(1, None, None, Some(&own_renamed), false);
    assert_eq!(name(&shown), Some("after-inner"));

    // Tab WITHOUT Rusterm name and NO own name (e.g. unnamed agy tab).
    let mut shown = window(vec![pane(1, "/x/a")]);
    shown.session_changed(1, None, None, Some(&inner_rename), false);
    assert_eq!(name(&shown), None);

    // Saved tab (apply_saved) with inner: true leaves session_name and claude_name alone.
    let mut tab = json!({
        "session_name": "rusterm:worker",
        "named_here": true,
        "claude_name": {"conversation": "own", "name": "old"}
    });
    let before = tab.clone();
    apply_saved(&mut tab, &inner_rename);
    assert_eq!(tab, before);
}

#[test]
fn old_and_new_saved_claude_name_files() {
    // Old file without `source` counts as given: auto title stays over it.
    let old_json = json!({"conversation": "one", "name": "old"});
    let old: super::ClaudeName = serde_json::from_value(old_json).unwrap();
    let mut tab = pane(1, "/x/a");
    tab.claude_session_id = Some("one".to_owned());
    tab.session_name = Some("old".to_owned());
    tab.claude_name = Some(old);
    let mut shown = window(vec![tab]);
    let auto = auto_info("one", "Auto title");
    shown.session_changed(1, None, None, Some(&auto), false);
    assert_eq!(name(&shown), Some("old"));

    // New JSON with `source` round-trips, and an older struct without `source`
    // can still read `conversation` and `name`.
    #[derive(serde::Deserialize)]
    struct OldClaudeName {
        conversation: String,
        name: Option<String>,
    }
    let mut shown = window(vec![pane(1, "/x/a")]);
    let auto = auto_info("one", "Auto title");
    shown.session_changed(1, None, None, Some(&auto), false);
    let saved_val = serde_json::to_value(&shown.workspaces[0].sessions[0].claude_name).unwrap();
    let old_reader: OldClaudeName = serde_json::from_value(saved_val.clone()).unwrap();
    assert_eq!(old_reader.conversation, "one");
    assert_eq!(old_reader.name.as_deref(), Some("Auto title"));
    assert_eq!(saved_val["source"], "auto");
}

#[test]
fn unnamed_tab_keeps_claude_name_across_save_and_restart() {
    // 1a. Derived name without named_here: saved and restored, next auto title replaces it.
    let mut shown = window(vec![pane(1, "/x/a")]);
    let derived = derived_info("one", "main-1a");
    shown.session_changed(1, None, None, Some(&derived), false);
    assert_eq!(name(&shown), Some("main-1a"));
    let saved_json = serde_json::to_value(shown.saved()).unwrap();
    assert_eq!(
        saved_json["workspaces"][0]["tabs"][0]["claude_name"],
        json!({"conversation": "one", "name": "main-1a", "source": "derived"})
    );
    let saved = serde_json::from_value(saved_json).unwrap();
    let mut again = Rusterm::restored(&saved, |path| path.display().to_string());
    again.workspaces[0].sessions[0].live = Some(1);
    let auto = auto_info("one", "Auto title");
    again.session_changed(1, None, None, Some(&auto), false);
    assert_eq!(name(&again), Some("Auto title"));

    // 1b. Auto name without named_here: saved and restored, next auto title replaces it.
    let mut shown = window(vec![pane(1, "/x/a")]);
    let auto1 = auto_info("one", "Auto 1");
    shown.session_changed(1, None, None, Some(&auto1), false);
    assert_eq!(name(&shown), Some("Auto 1"));
    let saved = serde_json::from_value(serde_json::to_value(shown.saved()).unwrap()).unwrap();
    let mut again = Rusterm::restored(&saved, |path| path.display().to_string());
    again.workspaces[0].sessions[0].live = Some(1);
    let auto2 = auto_info("one", "Auto 2");
    again.session_changed(1, None, None, Some(&auto2), false);
    assert_eq!(name(&again), Some("Auto 2"));

    // 1c. Given name of outer conversation saved while inner claude holds the id:
    //     after restart, conversation id stays "inner" (#558), and when outer
    //     returns with an auto title, the given name stays.
    let mut shown = window(vec![pane(1, "/x/a")]);
    let outer_given = given_info("outer", "mine-by-rename");
    shown.session_changed(1, None, None, Some(&outer_given), false);
    let inner = inner_info("inner", Some("Inner"), json!({"auto": true}));
    shown.session_changed(1, None, None, Some(&inner), false);
    assert_eq!(
        shown.workspaces[0].sessions[0].claude_session_id.as_deref(),
        Some("inner")
    );
    assert_eq!(name(&shown), Some("mine-by-rename"));
    let saved_json = serde_json::to_value(shown.saved()).unwrap();
    assert_eq!(
        saved_json["workspaces"][0]["tabs"][0]["claude_name"],
        json!({"conversation": "outer", "name": "mine-by-rename"})
    );
    let saved = serde_json::from_value(saved_json).unwrap();
    let mut again = Rusterm::restored(&saved, |path| path.display().to_string());
    again.workspaces[0].sessions[0].live = Some(1);
    assert_eq!(
        again.workspaces[0].sessions[0].claude_session_id.as_deref(),
        Some("inner")
    );
    let outer_auto = auto_info("outer", "Auto outer");
    again.session_changed(1, None, None, Some(&outer_auto), false);
    assert_eq!(name(&again), Some("mine-by-rename"));
}

#[test]
fn outer_name_survives_returning_without_name_after_inner_claude_and_a_b_a_clears() {
    // 1. Outer given name -> inner claude (different id) -> outer without name
    //    -> outer with automatic title: given name stays throughout.
    let mut shown = window(vec![pane(1, "/x/a")]);
    let outer_given = given_info("outer", "mine-by-rename");
    let inner = inner_info("inner", Some("Inner"), json!({}));
    let outer_none = claude("outer", None);
    let outer_auto = auto_info("outer", "Auto outer");

    shown.session_changed(1, None, None, Some(&outer_given), false);
    shown.session_changed(1, None, None, Some(&inner), false);
    assert_eq!(
        shown.workspaces[0].sessions[0].claude_session_id.as_deref(),
        Some("inner")
    );
    assert_eq!(name(&shown), Some("mine-by-rename"));

    shown.session_changed(1, None, None, Some(&outer_none), false);
    assert_eq!(
        shown.workspaces[0].sessions[0].claude_session_id.as_deref(),
        Some("outer")
    );
    assert_eq!(
        name(&shown),
        Some("mine-by-rename"),
        "outer given name must stay when outer returns without a name"
    );
    assert_eq!(
        serde_json::to_value(&shown.workspaces[0].sessions[0].claude_name).unwrap(),
        json!({"conversation": "outer", "name": "mine-by-rename"})
    );

    shown.session_changed(1, None, None, Some(&outer_auto), false);
    assert_eq!(name(&shown), Some("mine-by-rename"));

    // 2. Same with an automatic outer name: kept when outer returns without a
    //    name, then replaced by a newer automatic title.
    let mut shown = window(vec![pane(1, "/x/a")]);
    let outer_auto1 = auto_info("outer", "Auto 1");
    let outer_auto2 = auto_info("outer", "Auto 2");
    shown.session_changed(1, None, None, Some(&outer_auto1), false);
    shown.session_changed(1, None, None, Some(&inner), false);
    shown.session_changed(1, None, None, Some(&outer_none), false);
    assert_eq!(
        name(&shown),
        Some("Auto 1"),
        "outer auto name must stay when outer returns without a name"
    );
    assert_eq!(
        serde_json::to_value(&shown.workspaces[0].sessions[0].claude_name).unwrap(),
        json!({"conversation": "outer", "name": "Auto 1", "source": "auto"})
    );
    shown.session_changed(1, None, None, Some(&outer_auto2), false);
    assert_eq!(name(&shown), Some("Auto 2"));

    // 3. Real non-inner conversation switch A -> B -> A still follows the table:
    //    B clears A's name and replaces claude_name, so A returning without a
    //    name stays None and then takes an automatic title.
    let mut shown = window(vec![pane(1, "/x/a")]);
    let a_given = given_info("a", "name-a");
    let b_none = claude("b", None);
    let a_none = claude("a", None);
    let a_auto = auto_info("a", "Auto A");
    shown.session_changed(1, None, None, Some(&a_given), false);
    shown.session_changed(1, None, None, Some(&b_none), false);
    assert_eq!(name(&shown), None);
    shown.session_changed(1, None, None, Some(&a_none), false);
    assert_eq!(name(&shown), None);
    shown.session_changed(1, None, None, Some(&a_auto), false);
    assert_eq!(name(&shown), Some("Auto A"));
}

#[test]
fn name_owner_table_in_window_and_old_tab_inner_claude() {
    // 48-cell table over:
    //   claude_name: absent | same ("in", "old", given) | other ("other", "old-other", given)
    //   held_id:     same ("in") | other ("held")
    //   named_here:  false | true
    //   found:       None | derived ("d") | auto ("a") | given ("g")
    // Every cell starts with session_name = "curr".
    #[derive(Clone, Copy, Debug)]
    enum SeenKind {
        Absent,
        Same,
        Other,
    }
    #[derive(Clone, Copy, Debug)]
    enum FoundKind {
        None,
        Derived,
        Auto,
        Given,
    }

    for seen_kind in [SeenKind::Absent, SeenKind::Same, SeenKind::Other] {
        for held_same in [false, true] {
            for named_here in [false, true] {
                for found_kind in [
                    FoundKind::None,
                    FoundKind::Derived,
                    FoundKind::Auto,
                    FoundKind::Given,
                ] {
                    let expected = match (named_here, seen_kind, held_same, found_kind) {
                        // Set in Rusterm: stays except a `/rename` on the same remembered conversation.
                        (true, SeenKind::Same, _, FoundKind::Given) => Some("g"),
                        (true, _, _, _) => Some("curr"),
                        // Never named in Rusterm, owner is "in" (claude_name == same, OR absent && held == same).
                        (false, SeenKind::Same, _, FoundKind::Given)
                        | (false, SeenKind::Absent, true, FoundKind::Given) => Some("g"),
                        (false, SeenKind::Same, _, _) | (false, SeenKind::Absent, true, _) => {
                            Some("curr")
                        }
                        // Never named in Rusterm, owner is NOT "in".
                        (false, _, _, FoundKind::None) => None,
                        (false, _, _, FoundKind::Derived) => Some("d"),
                        (false, _, _, FoundKind::Auto) => Some("a"),
                        (false, _, _, FoundKind::Given) => Some("g"),
                    };

                    let mut tab = pane(1, "/x/a");
                    tab.session_name = Some("curr".to_owned());
                    tab.named_here = named_here;
                    tab.claude_session_id = Some(if held_same { "in" } else { "held" }.to_owned());
                    tab.claude_name = match seen_kind {
                        SeenKind::Absent => None,
                        SeenKind::Same => Some(super::ClaudeName {
                            conversation: "in".to_owned(),
                            name: Some("old".to_owned()),
                            source: crate::claude_session::NameSource::Given,
                        }),
                        SeenKind::Other => Some(super::ClaudeName {
                            conversation: "other".to_owned(),
                            name: Some("old-other".to_owned()),
                            source: crate::claude_session::NameSource::Given,
                        }),
                    };
                    let incoming = match found_kind {
                        FoundKind::None => claude("in", None),
                        FoundKind::Derived => derived_info("in", "d"),
                        FoundKind::Auto => auto_info("in", "a"),
                        FoundKind::Given => given_info("in", "g"),
                    };
                    let mut shown = window(vec![tab]);
                    shown.session_changed(1, None, None, Some(&incoming), false);
                    assert_eq!(
                        name(&shown),
                        expected,
                        "window cell seen={seen_kind:?} held_same={held_same} named_here={named_here} found={found_kind:?}"
                    );
                }
            }
        }
    }

    // Older tab with name "name-a" and held id "a" but NO claude_name:
    // when an inner claude "inner" takes the id, the owner "a" is recorded
    // first so "a" keeps its name when it returns without a name.
    let mut tab = pane(1, "/x/a");
    tab.session_name = Some("name-a".to_owned());
    tab.claude_session_id = Some("a".to_owned());
    tab.named_here = false;
    tab.claude_name = None;
    let mut shown = window(vec![tab]);
    let inner = inner_info("inner", Some("Inner"), json!({}));
    shown.session_changed(1, None, None, Some(&inner), false);
    assert_eq!(
        shown.workspaces[0].sessions[0].claude_session_id.as_deref(),
        Some("inner")
    );
    assert_eq!(name(&shown), Some("name-a"));
    assert_eq!(
        serde_json::to_value(&shown.workspaces[0].sessions[0].claude_name).unwrap(),
        json!({"conversation": "a", "name": "name-a"})
    );
    let a_none = claude("a", None);
    shown.session_changed(1, None, None, Some(&a_none), false);
    assert_eq!(
        name(&shown),
        Some("name-a"),
        "older tab must keep name-a when a returns without a name after inner"
    );
    let a_auto = auto_info("a", "Auto A");
    shown.session_changed(1, None, None, Some(&a_auto), false);
    assert_eq!(name(&shown), Some("name-a"));

    // Same for a named_here tab with NO claude_name: inner does NOT write a
    // fake empty claude_name, so a's first look with a given name still stays.
    let mut tab = pane(1, "/x/a");
    tab.session_name = Some("rusterm:worker".to_owned());
    tab.claude_session_id = Some("a".to_owned());
    tab.named_here = true;
    tab.claude_name = None;
    let mut shown = window(vec![tab]);
    shown.session_changed(1, None, None, Some(&inner), false);
    assert!(shown.workspaces[0].sessions[0].claude_name.is_none());
    let a_given = given_info("a", "old-a");
    shown.session_changed(1, None, None, Some(&a_given), false);
    assert_eq!(name(&shown), Some("rusterm:worker"));
}
