//! The name of a tab, changed in the window (#471, `docs/pane-names.md`).

mod support;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use support::home::Alone;
use support::slow_app::{command, empty_home, grid, wait, App, ECHO};
use support::slow_daemon::SlowDaemon;
use support::start_host::Host;
use surface_app::{
    Event, ImeEvent, Key, KeyPress, Modifiers, PointerButton, PointerInput, PointerPhase,
};

const FIELD: &str = "tab-name-field";
const SETTING: &str = "tab-settings-name";

fn open(tag: &str) -> App {
    empty_home();
    let mut app = App::open(tag);
    app.second_tab();
    app.harness.resize(1400., 700.);
    app.settle();
    app
}

fn has(app: &App, id: &str) -> bool {
    app.harness.runtime().dom().by_id(id).is_some()
}

fn click(app: &mut App, id: &str, count: u8) {
    let runtime = app.harness.runtime();
    let node = runtime.dom().by_id(id).expect(id);
    let at = runtime.computed().expect("a layout").nodes[node.index()].bounds;
    let position = (at.x + at.width / 2., at.y + at.height / 2.);
    for phase in [PointerPhase::Down, PointerPhase::Up] {
        app.harness
            .runtime_mut()
            .dispatch_pointer_input(PointerInput {
                phase,
                button: Some(PointerButton::Primary),
                position,
                bounds: Default::default(),
                modifiers: Modifiers::default(),
                click_count: if phase == PointerPhase::Down {
                    count
                } else {
                    0
                },
            })
            .unwrap_or_else(|e| panic!("{e:?} at {id} {count} {phase:?} {position:?}"));
        app.harness.draw();
    }
}

fn key(app: &mut App, key: Key) {
    let runtime = app.harness.runtime_mut();
    // As the host sends them.
    if key == Key::Escape {
        runtime.dispatch(Event::Cancel).expect("cancel");
    } else if key == Key::Backspace {
        runtime.dispatch(Event::Backspace).expect("backspace");
    } else {
        let press = KeyPress::new(key, Modifiers::default());
        runtime.key(&press).expect("a key");
    }
    app.harness.draw();
}

/// Types over what is selected.
fn type_text(app: &mut App, text: &str) {
    let typed = Event::Text(text.to_owned());
    app.harness.runtime_mut().dispatch(typed).expect("text");
    app.harness.draw();
}

fn name_of(app: &mut App, index: usize) -> Value {
    app.ask("tab.list")["tabs"][index]["session_name"].clone()
}

fn edit(app: &mut App) {
    click(app, "session-name-1", 1);
    click(app, "session-name-1", 2);
    wait(&mut app.harness, "the field", |h| {
        h.runtime().focused() == Some(FIELD)
    });
}

fn terminal_has_keys(app: &mut App) {
    wait(&mut app.harness, "the terminal has the keys", |h| {
        h.runtime()
            .focused()
            .is_some_and(|id| id.starts_with("terminal-input-"))
    });
}

#[test]
fn a_double_click_on_the_name_edits_it_in_its_place() {
    let mut app = open("name-ui-edit");
    click(&mut app, "session-name-1", 1);
    assert!(!has(&app, FIELD), "a single click only selects");

    edit(&mut app);
    // The whole name is selected, so typing takes its place.
    type_text(&mut app, "cart");
    key(&mut app, Key::Enter);
    assert!(!has(&app, FIELD));
    assert_eq!(name_of(&mut app, 1), "cart");
    terminal_has_keys(&mut app);
    app.settle();
    let grid = support::slow_app::grid(&app.harness, 1);
    assert!(!grid.contains("cart"), "{grid}");

    edit(&mut app);
    type_text(&mut app, "other");
    key(&mut app, Key::Escape);
    assert!(!has(&app, FIELD));
    assert_eq!(name_of(&mut app, 1), "cart");
    terminal_has_keys(&mut app);

    // Left empty, the tab shows its folder again.
    edit(&mut app);
    key(&mut app, Key::Backspace);
    key(&mut app, Key::Enter);
    assert_eq!(name_of(&mut app, 1), Value::Null);
}

#[test]
fn a_click_elsewhere_keeps_the_name_and_a_closed_tab_ends_the_edit() {
    let mut app = open("name-ui-away");
    edit(&mut app);
    type_text(&mut app, "kept");
    click(&mut app, "session-0", 1);
    assert!(!has(&app, FIELD));
    assert_eq!(name_of(&mut app, 1), "kept");

    click(&mut app, "session-1", 1);
    edit(&mut app);
    let asked = app.begin(
        "tab.close",
        serde_json::json!({"target": "kept", "force": true}),
    );
    app.end(&asked).expect("closed");
    app.settle();
    assert!(!has(&app, FIELD));
    command(&mut app.harness, "t", false);
    app.harness
        .settle(Duration::from_millis(300), support::PATIENCE);
    assert!(!has(&app, FIELD), "the edit does not come back");
}

