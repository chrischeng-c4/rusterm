//! Every control that takes the keyboard focus shows it (#390): its ring has
//! at least 3:1 against what is outside it, and a ring in the Secondary color
//! against what is inside it too. The controls are found by moving
//! the focus with Tab and the arrow keys, and the tree is read afterwards, so
//! that a new control needs no line here. A press with the mouse shows no ring;
//! the next key does.

mod support;

use std::collections::{BTreeMap, BTreeSet};

use rusterm::terminal::SpawnOptions;
use rusterm::{Launch, Program, Rusterm, Session, Status, Workspace};
use support::home::Alone;
use support::{sh, Metrics, Window};
use surface::{Color, ExtendedPaintOp, NodeId, PaintOp, Rect};
use surface_app::{EditKey, Event, Key, KeyPress, Modifiers, Runtime};
use weave_desktop::testing::Harness;
use weave_desktop::WeaveApp;

const SIZE: (f32, f32) = (1280., 800.);
/// The least contrast of a ring with what is beside it (WCAG 1.4.11).
const LEAST: f64 = 3.;
/// The Secondary color of the theme: the one color of all rings, but for a
/// control with a fill that this color has less than `LEAST` against.
const SECONDARY: Color = Color(0x38, 0xbd, 0xf8, 255);
/// The ring of such a control, the light color of text. The fill of such a
/// button is light too, so this ring is told from what is around the button,
/// and only that is measured. A dark ring would be told from the fill alone:
/// it looks like the button got smaller.
const ON_A_LIGHT_FILL: Color = Color(0xe1, 0xe8, 0xec, 255);
/// The sort bar of the list of all tabs takes no key: Tab closes the menu and
/// the arrows stay in the rows. A ring is drawn for the keyboard only.
const NOT_BY_KEY: &str = "tab-sort-";
/// The terminal shows its focus with its cursor, and has no ring.
const NO_RING: &[&str] = &["terminal-input-", "terminal-screen-", "starting-input"];

type Shown = Runtime<WeaveApp>;

fn no_ring(id: &str) -> bool {
    NO_RING.iter().any(|prefix| id.starts_with(prefix))
}

fn render(shown: &mut Shown, clock: &mut f64) -> Vec<ExtendedPaintOp> {
    // Far enough on for every spring to have come to rest.
    for _ in 0..2 {
        *clock += 10_000.;
        shown.set_time(*clock);
        shown
            .render_extended(SIZE.0, SIZE.1, &mut Metrics)
            .expect("the view is valid");
    }
    *clock += 10_000.;
    shown.set_time(*clock);
    shown
        .render_extended(SIZE.0, SIZE.1, &mut Metrics)
        .expect("the view is valid")
        .ops()
        .to_vec()
}

/// A ring, or something that looks like one.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Outline {
    rect: Rect,
    color: Color,
    width: f32,
    /// Where it is in the display list.
    at: usize,
    /// The filled outline of a text field of Surface.
    field: bool,
}

impl Outline {
    fn same(&self, other: &Outline) -> bool {
        self.rect == other.rect && self.color == other.color && self.width == other.width
    }
}

fn outlines(ops: &[ExtendedPaintOp]) -> Vec<Outline> {
    let mut found = Vec::new();
    let legacy: Vec<Option<&PaintOp>> = ops
        .iter()
        .map(|op| match op {
            ExtendedPaintOp::Legacy(op) => Some(op),
            // Static text that wraps at words (v0.24.0). No screen of Rusterm has one: the settings, the inspector and the tabs were looked at (#410).
            ExtendedPaintOp::WrappedText(_) => None,
            _ => None,
        })
        .collect();
    // Surface draws the outline of a text field as a filled contour.
    for (at, op) in ops.iter().enumerate() {
        if let ExtendedPaintOp::FillPath(path) = op {
            if path.color().3 == 255 {
                found.push(Outline {
                    rect: path.rect(),
                    color: path.color(),
                    width: 2.,
                    at,
                    field: true,
                });
            }
        }
    }
    for (at, op) in legacy.iter().enumerate() {
        match op {
            Some(PaintOp::Stroke {
                rect, width, color, ..
            })
            | Some(PaintOp::ShapeStroke {
                rect, width, color, ..
            }) => found.push(Outline {
                rect: *rect,
                color: *color,
                width: *width,
                at,
                field: false,
            }),
            // The four edges of a node without a shape: top, bottom, left,
            // right, each 2px.
            Some(PaintOp::Quad {
                rect: top, color, ..
            }) if top.height == 2. => {
                let edge = |i: usize| match legacy.get(at + i) {
                    Some(Some(PaintOp::Quad { rect, color: c, .. })) if c == color => Some(*rect),
                    _ => None,
                };
                let (Some(bottom), Some(left), Some(right)) = (edge(1), edge(2), edge(3)) else {
                    continue;
                };
                if bottom.width == top.width && left.width == 2. && right.width == 2. {
                    found.push(Outline {
                        rect: Rect::new(top.x, top.y, top.width, left.height),
                        color: *color,
                        width: 2.,
                        at,
                        field: false,
                    });
                }
            }
            _ => {}
        }
    }
    found
}

