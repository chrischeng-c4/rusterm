//! Tests of the screens of the move. `tests/fixtures/rename/screens.json` has
//! the texts of the approved artboards, in their order.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use surface::TextMeasurer;
use surface_app::Runtime;
use surface_wgpu::TextSystem;
use weave_desktop::testing::Harness;
use weave_desktop::{action, WeaveApp};

use crate::move_in::{Around, Confirmation, Progress, Screen, Step, Window};
use crate::move_view::*;
use crate::names::{NEW, OLD};

#[derive(serde::Deserialize)]
struct Artboards {
    screens: BTreeMap<String, Vec<String>>,
}

fn artboards() -> BTreeMap<String, Vec<String>> {
    let text = include_str!("../tests/fixtures/rename/screens.json");
    serde_json::from_str::<Artboards>(text).unwrap().screens
}

/// Answers in the order in which they are asked for, and what was asked.
#[derive(Clone, Default)]
struct Script(Arc<Mutex<Inner>>);

#[derive(Default)]
struct Inner {
    screens: Vec<(Vec<Step>, Screen)>,
    seen: Seen,
    stops: usize,
    asked: Vec<&'static str>,
    services: Vec<Result<(), String>>,
    due: bool,
    /// `check` waits here, so that a test can press while it runs.
    hold: Option<Receiver<()>>,
    /// The work waits here after it told a step.
    after_step: Option<Receiver<()>>,
    relaunch_fails: bool,
    old_refuses: bool,
    without_fails: bool,
}

impl Script {
    fn new(screens: impl IntoIterator<Item = Screen>) -> Self {
        let script = Self::default();
        script.0.lock().unwrap().screens = screens.into_iter().map(|s| (Vec::new(), s)).collect();
        script
    }
    fn seen(self, seen: Seen) -> Self {
        self.0.lock().unwrap().seen = seen;
        self
    }
    fn set(&self, change: impl FnOnce(&mut Inner)) {
        change(&mut self.0.lock().unwrap());
    }
    fn asked(&self) -> Vec<&'static str> {
        self.0.lock().unwrap().asked.clone()
    }
    fn count(&self, what: &str) -> usize {
        self.asked().iter().filter(|asked| **asked == what).count()
    }
    fn next(&self, what: &'static str, steps: &mut dyn FnMut(Progress)) -> Screen {
        let hold = {
            let mut inner = self.0.lock().unwrap();
            inner.asked.push(what);
            (what == "check").then(|| inner.hold.take()).flatten()
        };
        if let Some(hold) = hold {
            let _ = hold.recv_timeout(Duration::from_secs(10));
        }
        let (told, screen) = {
            let mut inner = self.0.lock().unwrap();
            if inner.screens.len() > 1 {
                inner.screens.remove(0)
            } else {
                inner.screens[0].clone()
            }
        };
        let wait = (!told.is_empty())
            .then(|| self.0.lock().unwrap().after_step.take())
            .flatten();
        for step in told {
            steps(Progress { step });
        }
        if let Some(wait) = wait {
            let _ = wait.recv_timeout(Duration::from_secs(10));
        }
        screen
    }
}

impl Work for Script {
    fn start(&mut self, steps: &mut dyn FnMut(Progress)) -> Screen {
        self.next("start", steps)
    }
    fn check(&mut self, steps: &mut dyn FnMut(Progress)) -> Screen {
        self.next("check", steps)
    }
    fn confirm(&mut self, steps: &mut dyn FnMut(Progress)) -> Screen {
        self.next("confirm", steps)
    }
    fn cancel(&mut self) -> Screen {
        self.next("cancel", &mut |_| {})
    }
    fn seen(&mut self, _: &Page) -> Seen {
        self.0.lock().unwrap().seen.clone()
    }
    fn stops(&self) -> usize {
        self.0.lock().unwrap().stops
    }
    fn service_is_due(&self) -> bool {
        self.0.lock().unwrap().due
    }
    fn service(&mut self) -> Result<(), String> {
        let mut inner = self.0.lock().unwrap();
        inner.asked.push("service");
        if inner.services.is_empty() {
            Ok(())
        } else {
            inner.services.remove(0)
        }
    }
    fn leave(&mut self) -> bool {
        let mut inner = self.0.lock().unwrap();
        inner.asked.push("leave");
        !inner.relaunch_fails
    }
    fn open_old(&mut self) -> Option<Page> {
        let mut inner = self.0.lock().unwrap();
        inner.asked.push("open_old");
        inner.old_refuses.then(|| {
            Page::Screen(Screen::FailedAfter {
                reason: "no".into(),
            })
        })
    }
    fn start_without(&mut self) -> Result<(), String> {
        let mut inner = self.0.lock().unwrap();
        inner.asked.push("start_without");
        if inner.without_fails {
            return Err("the disk is full".into());
        }
        Ok(())
    }
}