#[test]
fn a_name_that_claude_sends_meanwhile_loses_against_the_edit() {
    let mut app = open("name-ui-race");
    edit(&mut app);
    type_text(&mut app, "typed");
    app.call(
        "tab.rename",
        serde_json::json!({"session_id": 1, "session_name": "meanwhile"}),
    );
    app.settle();
    key(&mut app, Key::Enter);
    assert_eq!(name_of(&mut app, 1), "typed");

    // Nothing typed: the name that came meanwhile stays.
    edit(&mut app);
    app.call(
        "tab.rename",
        serde_json::json!({"session_id": 1, "session_name": "newer"}),
    );
    app.settle();
    key(&mut app, Key::Enter);
    assert_eq!(name_of(&mut app, 1), "newer");
}

#[test]
fn tab_settings_has_the_name_and_warns_of_a_name_that_is_taken() {
    let mut app = open("name-ui-settings");
    app.call(
        "tab.rename",
        serde_json::json!({"session_id": 0, "session_name": "web"}),
    );
    command(&mut app.harness, "i", false);
    click(&mut app, "info-auto-nudge", 1);
    wait(&mut app.harness, "the dialog", |h| {
        h.runtime().focused() == Some(SETTING)
    });
    assert!(!has(&app, "tab-settings-name-warning"));
    type_text(&mut app, "web");
    assert!(has(&app, "tab-settings-name-warning"));
    click(&mut app, "tab-settings-close", 1);
    assert_eq!(name_of(&mut app, 1), "web", "a taken name is allowed");

    click(&mut app, "info-auto-nudge", 1);
    wait(&mut app.harness, "the dialog", |h| {
        h.runtime().focused() == Some(SETTING)
    });
    type_text(&mut app, "no");
    key(&mut app, Key::Escape);
    assert!(!has(&app, "tab-settings-dialog"));
    assert_eq!(name_of(&mut app, 1), "web");
}

#[test]
fn composed_text_is_typed_and_its_enter_does_not_end_the_edit() {
    let mut app = open("name-ui-composed");
    edit(&mut app);
    let ime = |app: &mut App, event: ImeEvent| {
        let id = FIELD.to_owned();
        let event = Event::ImeFor { id, event };
        app.harness.runtime_mut().dispatch(event).expect("ime");
        app.harness.draw();
    };
    ime(
        &mut app,
        ImeEvent::Preedit {
            text: "ㄍㄨㄥ".to_owned(),
            selection: None,
        },
    );
    key(&mut app, Key::Enter);
    assert!(
        has(&app, FIELD),
        "the Enter of the composition ended the edit"
    );
    ime(&mut app, ImeEvent::Commit("工作".to_owned()));
    key(&mut app, Key::Enter);
    assert!(!has(&app, FIELD));
    assert_eq!(name_of(&mut app, 1), "工作");
}

/// The bounds of the node `id`: left, top, width, height.
fn bounds(app: &App, id: &str) -> (f32, f32, f32, f32) {
    let runtime = app.harness.runtime();
    let node = runtime.dom().by_id(id).expect(id);
    let at = runtime.computed().expect("a layout").nodes[node.index()].bounds;
    (at.x, at.y, at.width, at.height)
}

/// A primary press and release at `position`.
fn press_at(app: &mut App, position: (f32, f32), count: u8) {
    for (phase, click_count) in [(PointerPhase::Down, count), (PointerPhase::Up, 0)] {
        let input = PointerInput {
            phase,
            button: Some(PointerButton::Primary),
            position,
            bounds: Default::default(),
            modifiers: Modifiers::default(),
            click_count,
        };
        app.harness
            .runtime_mut()
            .dispatch_pointer_input(input)
            .expect("a pointer");
        app.harness.draw();
    }
    app.settle();
}

/// A chord as the host routes it: the field, then the shortcuts of the app.
fn command_key(app: &mut App, key: Key) {
    let mods = Modifiers {
        meta: true,
        ..Modifiers::default()
    };
    let press = KeyPress::new(key, mods);
    let runtime = app.harness.runtime_mut();
    if !runtime.key(&press).expect("a key") {
        runtime.shortcut(&press).expect("a shortcut");
    }
    app.harness.draw();
    app.settle();
}

fn open_tabs(tag: &str, names: &[&str]) -> App {
    let mut app = open(tag);
    for name in names {
        app.call("tab.open", serde_json::json!({"session_name": name}));
        app.settle();
    }
    for (index, name) in ["first-pane", "second-pane"].iter().enumerate() {
        app.call(
            "tab.rename",
            serde_json::json!({"session_id": index, "session_name": name}),
        );
    }
    app.settle();
    app
}

fn count(app: &mut App) -> usize {
    app.ask("tab.list")["tabs"].as_array().expect("tabs").len()
}