fn bounds(shown: &Shown, node: NodeId) -> Rect {
    shown.computed().expect("a layout").nodes[node.index()].bounds
}

/// Whether `ring` is around `of`: each edge within 8px.
fn around(ring: Rect, of: Rect) -> bool {
    let near = |a: f32, b: f32| (a - b).abs() <= 8.;
    near(ring.x, of.x)
        && near(ring.y, of.y)
        && near(ring.x + ring.width, of.x + of.width)
        && near(ring.y + ring.height, of.y + of.height)
}

fn inside(rect: Rect, x: f32, y: f32) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

fn over(top: Color, below: Color, opacity: f32) -> Color {
    let part = f32::from(top.3) / 255. * opacity;
    let mix = |t: u8, b: u8| (f32::from(t) * part + f32::from(b) * (1. - part)).round() as u8;
    Color(
        mix(top.0, below.0),
        mix(top.1, below.1),
        mix(top.2, below.2),
        255,
    )
}

/// The color at a point before the operation `end`.
fn color_at(ops: &[ExtendedPaintOp], end: usize, x: f32, y: f32) -> Color {
    let mut color = Color(0, 0, 0, 255);
    let mut opacity = vec![1.];
    for op in &ops[..end] {
        match op {
            ExtendedPaintOp::BeginOpacityGroup { opacity: o } => {
                opacity.push(opacity.last().unwrap() * o)
            }
            ExtendedPaintOp::BeginTransformGroup { .. } => opacity.push(*opacity.last().unwrap()),
            ExtendedPaintOp::EndOpacityGroup => {
                opacity.pop();
            }
            ExtendedPaintOp::Legacy(
                PaintOp::Quad {
                    rect,
                    clip,
                    color: fill,
                    ..
                }
                | PaintOp::Shape {
                    rect,
                    clip,
                    color: fill,
                    ..
                },
            ) if inside(*rect, x, y) && inside(*clip, x, y) => {
                color = over(*fill, color, *opacity.last().unwrap());
            }
            ExtendedPaintOp::WrappedText(_) => {}
            _ => {}
        }
    }
    color
}

