//! One conversation in two tabs (#291). Every folder and process is made up.

use std::time::{Duration, Instant};

use surface_app::Runtime;
use surface_wgpu::TextSystem;
use weave_desktop::testing::Harness;
use weave_desktop::{action, WeaveApp};

use super::*;
use crate::resume_guard::tests::{both, ids, launched, open, rusterm, said, tab, Home};
use crate::resume_notice::State;
use crate::{Program, Rusterm, Session, Workspace};

const TITLE: &str = "This tab’s Claude conversation is also open in another tab";
const AFTER: &str = "What you write in one does not appear in the other.";
const LEFT: &str = "This tab’s Claude conversation is open in another tab";
const NOT_OPENED: &str = "It was not opened a second time.";

/// A tab `id` in whose shell the conversation `claude` runs.
fn runs(id: &str, name: &str, claude: &str) -> Session {
    let mut session = tab(Some(claude), None);
    session.tab_id = id.to_owned();
    session.session_name = Some(name.to_owned());
    session.live = Some(1);
    session
}

fn text(app: &Rusterm, id: &str) -> Option<String> {
    says(app, id).map(|says| says.text)
}

fn goes_to(app: &Rusterm, id: &str) -> Option<String> {
    says(app, id).map(|says| says.go)
}

fn two() -> Rusterm {
    rusterm(vec![runs("a", "api-gateway", "x"), runs("b", "notes", "x")])
}

fn first_of(app: &mut Rusterm, at: usize) -> &mut Session {
    &mut app.workspaces[0].sessions[at]
}

// ----- in each tab that has it ----------------------------------------------

#[test]
fn both_tabs_say_it_and_name_each_other() {
    let app = two();
    let said = says(&app, "a").expect("a notice");
    assert_eq!(said.title, TITLE);
    assert_eq!(said.text, format!("Tab “notes” has it too. {AFTER}"));
    assert_eq!(said.go, "b");
    assert_eq!(
        text(&app, "b"),
        Some(format!("Tab “api-gateway” has it too. {AFTER}"))
    );
    assert_eq!(goes_to(&app, "b").as_deref(), Some("a"));
}

#[test]
fn another_workspace_and_another_profile_are_named() {
    let mut app = rusterm(vec![runs("a", "api-gateway", "x")]);
    let notes = runs("b", "meeting-notes", "x");
    app.workspaces
        .push(Workspace::new("docs-site", vec![notes]));
    assert_eq!(
        text(&app, "a"),
        Some(format!(
            "Tab “meeting-notes” in workspace “docs-site” has it too. {AFTER}"
        ))
    );
    let notes = app.workspaces.pop().unwrap();
    let acme = app.add_profile("Acme").unwrap();
    app.profiles[acme].workspaces.push(notes);
    assert_eq!(
        text(&app, "a"),
        Some(format!(
            "Tab “meeting-notes” in workspace “docs-site” of profile “Acme” has it too. {AFTER}"
        ))
    );
    // And it says it too, though its profile is not the one in view.
    assert!(text(&app, "b").is_some_and(|text| text.contains("profile “Default”")));
}

#[test]
fn more_tabs_are_counted_and_each_names_the_next() {
    let app = rusterm(vec![
        runs("c", "three", "x"),
        runs("a", "one", "x"),
        runs("b", "two", "x"),
    ]);
    assert_eq!(
        text(&app, "a"),
        Some(format!("Tab “two” and 1 more tab have it too. {AFTER}"))
    );
    let around: Vec<_> = ["a", "b", "c"].map(|id| goes_to(&app, id)).into();
    let next = |id: &str| Some(id.to_owned());
    assert_eq!(around, [next("b"), next("c"), next("a")]);
    let mut four = app;
    four.workspaces[0].sessions.push(runs("d", "four", "x"));
    assert!(text(&four, "a").is_some_and(|text| text.starts_with("Tab “two” and 2 more tabs have")));
}