fn double_click_edits_only_that_tab(app: &mut App, target: usize, other: usize) {
    for part in [0.1, 0.5, 0.85, 0.97] {
        click(app, &format!("session-{other}"), 1);
        app.settle();
        let tabs = count(app);
        let (x, y, w, h) = bounds(app, &format!("session-name-{target}"));
        let at = (x + w * part, y + h / 2.);
        press_at(app, at, 1);
        press_at(app, at, 2);
        assert_eq!(count(app), tabs, "tab {target} at {part} closed a tab");
        assert!(has(app, FIELD), "tab {target} at {part} has no field");
        type_text(app, &format!("n{target}-{}x", (part * 100.) as u32));
        key(app, Key::Enter);
        app.settle();
        let name = format!("n{target}-{}x", (part * 100.) as u32);
        assert_eq!(name_of(app, target), name.as_str(), "at {part}");
    }
}

#[test]
fn the_second_click_of_a_double_click_belongs_to_the_first_and_closes_nothing() {
    let mut app = open_tabs("name-ui-double", &["third-pane", "fourth-pane"]);
    // The tab on the left of the target loses its x, so the target moves.
    for (target, other) in [(0, 1), (1, 0), (2, 1), (3, 2), (3, 0)] {
        double_click_edits_only_that_tab(&mut app, target, other);
    }
    app.call("tab.pin", serde_json::json!({"target": "0"}));
    app.settle();
    for (target, other) in [(0, 2), (1, 0)] {
        double_click_edits_only_that_tab(&mut app, target, other);
    }
}

#[test]
fn a_double_click_on_an_x_closes_one_tab() {
    let mut app = open_tabs("name-ui-x", &["third-pane", "fourth-pane"]);
    click(&mut app, "session-1", 1);
    app.settle();
    let tabs = count(&mut app);
    let (x, y, w, h) = bounds(&app, "close-1");
    let at = (x + w / 2., y + h / 2.);
    press_at(&mut app, at, 1);
    press_at(&mut app, at, 2);
    press_at(&mut app, at, 3);
    assert_eq!(count(&mut app), tabs - 1);
}

/// The field is modal: the first press outside of it keeps the name and does
/// nothing else.
#[test]
fn a_press_elsewhere_keeps_the_name_and_does_nothing_else() {
    let mut app = open_tabs("name-ui-elsewhere", &["third-pane"]);
    command(&mut app.harness, "i", false);
    click(&mut app, "session-1", 1);
    app.settle();
    let targets = [
        "title-bar",
        "workspace-list",
        "status-bar",
        "inspector-pane",
        "workspace-filter",
        "tab-count",
        "the terminal",
        "session-0",
        "close-1",
        "new-session",
    ];
    for (n, target) in targets.into_iter().enumerate() {
        let tabs = count(&mut app);
        edit(&mut app);
        let name = format!("kept-{n}");
        type_text(&mut app, &name);
        if target == "the terminal" {
            press_at(&mut app, (500., 400.), 1);
        } else {
            click(&mut app, target, 1);
        }
        assert!(!has(&app, FIELD), "{target}: the field is drawn");
        app.settle();
        assert_eq!(name_of(&mut app, 1), name.as_str(), "{target}");
        assert_eq!(count(&mut app), tabs, "{target}");
        assert!(has(&app, "close-1"), "{target} showed another tab");
        assert!(!has(&app, "tab-list"), "{target} opened the list");
        terminal_has_keys(&mut app);
    }
}

/// The field has the keyboard, or it is not drawn. Nothing that is typed while
/// it is drawn reaches the terminal.
fn no_key_passes_the_field(app: &mut App, after: &str) {
    app.settle();
    if !has(app, FIELD) {
        return;
    }
    let focused = app.harness.runtime().focused().map(str::to_owned);
    assert_eq!(focused.as_deref(), Some(FIELD), "after {after}");
    type_text(app, "secretq");
    key(app, Key::Enter);
    app.settle();
    let grid = grid(&app.harness, 1);
    assert!(!grid.contains("secretq"), "after {after}: {grid}");
}