fn open(script: &Script) -> Harness {
    let work = script.clone();
    Harness::open(1280., 800., move |wake| {
        app_with(move || wake.wake(), &NEW, work)
    })
}

/// The visible texts in their order. A button counts once.
fn texts(harness: &Harness) -> Vec<String> {
    texts_of(harness.runtime())
}

fn texts_of(runtime: &Runtime<WeaveApp>) -> Vec<String> {
    let dom = runtime.dom();
    let mut all: Vec<String> = Vec::new();
    let mut stack = vec![dom.by_id("window").expect("window node")];
    while let Some(id) = stack.pop() {
        let node = dom.get(id).unwrap();
        if node.role() == surface::Role::Text && !node.name().is_empty() {
            all.push(node.name().to_owned());
        }
        let children: Vec<_> = dom.children(id).collect();
        stack.extend(children.into_iter().rev());
    }
    all
}

fn says(harness: &Harness, words: &str) -> bool {
    texts(harness).iter().any(|text| text.contains(words))
}

fn until(harness: &mut Harness, what: &str, mut done: impl FnMut(&Harness) -> bool) {
    for _ in 0..500 {
        harness.draw();
        if done(harness) {
            return;
        }
        harness.take_wake(Duration::from_millis(10));
    }
    panic!("never happened: {what}\n{:#?}", texts(harness));
}

fn press(harness: &mut Harness, id: &str) {
    harness.draw();
    harness.runtime_mut().activate(id).expect(id);
    harness.draw();
}

/// Whether the button is there and does something.
fn is_on(harness: &mut Harness, id: &str) -> bool {
    harness.draw();
    assert!(
        harness.runtime().dom().by_id(id).is_some(),
        "no button {id}: {:#?}",
        texts(harness)
    );
    let dom = harness.runtime().dom();
    dom.by_id(id)
        .is_some_and(|node| !dom.get(node).unwrap().is_disabled())
}

fn found(window: Window) -> Screen {
    Screen::Found { tabs: 9, window }
}

fn around() -> Around {
    Around {
        running: Some(9),
        resumable: 4,
        others: 5,
        unanswered: None,
    }
}

fn seen(back: Back) -> Seen {
    Seen {
        around: around(),
        back,
    }
}

/// After the stop: no tab runs in the old app.
fn stopped(back: Back) -> Seen {
    let mut seen = seen(back);
    seen.around.running = Some(0);
    seen
}

fn confirmation() -> Confirmation {
    Confirmation {
        tabs: 9,
        resumable: 4,
        others: 5,
        unsure: vec!["api-gateway".into()],
        ..Confirmation::default()
    }
}

fn held(profile: Option<(&str, &str)>) -> Back {
    Back::Held(vec![Held {
        name: "api-gateway".into(),
        profile: profile.map(|(name, folder)| (name.into(), folder.into())),
    }])
}

/// The size of the artboards.
const WHOLE: (f32, f32) = (1280., 800.);