#[test]
fn a_long_name_is_cut_at_its_end() {
    let mut app = rusterm(vec![runs("a", "api", "x")]);
    let long = runs("b", "checkout-platform-payments-worker", "x");
    let name = "client: acme and all of its friends";
    app.workspaces.push(Workspace::new(name, vec![long]));
    let text = text(&app, "a").unwrap();
    assert!(
        text.starts_with(
            "Tab “checkout-platform-paym…” in workspace “client: acme and all o…” has it too."
        ),
        "{text}"
    );
    // One of 23 characters is whole.
    first_of(&mut app, 0).session_name = Some("abcdefghijklmnopqrstuvw".to_owned());
    assert!(super::says(&app, "b").is_some_and(|s| s.text.contains("“abcdefghijklmnopqrstuvw”")));
}

#[test]
fn only_a_tab_in_which_it_runs_counts() {
    type Change = fn(&mut Session);
    let changes: [(&str, Change); 7] = [
        ("not started", |tab| tab.live = None),
        ("ended", |tab| {
            tab.exit = Some(crate::terminal::ExitStatus::Code(0))
        }),
        ("a plain shell", |tab| tab.program = Program::Shell),
        ("another kind of agent", |tab| tab.program = Program::Codex),
        ("waits for it", |tab| {
            tab.waiting_claude_session_id = tab.claude_session_id.take()
        }),
        ("another one", |tab| {
            tab.claude_session_id = Some("y".to_owned())
        }),
        ("none", |tab| tab.claude_session_id = None),
    ];
    for (what, change) in changes {
        let mut app = two();
        change(first_of(&mut app, 1));
        assert_eq!(says(&app, "a"), None, "{what}");
        assert_eq!(says(&app, "b"), None, "{what}");
    }
}

#[test]
fn the_x_hides_it_until_a_tab_changes_its_conversation() {
    let mut app = two();
    app.dismiss_two_tabs("a");
    forget_dismissals(&app);
    assert_eq!(says(&app, "a"), None);
    assert!(says(&app, "b").is_some(), "only in this tab");
    // The other one leaves and comes back.
    first_of(&mut app, 1).claude_session_id = Some("y".to_owned());
    forget_dismissals(&app);
    first_of(&mut app, 1).claude_session_id = Some("x".to_owned());
    forget_dismissals(&app);
    assert!(says(&app, "a").is_some());
    // Both go on to another one together.
    app.dismiss_two_tabs("a");
    for at in 0..2 {
        first_of(&mut app, at).claude_session_id = Some("z".to_owned());
    }
    forget_dismissals(&app);
    assert!(says(&app, "a").is_some());
    // A third one comes.
    app.dismiss_two_tabs("a");
    app.workspaces[0].sessions.push(runs("c", "three", "z"));
    forget_dismissals(&app);
    assert!(says(&app, "a").is_some());
}

#[test]
fn going_there_shows_that_tab_and_changes_no_tab() {
    let mut app = rusterm(vec![runs("a", "api", "x")]);
    let other = vec![tab(None, None), runs("b", "notes", "x")];
    let acme = app.add_profile("Acme").unwrap();
    app.profiles[acme]
        .workspaces
        .push(Workspace::new("docs-site", other));
    app.profiles[acme].filter = "no such".to_owned();
    let all = |app: &Rusterm| -> Vec<_> {
        let desks = app.profiles.iter().flat_map(|p| &p.workspaces);
        desks.flat_map(|w| &w.sessions).map(ids).collect()
    };
    let before = all(&app);
    app.show_tab("b");
    assert_eq!(app.profile_index, acme);
    let shown = app.current().and_then(Workspace::current).unwrap();
    assert_eq!(shown.tab_id, "b");
    assert!(app.visible().contains(&app.selected), "no filter hides it");
    assert_eq!(all(&app), before);
    app.show_tab("gone");
    assert_eq!(app.profile_index, acme);
}

// ----- in a shell that was left behind --------------------------------------