#[test]
fn no_key_reaches_the_terminal_while_the_field_is_drawn() {
    let mut app = open_tabs("name-ui-keys", &[]);
    click(&mut app, "session-1", 1);
    for letter in [",", "p", "f"] {
        edit(&mut app);
        command(&mut app.harness, letter, false);
        app.settle();
        key(&mut app, Key::Escape);
        no_key_passes_the_field(&mut app, &format!("Command+{letter}"));
        key(&mut app, Key::Escape);
        app.settle();
    }

    edit(&mut app);
    let (x, y, w, h) = bounds(&app, "session-0");
    for phase in [PointerPhase::Down, PointerPhase::Up] {
        let input = PointerInput {
            phase,
            button: Some(PointerButton::Secondary),
            position: (x + w / 2., y + h / 2.),
            bounds: Default::default(),
            modifiers: Modifiers::default(),
            click_count: 1,
        };
        app.harness
            .runtime_mut()
            .dispatch_pointer_input(input)
            .expect("a pointer");
        app.harness.draw();
    }
    app.settle();
    key(&mut app, Key::Escape);
    no_key_passes_the_field(&mut app, "a right click");
    key(&mut app, Key::Escape);
    app.settle();

    let question = serde_json::json!({"questions": [{
        "name": "Login",
        "question": "Which sign-in?",
        "options": [
            {"label": "Google", "description": "About Google."},
            {"label": "Email", "description": "About Email."}
        ]
    }]});
    let spawn_ask = |app: &mut App| {
        let tab = app.ask("tab.list")["tabs"][1].clone();
        let mut asked = Command::new(env!("CARGO_BIN_EXE_rusterm"))
            .alone()
            .env("RUSTERM_SOCKET", &app.control)
            .env("RUSTERM_SESSION_ID", tab["session_id"].to_string())
            .env(
                "RUSTERM_PROFILE_ID",
                tab["profile_id"].as_str().expect("a profile"),
            )
            .arg("ask")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the command");
        let input = asked.stdin.take().expect("its input");
        std::io::Write::write_all(&mut { input }, question.to_string().as_bytes()).expect("asked");
        asked
    };

    // Collapsed Inspector: arriving question shows waiting dot without stealing
    // focus from FIELD or mounting a duplicate panel below the terminal.
    edit(&mut app);
    let mut warm = spawn_ask(&mut app);
    wait(&mut app.harness, "the waiting dot", |h| {
        h.runtime().dom().by_id("inspector-waiting-dot").is_some()
    });
    assert_eq!(
        app.harness.runtime().focused(),
        Some(FIELD),
        "arriving question while collapsed must not steal focus from FIELD"
    );
    assert!(
        !has(&app, "ask-panel"),
        "collapsed Inspector must not mount ask-panel below the terminal"
    );
    no_key_passes_the_field(&mut app, "a waiting question while collapsed");

    // Warm up the shell tab's Questions page, cancel warm ask, and dismiss notice.
    key(&mut app, Key::Escape);
    app.settle();
    if !has(&app, "inspector-pane") {
        click(&mut app, "inspector-toggle-btn", 1);
    }
    wait(&mut app.harness, "inspector pane", |h| {
        h.runtime().dom().by_id("inspector-pane").is_some()
    });
    if !has(&app, "inspector-questions") {
        wait(&mut app.harness, "questions section", |h| {
            h.runtime()
                .dom()
                .by_id("inspector-section-questions")
                .is_some()
        });
        click(&mut app, "inspector-section-questions", 1);
    }
    wait(&mut app.harness, "questions page", |h| {
        h.runtime().dom().by_id("inspector-questions").is_some()
    });
    let _ = warm.kill();
    let _ = warm.wait();
    wait(&mut app.harness, "cancel notice", |h| {
        h.runtime().dom().by_id("ask-notice").is_some()
    });
    click(&mut app, "ask-notice-dismiss", 1);
    wait(&mut app.harness, "notice gone", |h| {
        h.runtime().dom().by_id("ask-notice").is_none()
    });

    // With Questions open, edit FIELD and send a second question: ask-panel
    // mounts in the Inspector without stealing focus or leaking keys to PTY.
    edit(&mut app);
    let mut asked = spawn_ask(&mut app);
    wait(&mut app.harness, "the question", |h| {
        h.runtime().dom().by_id("ask-panel").is_some()
    });
    assert_eq!(
        app.harness.runtime().focused(),
        Some(FIELD),
        "arriving question with Questions open must not steal focus from FIELD"
    );
    no_key_passes_the_field(&mut app, "a question");
    let _ = asked.kill();
    let _ = asked.wait();
}

#[test]
fn tab_and_shift_command_arrows_work_in_the_field() {
    let mut app = open("name-ui-tab-key");
    edit(&mut app);
    type_text(&mut app, "abc");
    let mods = Modifiers {
        meta: true,
        shift: true,
        ..Modifiers::default()
    };
    let press = KeyPress::new(Key::ArrowLeft, mods);
    app.harness.runtime_mut().key(&press).expect("a key");
    app.harness.draw();
    type_text(&mut app, "z");
    key(&mut app, Key::Tab);
    app.settle();
    assert!(!has(&app, FIELD));
    assert_eq!(name_of(&mut app, 1), "z");
}

#[test]
fn a_tab_that_is_left_keeps_what_the_field_held() {
    let mut app = open("name-ui-left");
    edit(&mut app);
    type_text(&mut app, "left");
    let asked = app.begin("tab.focus", serde_json::json!({"target": "0"}));
    app.end(&asked).expect("focused");
    app.settle();
    assert!(!has(&app, FIELD));
    assert_eq!(name_of(&mut app, 1), "left");
    click(&mut app, "session-1", 1);
    app.settle();
    assert!(!has(&app, FIELD), "the edit does not come back");
}