/// The app that shows an artboard. "Rename-checking" also needs a press.
pub(crate) fn app_for(
    name: &str,
    size: (f32, f32),
    wake: impl Fn() + Send + Sync + 'static,
) -> WeaveApp {
    let (screen, seen) = match name {
        "Rename-found" | "Rename-checking" => (found(Window::Closed), seen(Back::Refused)),
        "Rename-found-hangar-open" => (found(Window::Open), seen(Back::Refused)),
        "Rename-found-no-tabs" => (
            Screen::FoundNoTabs { window_open: false },
            seen(Back::Refused),
        ),
        "Rename-confirm" => (
            Screen::Confirm(Confirmation {
                background: vec!["shell".into()],
                ..confirmation()
            }),
            seen(Back::Refused),
        ),
        "Rename-confirm-changed" => (
            Screen::Confirm(Confirmation {
                changed: true,
                ..confirmation()
            }),
            seen(Back::Refused),
        ),
        "Rename-failed-before" => (
            Screen::FailedBefore {
                reason: "there is not enough space on the disk".into(),
            },
            seen(Back::Refused),
        ),
        "Rename-cannot-reach" => {
            let mut seen = seen(Back::Refused);
            seen.around.unanswered = Some(10);
            (Screen::CannotReach, seen)
        }
        "Rename-file-unreadable" => (Screen::FileUnreadable, seen(Back::Refused)),
        "Rename-file-missing" => (Screen::FileMissing, seen(Back::Refused)),
        "Rename-still-stopping" => (Screen::StillStopping, seen(Back::Refused)),
        "Rename-hangar-opened" => (Screen::HangarOpened { tabs: 2 }, seen(Back::Refused)),
        "Rename-own-file-appeared" => (Screen::OwnFileAppeared, stopped(Back::Free)),
        "Rename-failed-after" => (Screen::Normal, stopped(Back::Free)),
        "Rename-failed-after-background" => (Screen::Normal, stopped(held(None))),
        "Rename-failed-after-profile" => (
            Screen::Normal,
            stopped(held(Some(("Work", "~/.hangar/profiles/3f2a…/claude")))),
        ),
        "Rename-progress" => (Screen::Normal, seen(Back::Refused)),
        "Rename-done" | "Rename-done-not-resumed" => {
            let arrived = if name == "Rename-done" {
                Arrived {
                    tabs: 9,
                    resumed: 4,
                    held: 1,
                    statistics_lost: true,
                    ..Arrived::default()
                }
            } else {
                Arrived {
                    tabs: 9,
                    resumed: 3,
                    unknown: vec!["api-gateway".into()],
                    sign_in_again: true,
                    ..Arrived::default()
                }
            };
            return WeaveApp::new(wake, move |_| {
                move || arrived_view(&NEW, &arrived, size, action(|| {}), [])
            });
        }
        other => panic!("no state for the artboard {other}"),
    };
    let script = Script::new([screen]).seen(seen);
    let (keep, hold): (Sender<()>, _) = channel();
    script.set(|inner| {
        // The background program is still to be started, and does not.
        inner.due = name.starts_with("Rename-failed-after");
        inner.services = vec![Err("no".into()); 3];
        inner.hold = Some(hold);
        if name == "Rename-progress" {
            // The last step that is told stays on the screen: the work goes on.
            inner.screens = vec![
                (Vec::new(), found(Window::Closed)),
                (Vec::new(), Screen::Confirm(confirmation())),
                (vec![Step::StopWait], Screen::StillStopping),
            ];
            inner.hold = None;
        }
    });
    // `check` waits for it until the test ends.
    std::mem::forget(keep);
    app_with(wake, &NEW, script)
}

fn shown(name: &str) -> Harness {
    let mut harness = Harness::open(1280., 800., |wake| {
        app_for(name, WHOLE, move || wake.wake())
    });
    until(&mut harness, "the first screen", |h| {
        texts(h).len() > 3 && (name == "Rename-progress" || !says(h, "Moving your tabs"))
    });
    if name == "Rename-checking" {
        press(&mut harness, "move-stop");
    }
    harness
}

/// A window with the real fonts. The harness has cells in place of letters, so
/// it cannot tell whether a text fits.
struct Real {
    runtime: Runtime<WeaveApp>,
    fonts: TextSystem,
    size: (f32, f32),
}