/// Two saved tabs with one conversation, both of which the start has seen.
fn saved_twice() -> Vec<Session> {
    let mut first = tab(Some("x"), None);
    first.tab_id = "a".to_owned();
    first.session_name = Some("api-gateway".to_owned());
    let mut second = tab(Some("x"), None);
    second.tab_id = "b".to_owned();
    vec![first, second]
}

/// The tab `b` gave its conversation up, and says which tab has it.
fn names_the_tab(app: &mut Rusterm) {
    let said = says(app, "b").expect("a notice");
    assert_eq!(said.title, LEFT);
    assert_eq!(said.text, format!("{NOT_OPENED} Tab “api-gateway” has it."));
    assert_eq!(said.go, "a");
    // The ids are as they were before this notice was made.
    assert_eq!(ids(&app.workspaces[0].sessions[1]), both(None, None));
    assert_eq!(app.not_resumed("b"), None);
    // Nobody has it in a tab: as before.
    let gone = app.workspaces[0].sessions.remove(0);
    assert_eq!(says(app, "b"), None);
    let notice = app.notice("b").expect("the notice stays");
    assert_eq!(notice.state, State::Elsewhere);
    // It goes when the tab has a conversation of its own, and stays gone when
    // that Claude ends.
    app.workspaces[0].sessions.insert(0, gone);
    app.workspaces[0].sessions[1].live = Some(77);
    let own = crate::claude_session::ClaudeSessionInfo {
        id: "y".to_owned(),
        name: None,
        resumed: None,
        derived: false,
        auto: false,
        inner: false,
    };
    app.session_changed(77, None, None, Some(&own), false);
    assert_eq!(ids(&app.workspaces[0].sessions[1]).0.as_deref(), Some("y"));
    assert_eq!(app.notice("b"), None);
    assert_eq!(says(app, "b"), None);
    app.session_changed(77, None, None, None, false);
    assert_eq!(app.notice("b"), None);
    assert_eq!(says(app, "b"), None);
}

#[test]
fn a_cold_start_names_the_tab_that_got_the_conversation() {
    let _home = Home::new();
    let (_window, _, sessions) = open(rusterm(Vec::new()), None);
    let mut app = rusterm(saved_twice());
    app.sort_out_saved_tabs(&sessions);
    names_the_tab(&mut app);
}

#[test]
fn a_resume_that_finds_it_taken_names_the_tab_too() {
    let home = Home::new();
    home.write("default", "x", &[said("user")]);
    let mut app = launched(saved_twice());
    names_the_tab(&mut app);
}

#[test]
fn a_tab_that_waits_names_the_tab_that_has_it() {
    let mut app = rusterm(vec![runs("a", "api-gateway", "x"), tab(None, Some("x"))]);
    let id = first_of(&mut app, 1).tab_id.clone();
    let binding = app.profile.binding();
    app.note(&id, "x", State::Elsewhere, &binding);
    let said = says(&app, &id).expect("a notice");
    assert_eq!(said.title, LEFT);
    assert_eq!(said.text, format!("{NOT_OPENED} Tab “api-gateway” has it."));
    // A job has it: the job is named, as before.
    let job = State::Job {
        job: "j1".to_owned(),
        config: "/c".into(),
    };
    app.note(&id, "x", job, &binding);
    assert_eq!(says(&app, &id), None);
}

/// `x` went on as `y`, and another tab has that.
fn went_on() -> Home {
    let home = Home::new();
    home.moved("x", "y");
    home.said("y");
    home
}

/// The tab `b` names the tab `a`, which has the conversation under its new id.
fn names_the_holder_of_the_new_id(app: &Rusterm) {
    let said = says(app, "b").expect("a notice");
    assert_eq!(said.title, LEFT);
    assert_eq!(said.text, format!("{NOT_OPENED} Tab “api-gateway” has it."));
    assert_eq!(said.go, "a");
}