#[test]
fn tab_settings_of_a_closed_tab_goes_with_it() {
    let mut app = open("name-ui-closed");
    command(&mut app.harness, "i", false);
    click(&mut app, "info-auto-nudge", 1);
    wait(&mut app.harness, "the dialog", |h| {
        h.runtime().focused() == Some(SETTING)
    });
    let asked = app.begin(
        "tab.close",
        serde_json::json!({"target": "1", "force": true}),
    );
    app.end(&asked).expect("closed");
    app.settle();
    assert!(!has(&app, "tab-settings-dialog"));
    terminal_has_keys(&mut app);
}

#[test]
fn a_double_click_beside_the_name_opens_no_field_and_closes_nothing() {
    let mut app = open_tabs("name-ui-beside", &["third-pane"]);
    click(&mut app, "session-0", 1);
    app.settle();
    let tabs = count(&mut app);
    for part in ["the icon", "the padding"] {
        let (x, y, w, h) = match part {
            "the icon" => bounds(&app, "session-1-status"),
            _ => bounds(&app, "session-1"),
        };
        let dx = if part == "the icon" { w / 2. } else { 3. };
        press_at(&mut app, (x + dx, y + h / 2.), 1);
        press_at(&mut app, (x + dx, y + h / 2.), 2);
        assert!(!has(&app, FIELD), "{part}");
        assert_eq!(count(&mut app), tabs, "{part}");
        click(&mut app, "session-0", 1);
        app.settle();
    }
}

/// The host counts a second press within 5 points as a double click. Wherever
/// it lands, it reaches no x.
#[test]
fn a_second_press_a_little_beside_the_first_closes_nothing() {
    let mut app = open_tabs("name-ui-offset", &["third-pane"]);
    for (dx, dy) in [(4.5, 0.), (5., 0.), (-4.5, 0.), (0., 4.5), (3.5, 3.5)] {
        for part in 0..20 {
            click(&mut app, "session-0", 1);
            app.settle();
            let tabs = count(&mut app);
            let (x, y, w, h) = bounds(&app, "session-name-1");
            let at = (x + w * part as f32 / 20., y + h / 2.);
            press_at(&mut app, at, 1);
            press_at(&mut app, (at.0 + dx, at.1 + dy), 2);
            assert_eq!(count(&mut app), tabs, "{dx},{dy} at {part}/20");
            if has(&app, FIELD) {
                key(&mut app, Key::Escape);
                app.settle();
            }
        }
    }
}

#[test]
fn a_double_click_in_the_field_is_for_its_text() {
    let mut app = open("name-ui-inside");
    click(&mut app, "session-1", 1);
    app.settle();
    let (x, y, w, h) = bounds(&app, "session-name-1");
    let at = (x + w / 2., y + h / 2.);
    press_at(&mut app, at, 1);
    press_at(&mut app, at, 2);
    type_text(&mut app, "word");
    press_at(&mut app, at, 1);
    press_at(&mut app, at, 2);
    // The word is selected, so typing takes its place.
    type_text(&mut app, "other");
    key(&mut app, Key::Enter);
    assert_eq!(name_of(&mut app, 1), "other");
}

#[test]
fn a_press_elsewhere_first_drops_composed_text_and_then_ends_the_edit() {
    let mut app = open("name-ui-preedit");
    edit(&mut app);
    type_text(&mut app, "base");
    let event = ImeEvent::Preedit {
        text: "ㄍㄨㄥ".to_owned(),
        selection: None,
    };
    let id = FIELD.to_owned();
    let event = Event::ImeFor { id, event };
    app.harness.runtime_mut().dispatch(event).expect("ime");
    app.harness.draw();
    press_at(&mut app, (500., 400.), 1);
    // Surface takes the first press to drop the composition, and the app does
    // not see it.
    assert!(has(&app, FIELD));
    assert_eq!(app.harness.runtime().focused(), Some(FIELD));
    press_at(&mut app, (500., 400.), 1);
    assert!(!has(&app, FIELD), "the field is drawn");
    assert_eq!(name_of(&mut app, 1), "base");
    terminal_has_keys(&mut app);
}

#[test]
fn app_settings_over_tab_settings_keeps_the_typed_name() {
    let mut app = open("name-ui-over");
    command(&mut app.harness, "i", false);
    click(&mut app, "info-auto-nudge", 1);
    wait(&mut app.harness, "the dialog", |h| {
        h.runtime().focused() == Some(SETTING)
    });
    type_text(&mut app, "typed");
    command(&mut app.harness, ",", false);
    app.settle();
    assert!(!has(&app, "tab-settings-dialog"));
    assert_eq!(name_of(&mut app, 1), "typed");
}