fn luminance(color: Color) -> f64 {
    let linear = |channel: u8| {
        let part = f64::from(channel) / 255.;
        if part <= 0.040_45 {
            part / 12.92
        } else {
            ((part + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(color.0) + 0.7152 * linear(color.1) + 0.0722 * linear(color.2)
}

fn contrast(one: Color, other: Color) -> f64 {
    let (one, other) = (luminance(one), luminance(other));
    (one.max(other) + 0.05) / (one.min(other) + 0.05)
}

/// The least contrast of the ring with what is beside its four edges, and
/// that color. `out` is how far from the edge of the ring to look: below zero
/// is outside it. Points outside the window are left out.
fn least_beside(ops: &[ExtendedPaintOp], ring: Outline, end: usize, out: f32) -> (f64, Color) {
    let r = ring.rect;
    let (cx, cy) = (r.x + r.width / 2., r.y + r.height / 2.);
    [
        (r.x + out, cy),
        (r.x + r.width - out, cy),
        (cx, r.y + out),
        (cx, r.y + r.height - out),
    ]
    .into_iter()
    .filter(|(x, y)| (0. ..SIZE.0).contains(x) && (0. ..SIZE.1).contains(y))
    .map(|(x, y)| {
        let beside = color_at(ops, end, x, y);
        (contrast(over(ring.color, beside, 1.), beside), beside)
    })
    .min_by(|a, b| a.0.total_cmp(&b.0))
    .expect("an edge in the window")
}

/// Why the ring cannot be seen, or has not the color it is to have.
fn fault(ops: &[ExtendedPaintOp], ring: Outline) -> Option<String> {
    // Inside: what the ring was drawn on. Outside: all that the frame paints
    // there, also what comes after the ring.
    let (inner, inside) = least_beside(ops, ring, ring.at, ring.width + 0.5);
    let (outer, outside) = least_beside(ops, ring, ops.len(), -1.5);
    let Color(r, g, b, _) = ring.color;
    let at = |what: &str, ratio: f64, Color(br, bg, bb, _): Color| {
        Some(format!(
            "ring rgb({r},{g},{b}) {what} rgb({br},{bg},{bb}) is {ratio:.2}:1"
        ))
    };
    if outer < LEAST {
        return at("beside", outer, outside);
    }
    let dark_for_secondary = contrast(SECONDARY, inside) < LEAST;
    match ring.color {
        SECONDARY if inner < LEAST => at("on", inner, inside),
        SECONDARY => None,
        ON_A_LIGHT_FILL if dark_for_secondary => None,
        _ => at("is another color, on", inner, inside),
    }
}

/// What is wrong with the controls of one scene, by control.
#[derive(Default)]
struct Found {
    wrong: BTreeMap<String, String>,
    seen: BTreeSet<String>,
}

struct Stop {
    id: String,
    ops: Vec<ExtendedPaintOp>,
    around: Vec<Rect>,
}

fn stop(shown: &mut Shown, clock: &mut f64) -> Option<Stop> {
    let id = shown.focused()?.to_owned();
    let ops = render(shown, clock);
    let dom = shown.dom();
    let around = [id.clone(), format!("{id}-focus-ring"), format!("{id}-face")]
        .iter()
        .filter_map(|id| dom.by_id(id))
        .map(|node| bounds(shown, node))
        .collect();
    Some(Stop { id, ops, around })
}

fn judge(stop: &Stop, before: &[ExtendedPaintOp], only: bool, found: &mut Found) {
    found.seen.insert(stop.id.clone());
    if no_ring(&stop.id) {
        return;
    }
    let old = outlines(before);
    let near: Vec<Outline> = outlines(&stop.ops)
        .into_iter()
        .filter(|o| o.color.3 > 0 && stop.around.iter().any(|a| around(o.rect, *a)))
        .collect();
    let new = near
        .iter()
        .rev()
        .find(|o| only || !old.iter().any(|b| b.same(o)))
        .copied();
    match new {
        None => {
            found.wrong.insert(stop.id.clone(), "no ring".to_owned());
        }
        Some(ring) => {
            if let Some(why) = fault(&stop.ops, ring) {
                found.wrong.insert(stop.id.clone(), why);
            }
        }
    }
}

fn tab(shown: &mut Shown) {
    shown
        .dispatch(Event::FocusNext { reverse: false })
        .expect("Tab");
}

/// An arrow key, as a menu takes it, or else as a group of choices does.
fn arrow(shown: &mut Shown, key: Key, edit: EditKey) {
    let press = KeyPress::new(key, Modifiers::default());
    if !shown.key(&press).expect("the key is handled") {
        shown
            .dispatch(Event::Edit {
                key: edit,
                extend: false,
                by_word: false,
            })
            .expect("the key is handled");
    }
}

/// The controls under `root` that Tab or the arrows have to reach.
fn controls(shown: &Shown, root: &str) -> Vec<String> {
    let dom = shown.dom();
    let mut left = vec![dom.by_id(root).unwrap_or_else(|| panic!("no {root}"))];
    let mut ids = Vec::new();
    while let Some(node) = left.pop() {
        let data = dom.get(node).expect("a node");
        if let Some(id) = data.stable_id() {
            let size = bounds(shown, node);
            if data.is_focusable() && data.is_tab_stop() && size.width > 0. && size.height > 0. {
                ids.push(id.to_owned());
            }
        }
        left.extend(dom.children(node));
    }
    ids
}

struct Walk {
    clock: f64,
    stops: Vec<Stop>,
    visited: BTreeSet<String>,
}

impl Walk {
    /// Whether the focus is on a control that it was not on before.
    fn here(&mut self, shown: &mut Shown) -> bool {
        match stop(shown, &mut self.clock) {
            Some(here) if self.visited.insert(here.id.clone()) => {
                self.stops.push(here);
                true
            }
            _ => false,
        }
    }

    /// The arrows from where the focus is, as long as they lead further.
    fn arrows(&mut self, shown: &mut Shown) {
        if shown.focused().is_some_and(no_ring) {
            return;
        }
        for (key, edit) in [
            (Key::ArrowDown, EditKey::Down),
            (Key::ArrowRight, EditKey::Right),
            (Key::ArrowUp, EditKey::Up),
            (Key::ArrowLeft, EditKey::Left),
        ] {
            for _ in 0..60 {
                let was = shown.focused().map(str::to_owned);
                arrow(shown, key.clone(), edit);
                render(shown, &mut self.clock);
                if shown.focused().map(str::to_owned) == was || !self.here(shown) {
                    break;
                }
            }
        }
    }
}

trait Screen {
    fn shown(&mut self) -> &mut Shown;
}

impl Screen for Harness {
    fn shown(&mut self) -> &mut Shown {
        self.runtime_mut()
    }
}

impl Screen for Window {
    fn shown(&mut self) -> &mut Shown {
        self.runtime_mut()
    }
}

/// The rings around `node` in this frame, but for the outline of a text field
/// of Surface, which Material shows after a press too.
fn rings_around(shown: &Shown, ops: &[ExtendedPaintOp], id: &str, fields: bool) -> usize {
    let dom = shown.dom();
    let around_it: Vec<Rect> = [
        id.to_owned(),
        format!("{id}-focus-ring"),
        format!("{id}-face"),
    ]
    .iter()
    .filter_map(|id| dom.by_id(id))
    .map(|node| bounds(shown, node))
    .collect();
    outlines(ops)
        .into_iter()
        .filter(|o| fields || !o.field)
        .filter(|o| o.color == SECONDARY || o.color == ON_A_LIGHT_FILL)
        .filter(|o| around_it.iter().any(|a| around(o.rect, *a)))
        .count()
}

/// Lets the mouse go outside the window: no control is activated.
fn take_back(shown: &mut Shown) {
    shown
        .dispatch(Event::PointerUp { x: -10., y: -10. })
        .expect("a press taken back");
}

/// Presses the mouse on the control. No test here lets the mouse go on a
/// control: that would activate it, and a control can stop all tabs or open a
/// panel of macOS. The activation by the mouse does not show a ring either.
fn press_on(shown: &mut Shown, id: &str) -> bool {
    let Some(node) = shown.dom().by_id(id) else {
        return false;
    };
    let at = bounds(shown, node);
    let y = at.y + at.height / 2.;
    // A tab and a row have buttons of their own on them.
    for x in [0.5, 0.25, 0.1, 0.9] {
        let x = at.x + at.width * x;
        shown
            .dispatch(Event::PointerDown { x, y })
            .expect("a press");
        if shown.focused() == Some(id) {
            return true;
        }
        take_back(shown);
    }
    false
}

/// What is wrong when the mouse, and then the keyboard, is at the control.
fn mouse_then_key(shown: &mut Shown, clock: &mut f64, id: &str) -> Option<String> {
    render(shown, clock);
    // A component of Surface has a face of its own, and Surface says when its
    // ring shows. It is not pressed here.
    if shown.dom().by_id(&format!("{id}-face")).is_some() {
        return None;
    }
    let at = |shown: &Shown| shown.dom().by_id(id).map(|node| bounds(shown, node));
    let before = at(shown);
    if !press_on(shown, id) {
        let focused = shown.focused().map(str::to_owned);
        render(shown, clock);
        return Some(format!(
            "a press of the mouse does not reach it: at {before:?}, then {:?}, focus on {focused:?}",
            at(shown)
        ));
    }
    let ops = render(shown, clock);
    if rings_around(shown, &ops, id, false) > 0 {
        return Some("a ring after a press of the mouse".to_owned());
    }
    take_back(shown);
    for _ in 0..4 {
        tab(shown);
        render(shown, clock);
        if !shown.focused().is_some_and(no_ring) {
            break;
        }
    }
    let next = shown.focused()?.to_owned();
    if no_ring(&next) {
        return None;
    }
    let ops = render(shown, clock);
    (rings_around(shown, &ops, &next, true) == 0).then(|| format!("no ring on {next} after Tab"))
}

/// Scrolls `profile-content` (if present and `id` lies outside its bounds) so
/// that `mouse_then_key` tests real mouse reachability on scrollable dialogs.
fn scroll_into_view(shown: &mut Shown, id: &str) {
    let Some(content) = shown.dom().by_id("profile-content") else {
        return;
    };
    let Some(target) = shown.dom().by_id(id) else {
        return;
    };
    let mut stack = vec![content];
    let mut inside = false;
    while let Some(node) = stack.pop() {
        if node == target {
            inside = true;
            break;
        }
        stack.extend(shown.dom().children(node));
    }
    if !inside {
        return;
    }
    let cb = bounds(shown, content);
    let tb = bounds(shown, target);
    if tb.y >= cb.y && tb.y + tb.height <= cb.y + cb.height {
        return;
    }
    let dy = if tb.y < cb.y {
        tb.y - cb.y - 8.
    } else {
        (tb.y + tb.height) - (cb.y + cb.height) + 8.
    };
    shown
        .dispatch(Event::Scroll {
            x: cb.x + cb.width / 2.,
            y: cb.y + cb.height / 2.,
            delta_x: 0.,
            delta_y: dy,
        })
        .expect("scroll");
}

/// Moves the focus through all it reaches under `root`, and judges each ring
/// against the picture that had the focus somewhere else. Then presses the
/// mouse on each. `own` is a control that only this scene has: without it the
/// scene did not open.
fn crawl<S: Screen>(make: impl Fn() -> S, root: &str, own: &str) -> Found {
    let mut screen = make();
    let shown = screen.shown();
    let mut walk = Walk {
        clock: 0.,
        stops: Vec::new(),
        visited: BTreeSet::new(),
    };
    let mut found = Found::default();
    let mut before = render(shown, &mut walk.clock);
    // The tree says which controls there are: none may be left out.
    let all = controls(shown, root);

    // A menu has the focus already, and closes at Tab: its arrows first.
    walk.arrows(shown);
    let mut misses = 0;
    while misses <= 8 && walk.stops.len() < 200 {
        tab(shown);
        render(shown, &mut walk.clock);
        if shown.dom().by_id(root).is_none() {
            break;
        }
        misses = if walk.here(shown) { 0 } else { misses + 1 };
        walk.arrows(shown);
    }
    let stops = walk.stops;
    // The first stop is compared with the last one, so that a ring that was
    // there before the first key is new as well.
    if stops.len() > 1 {
        before = stops.last().expect("a stop").ops.clone();
    }
    // A dialog with one control has no other picture to compare with.
    let only = stops.len() == 1;
    for stop in &stops {
        judge(stop, &before, only, &mut found);
        before = stop.ops.clone();
    }

    assert!(
        found.seen.contains(own),
        "no {own} took the focus in {root}: {:?}",
        found.seen
    );
    for id in &all {
        if !found.seen.contains(id) && !no_ring(id) && !id.starts_with(NOT_BY_KEY) {
            found
                .wrong
                .insert(id.clone(), "never got the focus".to_owned());
        }
    }

    let mut screen = make();
    let mut clock = 0.;
    for id in all {
        if no_ring(&id) || id.starts_with(NOT_BY_KEY) {
            continue;
        }
        render(screen.shown(), &mut clock);
        // A menu closes at Tab, and earlier tabs may have scrolled a dialog.
        if screen.shown().dom().by_id(root).is_none() || screen.shown().dom().by_id(&id).is_none() {
            screen = make();
            clock = 0.;
        }
        scroll_into_view(screen.shown(), &id);
        render(screen.shown(), &mut clock);
        if let Some(why) = mouse_then_key(screen.shown(), &mut clock, &id) {
            found.wrong.entry(id).or_insert(why);
        }
    }
    found
}

fn model(profiles: &[&str]) -> Rusterm {
    let tab = |name: &str, status| {
        Session::new(
            &format!("~/dev/{name}"),
            Some("main"),
            Program::Claude,
            status,
        )
    };
    let mut rusterm = Rusterm::new(vec![
        Workspace::new(
            "one",
            vec![
                tab("alpha", Status::Idle),
                tab("beta", Status::Running),
                tab("gamma", Status::Waiting),
            ],
        ),
        Workspace::new("two", vec![tab("delta", Status::Done)]),
    ]);
    for name in profiles {
        rusterm.add_profile(name).expect("a new name");
    }
    rusterm.select_profile(0);
    rusterm
}

/// The window on made-up tabs, after a press on each of `open`.
fn sample(open: &[&str]) -> Harness {
    let rusterm = model(&["Work"]);
    let mut window = Harness::open(SIZE.0, SIZE.1, move |wake| {
        rusterm::app(move || wake.wake(), rusterm)
    });
    window.draw();
    for id in open {
        window.runtime_mut().activate(id).expect("a control");
        window.draw();
        window.draw();
    }
    window
}

/// Some dialogs read the disk after they open. Until the answer is taken they
/// have other controls, at other places. Only a wake brings it, so it is in
/// every window of a scene or in none.
fn taken_read(window: &mut Window, opener: &str) {
    match opener {
        // The new tab asks for the name of a worktree until it knows that the
        // folder is no repository.
        "quick-open-tab" => {
            window.wait("read of the folder", |w| !w.has("quick-tab-worktree-input"))
        }
        // The list of the folders in the home.
        "new-workspace" => window.wait("list of the folders", |w| w.has("folder-list")),
        other => panic!("{other} is not known to read or not"),
    }
}

/// The window with running programs, after `open`.
fn live(open: impl FnOnce(&mut Window)) -> Window {
    let mut window = Window::launching(|| {
        Ok(Launch {
            options: sh("echo ready; exec cat"),
            fallback: true,
        })
    });
    window.resize(SIZE.0, SIZE.1);
    window.see("ready");
    open(&mut window);
    window.draw();
    window.draw();
    window
}

/// The window with a running program started in `cwd`, after `open`.
fn live_in(cwd: std::path::PathBuf, open: impl FnOnce(&mut Window)) -> Window {
    let mut window = Window::launching(move || {
        let mut options = SpawnOptions::new("/bin/sh", cwd.clone())
            .args(["-c", "echo ready; exec cat"])
            .env("PATH", "/usr/bin:/bin")
            .env("PS1", "$ ");
        options.alone();
        Ok(Launch {
            options,
            fallback: true,
        })
    });
    window.resize(SIZE.0, SIZE.1);
    window.see("ready");
    open(&mut window);
    window.draw();
    window.draw();
    window
}

fn right_click(window: &mut Harness, id: &str) {
    let node = window.runtime().dom().by_id(id).expect("a node");
    let at = bounds(window.runtime(), node);
    window
        .runtime_mut()
        .dispatch(Event::SecondaryDown {
            x: at.x + at.width / 2.,
            y: at.y + at.height / 2.,
        })
        .expect("a right click");
    window.draw();
    window.draw();
}

#[track_caller]
fn check(scenes: Vec<(&str, Found)>) {
    let mut wrong = Vec::new();
    for (scene, found) in scenes {
        wrong.extend(
            found
                .wrong
                .into_iter()
                .map(|(id, why)| format!("{scene}: {id}: {why}")),
        );
    }
    assert!(wrong.is_empty(), "\n{}\n", wrong.join("\n"));
}

#[test]
fn the_rings_of_the_window_and_its_menus_can_be_seen() {
    let right_clicked = |id| {
        let mut menu = sample(&[]);
        right_click(&mut menu, id);
        menu
    };
    check(vec![
        ("window", crawl(|| sample(&[]), "window", "session-2")),
        (
            "tab list",
            crawl(|| sample(&["tab-count"]), "tab-list", "tab-row-0"),
        ),
        (
            "sort menu",
            crawl(
                || sample(&["workspace-sort"]),
                "workspace-sort-menu",
                "workspace-sort-name",
            ),
        ),
        (
            "tab menu",
            crawl(
                || right_clicked("session-1"),
                "tab-context-menu",
                "tab-menu-pin",
            ),
        ),
        (
            "workspace menu",
            crawl(
                || right_clicked("workspace-1"),
                "workspace-menu",
                "workspace-menu-pin",
            ),
        ),
        (
            "profile menu",
            crawl(
                || sample(&["profile-menu-button"]),
                "profile-menu",
                "profile-pick-0",
            ),
        ),
    ]);
}

#[test]
fn the_rings_of_the_settings_and_dialogs_can_be_seen() {
    let mut scenes = Vec::new();
    for (scene, open, root, own) in [
        (
            "app settings",
            &["app-settings-button"][..],
            "app-settings-dialog",
            "app-settings-close",
        ),
        (
            "profile settings",
            &["profile-menu-button", "profile-manage"][..],
            "profile-dialog",
            "profile-dense",
        ),
        (
            "new profile",
            &["profile-menu-button", "profile-add"][..],
            "profile-dialog",
            "profile-name",
        ),
        (
            "tab settings",
            &["inspector-toggle-btn", "info-auto-nudge"][..],
            "tab-settings-dialog",
            "tab-settings-close",
        ),
        (
            "inspector",
            &["inspector-toggle-btn"][..],
            "window",
            "inspector-section-overview",
        ),
    ] {
        scenes.push((scene, crawl(|| sample(open), root, own)));
    }
    check(scenes);
}

#[test]
fn the_rings_of_a_window_with_programs_can_be_seen() {
    // So that the home of this test has a folder to list.
    let home = std::path::PathBuf::from(std::env::var_os("HOME").expect("a home"));
    std::fs::create_dir_all(home.join("made-up")).expect("a folder");
    let mut scenes = Vec::new();
    for (scene, press, root, own) in [
        ("live window", None, "window", "session-0"),
        (
            "new workspace",
            Some("new-workspace"),
            "new-workspace-dialog",
            "new-workspace-dialog-cancel",
        ),
        (
            "new tab",
            Some("quick-open-tab"),
            "quick-tab-picker-dialog",
            "quick-tab-row-0",
        ),
    ] {
        let open = || {
            // Start the "new tab" picker's tab in `home` (the workspace root)
            // so the list has the same single row whether the initial disk read
            // finished before or after `quick-open-tab` was pressed.
            if press == Some("quick-open-tab") {
                live_in(home.clone(), |window| {
                    window.press("quick-open-tab");
                    taken_read(window, "quick-open-tab");
                })
            } else {
                live(|window| {
                    if let Some(id) = press {
                        window.press(id);
                        taken_read(window, id);
                    }
                })
            }
        };
        scenes.push((scene, crawl(open, root, own)));
    }
    // The list of all tabs has a way back to a closed tab.
    let closed = || {
        live(|window| {
            window.press("close-0");
            window.press("tab-count");
        })
    };
    scenes.push(("closed tab", crawl(closed, "tab-list", "reopen-closed-tab")));
    for (scene, letter, root, own) in [
        ("find", "f", "window", "terminal-search-input"),
        ("go to tab", "p", "go-to-tab-dialog", "go-to-tab-input"),
    ] {
        let open = || live(|window| window.chord(letter));
        scenes.push((scene, crawl(open, root, own)));
    }
    check(scenes);
}

/// The question before a stop, once it may be answered.
fn stop_question(socket: &std::path::Path) -> Harness {
    let mut upgrade = upgrade(socket);
    upgrade
        .runtime_mut()
        .activate("upgrade-stop")
        .expect("a control");
    // The button takes a press once the look for Claude sessions is done.
    let end = std::time::Instant::now() + support::PATIENCE;
    loop {
        upgrade.draw();
        let dom = upgrade.runtime().dom();
        let confirm = dom.by_id("upgrade-dialog-confirm");
        if confirm.is_some_and(|node| dom.get(node).expect("a node").is_focusable()) {
            return upgrade;
        }
        assert!(
            std::time::Instant::now() < end,
            "the button of the stop stays off"
        );
        upgrade.take_wake(std::time::Duration::from_millis(100));
    }
}

fn upgrade(socket: &std::path::Path) -> Harness {
    let socket = socket.to_owned();
    let mut upgrade = Harness::open(SIZE.0, SIZE.1, move |wake| {
        rusterm::daemon_upgrade_app(move || wake.wake(), socket, None, || {})
    });
    upgrade.draw();
    upgrade
}

/// Windows that are not the usual one, and what a program that ends leaves.
#[test]
fn the_rings_of_the_other_windows_can_be_seen() {
    let quit = || {
        live(|window| {
            assert!(!window.runtime_mut().request_close().expect("a close"));
        })
    };
    let ended = || {
        let mut window = Window::sh("echo ready; exit 1");
        window.resize(SIZE.0, SIZE.1);
        window.wait("banner of the end", |w| w.has("start-again"));
        window
    };
    let failed_tab = || {
        let mut window = Window::open(Err("no shell".to_owned()));
        window.resize(SIZE.0, SIZE.1);
        window.draw();
        window
    };
    let restart_failed = || {
        let mut failed = Harness::open(SIZE.0, SIZE.1, |wake| {
            rusterm::restart_failed_app(move || wake.wake(), "made up".to_owned())
        });
        failed.draw();
        failed
    };
    // The home of a test is a folder of its own, and nothing listens there.
    let socket =
        std::path::PathBuf::from(std::env::var_os("HOME").expect("a home")).join("no.sock");
    check(vec![
        ("quit", crawl(quit, "quit-dialog", "quit-detach")),
        ("ended", crawl(ended, "window", "start-again")),
        ("failed tab", crawl(failed_tab, "window", "try-again")),
        (
            "restart failed",
            crawl(restart_failed, "window", "unreachable-close"),
        ),
        (
            "upgrade",
            crawl(|| upgrade(&socket), "window", "upgrade-stop"),
        ),
        // Its question before a stop has a button filled with the error color.
        (
            "stop",
            crawl(
                || stop_question(&socket),
                "upgrade-dialog",
                "upgrade-dialog-confirm",
            ),
        ),
    ]);
}

/// Not every screen is above, such as the steps of a move. So the code has one
/// place that makes a node that takes the focus, and it gives the ring. This
/// reads the text of `src`: a node from `Node::new` with a literal role that
/// takes no focus passes, any other `Node::new` does not, and a `tab_index`
/// that takes the focus passes only without a ring. What Surface and Weave
/// make for Rusterm is not seen.
#[test]
fn each_control_of_the_source_is_made_in_one_place() {
    const FOCUSABLE: &[&str] = &[
        "Button",
        "Checkbox",
        "TextInput",
        "Radio",
        "Switch",
        "Slider",
        "Tab",
        "MenuItem",
    ];
    const NO_RING_ON_PURPOSE: &str = ".tab_index(0).focus_color(Color(0,0,0,0))";
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut left = vec![src];
    let mut elsewhere = Vec::new();
    while let Some(path) = left.pop() {
        if path.is_dir() {
            left.extend(
                std::fs::read_dir(&path)
                    .expect("a folder")
                    .map(|e| e.expect("an entry").path()),
            );
            continue;
        }
        if path.ends_with("src/look.rs") {
            continue;
        }
        let code = std::fs::read_to_string(&path).expect("a source file");
        // Across the line breaks of the formatter.
        let tight: String = code.chars().filter(|c| !c.is_whitespace()).collect();
        let tight = tight.replace("surface::", "");
        for (at, call) in tight.match_indices("Node::new(") {
            let role: String = tight[at + call.len()..]
                .strip_prefix("Role::")
                .unwrap_or_default()
                .chars()
                .take_while(|c| c.is_alphanumeric())
                .collect();
            if role.is_empty() || FOCUSABLE.contains(&role.as_str()) {
                let made: String = tight[at..].chars().take(40).collect();
                elsewhere.push(format!("{}: {made}", path.display()));
            }
        }
        let indexed = tight.matches(".tab_index(").count();
        let harmless =
            tight.matches(".tab_index(-1)").count() + tight.matches(NO_RING_ON_PURPOSE).count();
        if indexed > harmless {
            elsewhere.push(format!("{}: a tab_index with a ring", path.display()));
        }
    }
    elsewhere.sort();
    assert!(elsewhere.is_empty(), "\n{}\n", elsewhere.join("\n"));
}