#[test]
fn a_tab_that_gave_up_a_conversation_that_went_on_names_its_holder() {
    let _home = went_on();
    let mut tabs = saved_twice();
    tabs[0].claude_session_id = Some("y".to_owned());
    names_the_holder_of_the_new_id(&launched(tabs));
}

#[test]
fn a_tab_that_waits_for_a_conversation_that_went_on_names_its_holder() {
    let _home = went_on();
    let mut tabs = saved_twice();
    tabs[0].claude_session_id = Some("y".to_owned());
    tabs[1].claude_session_id = None;
    tabs[1].waiting_claude_session_id = Some("x".to_owned());
    names_the_holder_of_the_new_id(&launched(tabs));
}

/// The other tab got it while the disk was read.
#[test]
fn a_resume_that_another_tab_was_first_with_names_it_under_the_new_id() {
    use crate::resume_once::{Found, Look, Pending};
    let home = Home::new();
    let (mut window, state, sessions) = window(&home);
    state.1.update(|h| {
        let tabs = &mut h.workspaces[0].sessions;
        for (tab, id) in tabs.iter_mut().zip(["y", "x"]) {
            tab.program = Program::Claude;
            tab.claude_session_id = Some(id.to_owned());
        }
        tabs[0].session_name = Some("api-gateway".to_owned());
        let wait = Pending {
            tab_id: "b".to_owned(),
            live: tabs[1].live.expect("a shell"),
            binding: h.profile.binding(),
            places: home.places(),
            input_seq: 0,
            user_keys: 0,
            seen: Some("x".to_owned()),
            look: Look::First {
                tab: Box::new(tab(Some("x"), None)),
                held: std::collections::HashSet::new(),
                gone: None,
                left: None,
            },
        };
        let found = Found::Free {
            saved: "x".to_owned(),
            end: "y".to_owned(),
            waiting: None,
        };
        h.resume_confirmed(vec![(wait, found)], &sessions);
    });
    redraw(&mut window);
    state.0.with(names_the_holder_of_the_new_id);
}

// ----- in the window ----------------------------------------------------------

/// A window in which the two shown and unseen tabs run a program that says
/// nothing, and then both have the conversation `x`.
fn window(
    home: &Home,
) -> (
    Harness,
    crate::Shared,
    std::rc::Rc<crate::sessions::Sessions>,
) {
    let bin = home.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("prompt.sh"), "exec sleep 600\n").unwrap();
    let mut second = tab(None, None);
    second.tab_id = "b".to_owned();
    second.session_name = Some("notes".to_owned());
    let mut first = tab(None, None);
    first.tab_id = "a".to_owned();
    let (mut window, state, sessions) = open(rusterm(vec![first, second]), Some(bin));
    // Each tab starts when it is shown.
    redraw(&mut window);
    for at in [1, 0] {
        let id = format!("session-{at}");
        window.runtime_mut().activate(&id).expect("a tab");
        let started = |h: &Rusterm| h.workspaces[0].sessions[at].live.is_some();
        let until = Instant::now() + Duration::from_secs(60);
        while !state.0.with(started) {
            assert!(Instant::now() < until, "no shell");
            std::thread::sleep(Duration::from_millis(20));
            redraw(&mut window);
        }
    }
    (window, state, sessions)
}

fn redraw(window: &mut Harness) {
    window.runtime_mut().wake().expect("a view");
    window.draw();
}

fn has(window: &Harness, id: &str) -> bool {
    window.runtime().dom().by_id(id).is_some()
}

fn both_run_it(state: crate::Shared) {
    state.1.update(|h| {
        for tab in &mut h.workspaces[0].sessions {
            tab.program = Program::Claude;
            tab.claude_session_id = Some("x".to_owned());
        }
    });
}