#[test]
fn a_field_shows_the_start_of_its_name_also_after_a_long_one() {
    let mut app = open("name-ui-scroll");
    let long = "一個很長很長很長很長很長很長很長很長的名字";
    for name in [long, "abc"] {
        app.call(
            "tab.rename",
            serde_json::json!({"session_id": 1, "session_name": name}),
        );
        app.settle();
        edit(&mut app);
        let (x, _, _, _) = bounds(&app, FIELD);
        let snapshot = app.harness.runtime().input_snapshot().expect("a field");
        let caret = snapshot.caret.expect("a caret");
        assert!(
            caret.x >= x - 1. && caret.x < x + 10.,
            "{name}: the caret is at {} in a field at {x}",
            caret.x
        );
        key(&mut app, Key::Escape);
        app.settle();
    }
}

#[test]
fn command_arrows_stay_in_a_name_field() {
    let mut app = open("name-ui-arrows");
    edit(&mut app);
    type_text(&mut app, "abc");
    for arrow in [Key::ArrowLeft, Key::ArrowUp] {
        command_key(&mut app, arrow);
        assert!(has(&app, FIELD), "the tab changed");
    }
    type_text(&mut app, "x");
    command_key(&mut app, Key::ArrowRight);
    command_key(&mut app, Key::ArrowDown);
    type_text(&mut app, "y");
    key(&mut app, Key::Enter);
    assert_eq!(name_of(&mut app, 1), "xabcy");

    command(&mut app.harness, "i", false);
    click(&mut app, "info-auto-nudge", 1);
    wait(&mut app.harness, "the dialog", |h| {
        h.runtime().focused() == Some(SETTING)
    });
    type_text(&mut app, "abc");
    command_key(&mut app, Key::ArrowLeft);
    type_text(&mut app, "x");
    command_key(&mut app, Key::ArrowRight);
    type_text(&mut app, "y");
    click(&mut app, "tab-settings-close", 1);
    assert_eq!(name_of(&mut app, 1), "xabcy");
}

#[test]
fn a_refused_name_keeps_the_field_of_the_strip_open() {
    let mut app = open("name-ui-refused");
    for refused in ["3".to_owned(), "@all".to_owned(), "a".repeat(129)] {
        edit(&mut app);
        type_text(&mut app, &refused);
        key(&mut app, Key::Enter);
        app.settle();
        assert!(has(&app, FIELD), "{refused}");
        assert_eq!(name_of(&mut app, 1), Value::Null, "{refused}");
        key(&mut app, Key::Escape);
        app.settle();
        assert!(!has(&app, FIELD));
    }
}

#[test]
fn a_focus_from_outside_leaves_tab_settings_with_its_tab() {
    let mut app = open("name-ui-focus");
    command(&mut app.harness, "i", false);
    click(&mut app, "info-auto-nudge", 1);
    wait(&mut app.harness, "the dialog", |h| {
        h.runtime().focused() == Some(SETTING)
    });
    type_text(&mut app, "typed");
    let asked = app.begin("tab.focus", serde_json::json!({"target": "0"}));
    app.end(&asked).expect("focused");
    app.settle();
    assert!(has(&app, "tab-settings-dialog"));
    click(&mut app, "tab-settings-close", 1);
    assert_eq!(name_of(&mut app, 1), "typed");
    assert_eq!(name_of(&mut app, 0), Value::Null);
}

#[test]
fn the_folder_name_of_a_tab_without_a_name_is_taken_too() {
    let mut app = open("name-ui-folder");
    let folder = app.ask("tab.list")["tabs"][0]["name"]
        .as_str()
        .expect("a name")
        .to_owned();
    command(&mut app.harness, "i", false);
    click(&mut app, "info-auto-nudge", 1);
    wait(&mut app.harness, "the dialog", |h| {
        h.runtime().focused() == Some(SETTING)
    });
    type_text(&mut app, &folder);
    assert!(has(&app, "tab-settings-name-warning"));
}

#[test]
fn a_narrow_window_shows_the_whole_field_and_the_x() {
    let mut app = open_tabs("name-ui-room", &["third-pane", "fourth-pane", "fifth-pane"]);
    app.harness.resize(900., 600.);
    app.settle();
    for index in [0, 4] {
        // The keys of the app show the first and the last tab, and the strip
        // scrolls to them.
        for _ in 0..8 {
            if has(&app, &format!("close-{index}")) {
                break;
            }
            command_key(&mut app, Key::ArrowRight);
        }
        // The scroll takes more than one frame.
        for _ in 0..3 {
            app.harness.draw();
            app.settle();
        }
        let (x, y, w, h) = bounds(&app, &format!("session-name-{index}"));
        let at = (x + w / 2., y + h / 2.);
        press_at(&mut app, at, 1);
        press_at(&mut app, at, 2);
        app.settle();
        let (left, _, width, _) = bounds(&app, "tabs");
        for id in ["tab-name-edit", "close-0"] {
            let id = id.replace("close-0", &format!("close-{index}"));
            let (x, _, w, _) = bounds(&app, &id);
            assert!(
                x >= left - 1. && x + w <= left + width + 1.,
                "{id} at {x}+{w} in {left}+{width}"
            );
        }
        key(&mut app, Key::Escape);
        app.settle();
    }
}