impl Real {
    fn open(name: &str, size: (f32, f32)) -> Self {
        let woken = Arc::new(AtomicBool::new(false));
        let wake = Arc::clone(&woken);
        let app = if name == "Rename-progress" {
            WeaveApp::new(
                || {},
                move |_| move || progress_view(&NEW, Doing::Step(Step::StopWait), 9, size),
            )
        } else {
            app_for(name, size, move || wake.store(true, Ordering::Release))
        };
        let mut fonts = TextSystem::default();
        for font in crate::fonts() {
            fonts.add_font(font);
        }
        let runtime = Runtime::new(app).expect("a window");
        let mut real = Self {
            runtime,
            fonts,
            size,
        };
        real.runtime.set_viewport(size.0, size.1).expect("a view");
        for _ in 0..500 {
            if woken.swap(false, Ordering::AcqRel) {
                real.runtime.wake().expect("a view");
            }
            real.draw();
            let shown = texts_of(&real.runtime);
            let steps = shown.iter().any(|text| text.contains("Moving your tabs"));
            if shown.len() > 3 && (name == "Rename-progress" || !steps) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if name == "Rename-checking" {
            real.runtime.activate("move-stop").expect("a button");
        }
        real.draw();
        real
    }

    fn draw(&mut self) {
        for _ in 0..4 {
            self.runtime
                .render_extended(self.size.0, self.size.1, &mut self.fonts)
                .expect("a frame");
        }
    }

    fn wrong(&mut self) -> Vec<String> {
        unreadable(&self.runtime, &mut self.fonts, self.size == WHOLE)
    }
}

/// Each text that is cut, too wide for what it is in, or drawn twice. Unless
/// all of it has to be in sight, a text may be further down in a part that
/// scrolls.
pub(crate) fn unreadable(
    runtime: &Runtime<WeaveApp>,
    fonts: &mut TextSystem,
    in_sight: bool,
) -> Vec<String> {
    let dom = runtime.dom();
    let bounds =
        |id: surface::NodeId| runtime.computed().expect("a layout").nodes[id.index()].bounds;
    let mut wrong = Vec::new();
    let mut left = vec![(dom.by_id("window").unwrap(), Vec::new())];
    while let Some((id, outer)) = left.pop() {
        let node = dom.get(id).unwrap();
        let at = bounds(id);
        let mut within = outer.clone();
        within.push((at, true));
        if !in_sight && node.style().clip {
            within.iter_mut().for_each(|(_, all)| *all = false);
        }
        left.extend(dom.children(id).map(|child| (child, within.clone())));
        let style = node.style().text_style();
        let wide = Some(at.width + 0.5);
        let outside = outer.iter().any(|(outer, all)| {
            at.x < outer.x - 0.5
                || at.x + at.width > outer.x + outer.width + 0.5
                || *all && (at.y < outer.y - 0.5 || at.y + at.height > outer.y + outer.height + 0.5)
        });
        if outside {
            wrong.push(format!("outside of its box, {at:?}: {}", node.name()));
        }
        let height = match (node.text_value(), node.spans()) {
            (Some(_), Some(_)) => {
                wrong.push(format!("drawn twice: {}", node.name()));
                continue;
            }
            (Some(text), None) => fonts.measure_text(text, &style, wide).1,
            (None, Some(spans)) => fonts.measure_spans(spans, &style, wide).1,
            (None, None) => continue,
        };
        if height > at.height + 0.5 {
            wrong.push(format!("cut, {height} in {at:?}: {}", node.name()));
        }
    }
    wrong
}

#[test]
fn every_text_of_a_screen_can_be_read() {
    let mut wrong = Vec::new();
    for size in [WHOLE, (640., 480.), (400., 300.)] {
        for name in artboards().keys() {
            let mut real = Real::open(name, size);
            assert!(texts_of(&real.runtime).len() > 3, "{name} is not shown");
            let all = real.wrong();
            wrong.extend(all.iter().map(|what| format!("{name}, {size:?}: {what}")));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn every_screen_has_the_texts_of_its_artboard() {
    let artboards = artboards();
    assert_eq!(artboards.len(), 19);
    let mut wrong = Vec::new();
    for (name, approved) in &artboards {
        if name == "Rename-progress" {
            continue; // `the_steps_are_shown_while_they_are_done`
        }
        let mut harness = shown(name);
        harness.draw();
        let got = texts(&harness);
        if got != *approved {
            wrong.push(format!(
                "{name}\n  approved {approved:#?}\n  shown {got:#?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn the_steps_are_shown_while_they_are_done() {
    let approved = &artboards()["Rename-progress"];
    let shown = |doing| {
        let mut harness = Harness::open(1280., 800., move |wake| {
            WeaveApp::new(
                move || wake.wake(),
                move |_| move || progress_view(&NEW, doing, 9, WHOLE),
            )
        });
        harness.draw();
        texts(&harness)
    };
    assert_eq!(&shown(Doing::Step(Step::StopWait)), approved);
    // Nothing is said to be stopping before it is.
    let before = shown(Doing::Step(Step::CopyProfiles));
    assert!(before.contains(&"Stop 9 tabs".to_owned()), "{before:?}");
    for doing in [Doing::Step(Step::StopRush), Doing::Service, Doing::Tabs] {
        let after = shown(doing);
        assert!(after.contains(&"9 tabs stopped".to_owned()), "{after:?}");
    }
    let mut without = Harness::open(1280., 800., move |wake| {
        WeaveApp::new(
            move || wake.wake(),
            move |_| move || progress_view(&NEW, Doing::Service, 0, WHOLE),
        )
    });
    without.draw();
    assert!(!texts(&without).iter().any(|text| text.contains("top")));
}

#[test]
fn the_whole_way_asks_once_and_ends_with_a_new_start() {
    let script = Script::new([
        found(Window::Closed),
        Screen::Confirm(confirmation()),
        Screen::Moved(Default::default()),
    ])
    .seen(seen(Back::Refused));
    let mut window = open(&script);
    until(&mut window, "found", |h| says(h, "found your Hangar tabs"));
    assert_eq!(script.asked(), ["start"], "nothing is done without a press");
    press(&mut window, "move-stop");
    until(&mut window, "asked", |h| says(h, "api-gateway"));
    assert_eq!(script.asked(), ["start", "check"]);
    press(&mut window, "move-dialog-confirm");
    until(&mut window, "moved", |_| script.count("leave") == 1);
    until(&mut window, "closed", |_| true);
    assert_eq!(
        script.asked(),
        ["start", "check", "confirm", "service", "leave"]
    );
    let mut closed = false;
    for _ in 0..200 {
        window.draw();
        closed |= window.runtime_mut().take_close();
        window.take_wake(Duration::from_millis(5));
    }
    assert!(closed, "the window ends after the new one was opened");
}

#[test]
fn a_check_that_was_cancelled_shows_no_dialog_later() {
    let script = Script::new([
        found(Window::Closed),
        Screen::Confirm(confirmation()),
        found(Window::Closed),
    ])
    .seen(seen(Back::Refused));
    let (go, hold) = channel();
    script.set(|inner| inner.hold = Some(hold));
    let mut window = open(&script);
    until(&mut window, "found", |h| says(h, "found your Hangar tabs"));
    press(&mut window, "move-stop");
    assert!(says(&window, "Checking Claude conversations…"));
    assert!(!is_on(&mut window, "move-dialog-confirm"));
    press(&mut window, "move-dialog-cancel");
    assert!(!says(&window, "Checking"));
    go.send(()).unwrap();
    until(&mut window, "cancelled", |_| script.count("cancel") == 1);
    for _ in 0..20 {
        window.draw();
        assert!(!says(&window, "move to Rusterm?"));
        window.take_wake(Duration::from_millis(5));
    }
    assert_eq!(script.count("confirm"), 0);
}

#[test]
fn the_button_turns_on_when_the_old_window_is_closed() {
    let script = Script::new([
        found(Window::Open),
        found(Window::Open),
        found(Window::Closed),
    ])
    .seen(seen(Back::Refused));
    let mut window = open(&script);
    until(&mut window, "found", |h| says(h, "Hangar is still open."));
    assert!(!is_on(&mut window, "move-stop"));
    until(&mut window, "closed", |h| !says(h, "Hangar is still open."));
    assert!(is_on(&mut window, "move-stop"));
    // Nothing is waited for now, so nothing is looked at.
    let asked = script.count("start");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(script.count("start"), asked);
}

#[test]
fn a_move_that_ends_while_the_old_window_is_waited_for_goes_on() {
    for ends in [Screen::Moved(Default::default()), Screen::Normal] {
        let script = Script::new([found(Window::Open), ends]).seen(seen(Back::Refused));
        script.set(|inner| inner.due = true);
        let mut window = open(&script);
        until(&mut window, "left", |_| script.count("leave") == 1);
        assert_eq!(script.asked(), ["start", "start", "service", "leave"]);
    }
}

#[test]
fn a_look_shows_the_steps_only_from_the_stop_on() {
    for (step, told) in [(Step::LastCheck, false), (Step::StopSend, true)] {
        let script = Script::new([]).seen(seen(Back::Refused));
        let (go, wait) = channel();
        script.set(|inner| {
            inner.after_step = Some(wait);
            inner.screens = vec![
                (Vec::new(), found(Window::Open)),
                (vec![step], found(Window::Open)),
                (Vec::new(), found(Window::Open)),
            ];
        });
        let mut window = open(&script);
        until(&mut window, "found", |h| says(h, "Hangar is still open."));
        until(&mut window, "looked again", |_| script.count("start") == 2);
        if told {
            until(&mut window, "the steps", |h| says(h, "Moving your tabs"));
        } else {
            for _ in 0..20 {
                window.draw();
                assert!(!says(&window, "Moving your tabs"), "{step:?}");
                window.take_wake(Duration::from_millis(5));
            }
        }
        go.send(()).unwrap();
        // The page is there again, although it is the same as before.
        until(&mut window, "found", |h| says(h, "Hangar is still open."));
    }
}

#[test]
fn tabs_that_ended_before_the_question_are_not_asked_about() {
    let script = Script::new([
        found(Window::Closed),
        Screen::Confirm(Confirmation::default()),
        Screen::FoundNoTabs { window_open: false },
    ])
    .seen(seen(Back::Refused));
    let mut window = open(&script);
    until(&mut window, "found", |h| says(h, "found your Hangar tabs"));
    press(&mut window, "move-stop");
    until(&mut window, "looked", |h| says(h, "No tabs are running"));
    assert_eq!(script.asked(), ["start", "check", "cancel"]);
}

#[test]
fn tabs_that_end_while_the_question_is_open_are_not_asked_about_again() {
    let changed = Confirmation {
        changed: true,
        ..Confirmation::default()
    };
    let script = Script::new([
        found(Window::Closed),
        Screen::Confirm(confirmation()),
        Screen::Confirm(changed),
        Screen::FoundNoTabs { window_open: false },
    ])
    .seen(seen(Back::Refused));
    let mut window = open(&script);
    until(&mut window, "found", |h| says(h, "found your Hangar tabs"));
    press(&mut window, "move-stop");
    until(&mut window, "asked", |h| says(h, "api-gateway"));
    press(&mut window, "move-dialog-confirm");
    until(&mut window, "looked", |h| says(h, "No tabs are running"));
    assert_eq!(script.asked(), ["start", "check", "confirm", "cancel"]);
}

#[test]
fn an_old_window_that_runs_its_tabs_says_that_they_end() {
    let script = Script::new([found(Window::OpenRunsTabs)]).seen(seen(Back::Refused));
    let mut window = open(&script);
    until(&mut window, "found", |h| {
        says(
            h,
            "Hangar is still open. Quit it first. Its tabs end when it closes.",
        )
    });
    assert!(!says(&window, "Your tabs keep running"));
    assert!(!is_on(&mut window, "move-stop"));
}

#[test]
fn without_running_tabs_nothing_is_asked() {
    let script = Script::new([
        Screen::FoundNoTabs { window_open: false },
        Screen::Confirm(Confirmation::default()),
        Screen::Moved(Default::default()),
    ]);
    let mut window = open(&script);
    until(&mut window, "found", |h| says(h, "No tabs are running"));
    press(&mut window, "move-stop");
    until(&mut window, "moved", |_| script.count("leave") == 1);
    assert_eq!(
        script.asked(),
        ["start", "check", "confirm", "service", "leave"]
    );
}

#[test]
fn a_tab_that_appeared_is_asked_about_also_after_the_screen_without_tabs() {
    let script = Script::new([
        Screen::FoundNoTabs { window_open: false },
        Screen::Confirm(confirmation()),
    ]);
    let mut window = open(&script);
    until(&mut window, "found", |h| says(h, "No tabs are running"));
    press(&mut window, "move-stop");
    until(&mut window, "asked", |h| says(h, "Stop all 9 tabs"));
    assert_eq!(script.count("confirm"), 0);
}

#[test]
fn open_hangar_is_off_while_a_conversation_runs_and_turns_on_by_itself() {
    let script = Script::new([Screen::FailedAfter {
        reason: "the new file is missing".into(),
    }])
    .seen(stopped(held(None)));
    let mut window = open(&script);
    until(&mut window, "failed", |h| says(h, "did not finish"));
    assert!(!is_on(&mut window, "move-open-old"));
    assert!(says(
        &window,
        "Your tabs were stopped, but Rusterm did not open them yet: the new file is missing."
    ));
    script.set(|inner| inner.seen = stopped(Back::Free));
    until(&mut window, "free", |h| says(h, "Do not do both."));
    assert!(is_on(&mut window, "move-open-old"));
    assert_eq!(script.count("start"), 1, "looking does not go on");
    press(&mut window, "move-open-old");
    until(&mut window, "opened", |_| script.count("open_old") == 1);
}

#[test]
fn open_hangar_is_off_while_the_old_background_program_lives() {
    let script = Script::new([Screen::FailedAfter {
        reason: "move.json cannot be read".into(),
    }])
    .seen(seen(Back::Refused));
    let mut window = open(&script);
    until(&mut window, "failed", |h| says(h, "did not finish"));
    assert!(!is_on(&mut window, "move-open-old"));
    assert!(!says(&window, "Your tabs were stopped"));
    assert!(says(
        &window,
        "Rusterm did not open your tabs yet: move.json cannot be read."
    ));
    assert!(says(&window, "9 tabs are still running."));
}

/// What is not known is not said.
#[test]
fn tabs_that_cannot_be_counted_are_not_said_to_be_stopped() {
    let mut unknown = seen(Back::Refused);
    unknown.around.running = None;
    let script = Script::new([Screen::FailedAfter {
        reason: "the disk is full".into(),
    }])
    .seen(unknown);
    let mut window = open(&script);
    until(&mut window, "failed", |h| says(h, "did not finish"));
    assert!(says(
        &window,
        "Rusterm did not open your tabs yet: the disk is full."
    ));
    for claim in ["stopped", "still works", "still running"] {
        assert!(!says(&window, claim), "{:#?}", texts(&window));
    }
}

#[test]
fn a_file_that_appeared_before_the_stop_leaves_the_tabs_running() {
    let script = Script::new([Screen::OwnFileAppeared]).seen(seen(Back::Refused));
    let mut window = open(&script);
    until(&mut window, "said", |h| says(h, "not there before"));
    assert!(says(&window, "Rusterm did not open your tabs yet."));
    assert!(says(&window, "9 tabs are still running."));
    assert!(!says(&window, "stopped"));
    let mut unknown = seen(Back::Refused);
    unknown.around.running = None;
    script.set(|inner| inner.seen = unknown);
    until(&mut window, "unknown", |h| !says(h, "still running"));
    assert!(!says(&window, "stopped"));
}

#[test]
fn a_start_without_them_that_failed_speaks_of_no_copy_and_no_stop() {
    let mut without = seen(Back::Refused);
    without.around.running = Some(0);
    for relaunch in [false, true] {
        let script = Script::new([Screen::FileMissing]).seen(without.clone());
        script.set(|inner| {
            inner.without_fails = !relaunch;
            inner.relaunch_fails = relaunch;
        });
        let mut window = open(&script);
        until(&mut window, "said", |h| says(h, "cannot read your Hangar"));
        press(&mut window, "move-without");
        until(&mut window, "failed", |h| says(h, "did not open"));
        for claim in ["copy", "stopped", "still running"] {
            assert!(!says(&window, claim), "{:#?}", texts(&window));
        }
        assert!(is_on(&mut window, "move-again"));
    }
}

#[test]
fn no_other_screen_offers_to_open_hangar() {
    for name in artboards().keys() {
        let approved = &artboards()[name];
        let mut harness = shown(name);
        harness.draw();
        assert_eq!(
            harness.runtime().dom().by_id("move-open-old").is_some(),
            approved.iter().any(|text| text == "Open Hangar"),
            "{name}"
        );
    }
}

#[test]
fn a_hangar_that_did_not_open_leaves_the_window() {
    let script = Script::new([Screen::OwnFileAppeared]).seen(seen(Back::Free));
    script.set(|inner| inner.old_refuses = true);
    let mut window = open(&script);
    until(&mut window, "failed", |h| says(h, "not there before"));
    press(&mut window, "move-open-old");
    until(&mut window, "said", |h| !says(h, "not there before"));
    assert!(!window.runtime_mut().take_close());
}

#[test]
fn try_again_starts_the_service_and_not_the_move() {
    let script = Script::new([Screen::Normal]).seen(seen(Back::Free));
    script.set(|inner| {
        inner.due = true;
        inner.services = vec![Err("no".into()), Ok(())];
    });
    let mut window = open(&script);
    until(&mut window, "failed", |h| {
        says(h, "(rustermd) did not start")
    });
    assert_eq!(script.count("leave"), 0);
    press(&mut window, "move-again");
    until(&mut window, "left", |_| script.count("leave") == 1);
    assert_eq!(
        script.asked(),
        ["start", "service", "start", "service", "leave"]
    );
}

#[test]
fn a_rusterm_that_does_not_open_again_is_said() {
    let script = Script::new([Screen::Moved(Default::default())]).seen(seen(Back::Free));
    script.set(|inner| inner.relaunch_fails = true);
    let mut window = open(&script);
    until(&mut window, "said", |h| says(h, "did not finish"));
    assert!(!window.runtime_mut().take_close());
}

#[test]
fn start_without_them_writes_a_file_and_starts_again() {
    for screen in [Screen::FileMissing, Screen::FileUnreadable] {
        let script = Script::new([screen]).seen(seen(Back::Refused));
        let mut window = open(&script);
        until(&mut window, "said", |h| says(h, "cannot read your Hangar"));
        press(&mut window, "move-without");
        until(&mut window, "left", |_| script.count("leave") == 1);
        assert_eq!(script.asked(), ["start", "start_without", "leave"]);
    }
}

#[test]
fn a_damaged_file_without_running_tabs_has_no_green_line() {
    let mut without = seen(Back::Refused);
    without.around.running = Some(0);
    let script = Script::new([Screen::FileUnreadable]).seen(without);
    let mut window = open(&script);
    until(&mut window, "said", |h| says(h, "is damaged"));
    assert!(!says(&window, "still running"));
}

#[test]
fn one_and_many_are_written_right() {
    let mut one = seen(Back::Refused);
    one.around = Around {
        running: Some(1),
        resumable: 1,
        others: 1,
        unanswered: None,
    };
    let script = Script::new([
        Screen::Found {
            tabs: 1,
            window: Window::Closed,
        },
        Screen::Confirm(Confirmation {
            tabs: 1,
            resumable: 1,
            others: 1,
            no_id: vec!["a".into()],
            unsure: vec!["b".into()],
            background: vec!["c".into(), "d".into()],
            ..Confirmation::default()
        }),
    ])
    .seen(one);
    let mut window = open(&script);
    until(&mut window, "found", |h| {
        says(
            h,
            "1 tab is still running. Closing this window does not stop it.",
        )
    });
    assert!(says(&window, "Moving stops your tab."));
    press(&mut window, "move-stop");
    until(&mut window, "asked", |h| says(h, "in the background"));
    for words in [
        "Stop 1 tab and move to Rusterm?",
        "1 tab has a saved Claude session ID and resumes its conversation.",
        "1 tab has none and reopens as a plain shell.",
        "2 Claude conversations may not be resumed automatically: a, b.",
        "2 Claude conversations run in the background. Rusterm does not open them a second time.",
    ] {
        assert!(says(&window, words), "{words}: {:#?}", texts(&window));
    }
}

#[test]
fn an_unchecked_conversation_is_said_before_the_stop() {
    let script = Script::new([
        found(Window::Closed),
        Screen::Confirm(Confirmation {
            tabs: 9,
            unchecked: Some("no".into()),
            ..Confirmation::default()
        }),
    ])
    .seen(seen(Back::Refused));
    let mut window = open(&script);
    until(&mut window, "found", |h| says(h, "found your Hangar tabs"));
    press(&mut window, "move-stop");
    until(&mut window, "asked", |h| {
        says(h, "Rusterm could not check the Claude conversations.")
    });
}

#[test]
fn the_window_goes_on_drawing_while_the_work_runs() {
    let script = Script::new([found(Window::Closed), Screen::Confirm(confirmation())])
        .seen(seen(Back::Refused));
    let (go, hold) = channel();
    script.set(|inner| inner.hold = Some(hold));
    let mut window = open(&script);
    until(&mut window, "found", |h| says(h, "found your Hangar tabs"));
    let before = std::time::Instant::now();
    press(&mut window, "move-stop");
    window.resize(900., 600.);
    window.draw();
    assert!(before.elapsed() < Duration::from_secs(5));
    assert!(says(&window, "Checking Claude conversations…"));
    go.send(()).unwrap();
    until(&mut window, "asked", |h| says(h, "api-gateway"));
}

#[test]
fn a_file_that_could_not_be_merged_is_named_in_the_report() {
    let mut window = Harness::open(1280., 800., move |wake| {
        WeaveApp::new(
            move || wake.wake(),
            move |_| {
                move || {
                    let arrived = Arrived {
                        tabs: 1,
                        unmerged: Some(PathBuf::from("/x/kept.json")),
                        ..Arrived::default()
                    };
                    arrived_view(&NEW, &arrived, (1280., 800.), action(|| {}), [])
                }
            },
        )
    });
    window.draw();
    assert!(says(&window, "1 tab is open again."));
    assert!(says(&window, "It is kept as /x/kept.json."));
    assert!(!says(&window, "resumed"));
}

fn outside() -> Outside {
    Outside {
        import: Box::new(|_| panic!("imported")),
        start_service: Box::new(|| panic!("started")),
        relaunch: Box::new(|| panic!("opened again")),
        open_old: Box::new(|| panic!("opened the old app")),
    }
}

#[test]
fn with_old_values_nothing_is_found() {
    let env = crate::move_in::Env::of_this_mac(
        &OLD,
        &OLD,
        false,
        &PathBuf::from("/nonexistent"),
        &PathBuf::from("/nonexistent"),
        1,
    );
    assert!(env.is_none());
    let start = begin(
        env,
        outside(),
        std::process::id(),
        &|_| panic!("raised"),
        &|| panic!("started again"),
    );
    assert!(matches!(start, Begin::Usual(None)));
}