#[test]
fn the_window_shows_it_without_taking_the_keyboard_and_goes_there() {
    let home = Home::new();
    let (mut window, state, _sessions) = window(&home);
    assert!(!has(&window, "two-tabs-notice"));
    let focused = window.runtime().focused().map(str::to_owned);
    both_run_it(state);
    redraw(&mut window);
    assert!(has(&window, "two-tabs-notice"));
    assert!(has(&window, "two-tabs-dismiss"));
    assert_eq!(window.runtime().focused(), focused.as_deref());
    window
        .runtime_mut()
        .activate("two-tabs-go")
        .expect("the button");
    redraw(&mut window);
    assert_eq!(state.0.with(|h| h.workspaces[0].selected), 1);
    // That tab says it too, and its X hides it.
    assert!(has(&window, "two-tabs-notice"));
    window
        .runtime_mut()
        .activate("two-tabs-dismiss")
        .expect("the X");
    redraw(&mut window);
    assert!(!has(&window, "two-tabs-notice"));
    // It goes by itself when only one tab has the conversation.
    state.1.update(|h| {
        h.workspaces[0].selected = 0;
        h.workspaces[0].sessions[1].claude_session_id = None;
    });
    redraw(&mut window);
    assert!(!has(&window, "two-tabs-notice"));
}

#[test]
fn go_to_that_tab_of_a_shell_that_was_left_behind_shows_it() {
    let home = Home::new();
    let (mut window, state, _sessions) = window(&home);
    state.1.update(|h| {
        let tab = &mut h.workspaces[0].sessions[0];
        tab.program = Program::Claude;
        tab.claude_session_id = Some("x".to_owned());
        let binding = h.profile.binding();
        h.note_left("b", "x", &binding);
        h.workspaces[0].selected = 1;
    });
    redraw(&mut window);
    assert!(has(&window, "resume-notice"));
    window
        .runtime_mut()
        .activate("two-tabs-go")
        .expect("the button");
    redraw(&mut window);
    assert_eq!(state.0.with(|h| h.workspaces[0].selected), 0);
}