/// A window on the `rustermd` that is running, with the tabs of `file`.
fn window(daemon: PathBuf, control: PathBuf, file: PathBuf) -> weave_desktop::testing::Harness {
    weave_desktop::testing::Harness::open(1000., 600., move |wake| {
        rusterm::live_app_with_daemon_and_control(
            move || wake.wake(),
            || {
                Ok(rusterm::Launch {
                    options: support::sh(ECHO),
                    fallback: false,
                })
            },
            surface_platform::Clipboard::memory(),
            Some(file),
            Arc::new(rusterm::notify::NoopNotifier),
            daemon,
            Some(control),
        )
    })
}

fn saved_names(file: &Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    let saved: Value = serde_json::from_str(&text).unwrap_or_default();
    let mut names = Vec::new();
    let mut left = vec![&saved];
    while let Some(value) = left.pop() {
        match value {
            Value::Object(object) => {
                names.extend(object.get("session_name").cloned());
                left.extend(object.values());
            }
            Value::Array(array) => left.extend(array),
            _ => {}
        }
    }
    names
}

/// From the double click to a command that finds the tab by its name, after
/// the window was started again.
#[test]
fn a_name_typed_in_the_window_is_saved_and_reaches_the_tab_after_a_restart() {
    empty_home();
    let folder = std::env::temp_dir().join(format!("rusterm-name-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&folder).expect("a folder");
    let file = folder.join("workspaces.json");
    let clipboard = surface_platform::Clipboard::memory();
    let mut app = App::keeping("name-ui-e2e", clipboard, Some(file.clone()), |_| {});
    app.second_tab();
    app.settle();
    app.print(1, "marker");

    click(&mut app, "session-name-1", 1);
    edit(&mut app);
    type_text(&mut app, "cart");
    key(&mut app, Key::Enter);
    wait(&mut app.harness, "the saved name", |_| {
        saved_names(&file).contains(&Value::from("cart"))
    });

    // The window goes, and `rustermd` keeps the terminals.
    let control = app.control.with_extension("again");
    let gone = std::mem::replace(
        &mut app.harness,
        window(app.daemon.socket.clone(), control.clone(), file.clone()),
    );
    drop(gone);
    app.control = control.clone();
    wait(&mut app.harness, "the tab again", |h| {
        grid(h, 1).contains("got-marker")
    });
    app.settle();
    assert_eq!(name_of(&mut app, 1), "cart");

    let mut read = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .alone()
        .env("RUSTERM_SOCKET", &control)
        .args(["tab", "read", "cart"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the command");
    let deadline = Instant::now() + support::PATIENCE;
    while read.try_wait().expect("the command").is_none() {
        app.harness.take_wake(Duration::from_millis(5));
        assert!(Instant::now() < deadline, "no answer");
    }
    let read = read.wait_with_output().expect("its output");
    let out = String::from_utf8_lossy(&read.stdout);
    assert!(
        read.status.success() && out.contains("got-marker"),
        "{out}{}",
        String::from_utf8_lossy(&read.stderr)
    );
    let _ = std::fs::remove_dir_all(folder);
}

/// The states of the design as pictures, drawn on the GPU with no window.
/// `RUSTERM_TEST_PICTURES` is the folder for them.
#[test]
#[ignore = "draws on a GPU and writes pictures"]
fn the_states_in_pictures() {
    let folder = std::env::var_os("RUSTERM_TEST_PICTURES").expect("a folder");
    let folder = std::path::PathBuf::from(folder);
    empty_home();
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        ..Default::default()
    });
    let adapter = pollster::block_on(surface_wgpu::Renderer::request(&instance, None)).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut gpu = pollster::block_on(surface_wgpu::Renderer::new(&adapter, format)).unwrap();
    let mut text = std::mem::take(&mut gpu.text);
    for font in rusterm::fonts() {
        text.add_font(font);
    }
    let daemon = SlowDaemon::start("name-pictures");
    let control = daemon.socket.with_extension("ctl");
    let mut host = Host::measured(text, daemon.socket.clone(), support::sh(ECHO), None);
    host.wait("tab", |h| h.grid(0).contains("ready"));

    let ask = |host: &mut Painted, method: &'static str, params: Value| {
        let (send, answer) = std::sync::mpsc::channel();
        let control = control.clone();
        std::thread::spawn(move || {
            let _ = send.send(rusterm::control::send_request(&control, method, params));
        });
        loop {
            host.serve(Duration::from_millis(10));
            if let Ok(answer) = answer.try_recv() {
                return answer.expect(method);
            }
        }
    };
    let name = serde_json::json!({"session_id": 0, "session_name": "web-checkout"});
    ask(&mut host, "tab.rename", name);
    for name in ["payments-worker", "cart-review"] {
        let params = serde_json::json!({"session_name": name});
        ask(&mut host, "tab.open", params);
    }
    host.serve_for(Duration::from_millis(500));

    let wide = (1200., 800.);
    let mut picture = |host: &mut Painted, (w, h): (f32, f32), file: &str| {
        layout(host, (w, h));
        let frame = host.runtime.render_extended(w, h, &mut host.text).unwrap();
        std::mem::swap(&mut gpu.text, &mut host.text);
        let shot = gpu.capture_extended(&frame, w as u32 * 2, h as u32 * 2, 2.);
        std::mem::swap(&mut gpu.text, &mut host.text);
        let shot = shot.unwrap();
        bitmap(&folder.join(file), shot.width, shot.height, &shot.rgba);
    };

    layout(&mut host, wide);
    press(&mut host, "session-name-2", 1);
    press(&mut host, "session-name-2", 2);
    picture(&mut host, wide, "1-field.bmp");
    picture(&mut host, (640., 600.), "1-field-narrow.bmp");
    layout(&mut host, wide);
    let enter = KeyPress::new(Key::Enter, Modifiers::default());
    host.runtime.key(&enter).unwrap();
    picture(&mut host, wide, "2-kept.bmp");

    host.command("i");
    layout(&mut host, wide);
    press(&mut host, "info-auto-nudge", 1);
    picture(&mut host, wide, "5-settings.bmp");
    host.runtime.dispatch(Event::Backspace).unwrap();
    picture(&mut host, wide, "3-empty.bmp");
    let typed = Event::Text("web-checkout".to_owned());
    host.runtime.dispatch(typed).unwrap();
    picture(&mut host, wide, "4-taken.bmp");

    host.runtime.dispatch(Event::Cancel).unwrap();
    layout(&mut host, wide);
    let long = "一個很長很長很長很長很長很長很長很長的名字";
    for (name, file) in [(long, "6-long-name.bmp"), ("abc", "6-after-long.bmp")] {
        let params = serde_json::json!({"session_id": 2, "session_name": name});
        ask(&mut host, "tab.rename", params);
        layout(&mut host, wide);
        press(&mut host, "session-name-2", 1);
        press(&mut host, "session-name-2", 2);
        picture(&mut host, wide, file);
        host.runtime.dispatch(Event::Cancel).unwrap();
        layout(&mut host, wide);
    }
    press(&mut host, "session-name-2", 1);
    press(&mut host, "session-name-2", 2);
    let typed = Event::Text("@all".to_owned());
    host.runtime.dispatch(typed).unwrap();
    host.runtime.key(&enter).unwrap();
    picture(&mut host, wide, "7-refused.bmp");
    host.runtime.dispatch(Event::Cancel).unwrap();

    let low = (900., 600.);
    layout(&mut host, low);
    press(&mut host, "session-name-2", 1);
    press(&mut host, "session-name-2", 2);
    for _ in 0..3 {
        host.serve_for(Duration::from_millis(100));
        layout(&mut host, low);
    }
    picture(&mut host, low, "8-900x600.bmp");
}

type Painted = Host<surface_wgpu::TextSystem>;

/// Lays out at the size of the picture, which a press then hits.
fn layout(host: &mut Painted, (w, h): (f32, f32)) {
    for _ in 0..3 {
        host.runtime.render_extended(w, h, &mut host.text).unwrap();
    }
}

fn press(host: &mut Painted, id: &str, count: u8) {
    let node = host.runtime.dom().by_id(id).expect(id);
    let at = host.runtime.computed().expect("a layout").nodes[node.index()].bounds;
    let position = (at.x + at.width / 2., at.y + at.height / 2.);
    for (phase, click_count) in [(PointerPhase::Down, count), (PointerPhase::Up, 0)] {
        let input = PointerInput {
            phase,
            button: Some(PointerButton::Primary),
            position,
            bounds: Default::default(),
            modifiers: Modifiers::default(),
            click_count,
        };
        host.runtime
            .dispatch_pointer_input(input)
            .expect("a pointer");
        layout(host, (1200., 800.));
    }
}

/// A bitmap needs no library: the size, then the rows from the bottom.
fn bitmap(path: &std::path::Path, width: u32, height: u32, rgba: &[u8]) {
    let mut file = b"BM".to_vec();
    let length = 54 + rgba.len() as u32;
    for word in [length, 0, 54, 40, width, height] {
        file.extend(word.to_le_bytes());
    }
    file.extend([1, 0, 32, 0]);
    file.extend([0; 24]);
    for row in rgba.chunks(width as usize * 4).rev() {
        for pixel in row.chunks(4) {
            file.extend([pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    std::fs::write(path, file).unwrap();
}
