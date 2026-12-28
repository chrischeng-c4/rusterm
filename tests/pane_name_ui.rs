//! The name of a tab, changed in the window (#471, `docs/pane-names.md`).

mod support;

use std::time::Duration;

use serde_json::Value;
use support::slow_app::{command, empty_home, wait, App, ECHO};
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