#[test]
fn what_the_x_hid_is_shown_again_once_the_tabs_have_changed_and_come_back() {
    let home = Home::new();
    let (mut window, state, _sessions) = window(&home);
    both_run_it(state);
    redraw(&mut window);
    window
        .runtime_mut()
        .activate("two-tabs-dismiss")
        .expect("the X");
    redraw(&mut window);
    assert!(!has(&window, "two-tabs-notice"));
    for id in [None, Some("x".to_owned())] {
        state
            .1
            .update(|h| h.workspaces[0].sessions[1].claude_session_id = id.clone());
        redraw(&mut window);
    }
    assert!(has(&window, "two-tabs-notice"));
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

/// The height of the bar that says `says`, at `width`. Nothing in it is cut.
fn height(says: &Says, width: f32) -> f32 {
    let mut fonts = TextSystem::default();
    for font in crate::fonts() {
        fonts.add_font(font);
    }
    let says = says.clone();
    let app = WeaveApp::new(
        || {},
        move |_| {
            let says = says.clone();
            move || pane(width, bar(&says, action(|| {}), action(|| {})))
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
    let bar = dom.by_id("two-tabs-notice").expect("the bar");
    runtime.computed().unwrap().nodes[bar.index()].bounds.height
}

#[test]
fn the_bar_has_two_lines_of_text_at_the_usual_width_and_wraps_in_a_narrow_one() {
    let mut app = rusterm(vec![runs("a", "api", "x")]);
    let long = runs("b", "checkout-platform-payments-worker", "x");
    app.workspaces
        .push(Workspace::new("client: acme", vec![long]));
    let says = says(&app, "a").expect("a notice");
    // The terminal of a window of 1280, of 900 and of a very narrow one.
    let usual = height(&says, 1000.);
    assert!(usual <= 62., "{usual}");
    let narrow = height(&says, 620.);
    let very = height(&says, 360.);
    assert!(narrow > usual && very > narrow, "{usual} {narrow} {very}");
}

// ----- pictures -------------------------------------------------------------

/// Draws `runtime` with the fonts of Rusterm and writes it as a bitmap with
/// twice the pixels. No window is opened.
fn save(runtime: &mut Runtime<WeaveApp>, size: (f32, f32), name: &str) {
    let folder = std::env::var_os("RUSTERM_TEST_PICTURES").expect("a folder");
    let instance = wgpu::Instance::default();
    let adapter =
        pollster::block_on(surface_wgpu::Renderer::request(&instance, None)).expect("GPU");
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut gpu = pollster::block_on(surface_wgpu::Renderer::new(&adapter, format)).unwrap();
    for font in crate::fonts() {
        gpu.text.add_font(font);
    }
    let mut list = None;
    for _ in 0..8 {
        let frame = runtime.render_extended(size.0, size.1, &mut gpu.text);
        list = Some(frame.expect("a frame"));
    }
    let size = (size.0 as u32 * 2, size.1 as u32 * 2);
    let shot = gpu
        .capture_extended(&list.unwrap(), size.0, size.1, 2.)
        .expect("a picture");
    let mut file = b"BM".to_vec();
    let length = 54 + shot.rgba.len() as u32;
    for word in [length, 0, 54, 40, shot.width, shot.height] {
        file.extend(word.to_le_bytes());
    }
    file.extend([1, 0, 32, 0]);
    file.extend([0; 24]);
    for row in shot.rgba.chunks(shot.width as usize * 4).rev() {
        for pixel in row.chunks(4) {
            file.extend([pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    let path = std::path::PathBuf::from(folder).join(format!("{name}.bmp"));
    std::fs::write(path, file).unwrap();
}

/// The states of the approved artboards, one bar under the other.
fn states() -> Vec<Says> {
    let of = |app: &Rusterm, id: &str| says(app, id).expect("a notice");
    let mut app = rusterm(vec![runs("a", "shell", "x"), runs("b", "api-gateway", "x")]);
    let mut all = vec![of(&app, "a")];
    let notes = runs("b", "meeting-notes", "x");
    app.workspaces[0].sessions.pop();
    app.workspaces
        .push(Workspace::new("docs-site", vec![notes]));
    all.push(of(&app, "a"));
    let notes = app.workspaces.pop().unwrap();
    let acme = app.add_profile("Acme").unwrap();
    app.profiles[acme].workspaces.push(notes);
    all.push(of(&app, "a"));
    let mut three = two();
    three.workspaces[0].sessions.push(runs("c", "three", "x"));
    three.workspaces[0].sessions.push(runs("d", "four", "x"));
    all.push(of(&three, "c"));
    let mut long = rusterm(vec![runs("a", "shell", "x")]);
    let worker = runs("b", "checkout-platform-payments-worker", "x");
    long.workspaces
        .push(Workspace::new("client: acme", vec![worker]));
    all.push(of(&long, "a"));
    all
}

#[test]
#[ignore = "draws on a GPU and writes pictures"]
fn the_notices_in_pictures() {
    // A window has one notice, so each is drawn alone.
    for (at, says) in states().into_iter().enumerate() {
        for width in [1000., 620.] {
            let says = says.clone();
            let app = WeaveApp::new(
                || {},
                move |_| {
                    let says = says.clone();
                    move || pane(width, bar(&says, action(|| {}), action(|| {})))
                },
            );
            let mut runtime = Runtime::new(app).expect("a window");
            runtime.set_viewport(width, 110.).expect("a view");
            save(&mut runtime, (width, 110.), &format!("state-{at}-{width}"));
        }
    }
    let home = Home::new();
    let (mut window, state, _sessions) = window(&home);
    both_run_it(state);
    redraw(&mut window);
    save(window.runtime_mut(), (1280., 800.), "window");
    // The shell that was left behind, which has no conversation of its own.
    state.1.update(|h| {
        let binding = h.profile.binding();
        h.workspaces[0].sessions[0].claude_session_id = None;
        h.workspaces[0].sessions[0].program = Program::Shell;
        h.note_left("a", "x", &binding);
    });
    redraw(&mut window);
    save(window.runtime_mut(), (1280., 800.), "left");
}
