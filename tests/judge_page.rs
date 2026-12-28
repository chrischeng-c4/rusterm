//! How the page of Auto-Ask is drawn (#468), beside the artboard
//! `Next-question-judge`. Headless: the display list is read.

mod support;

use rusterm::{Program, Rusterm, Session, Status, Workspace};
use support::Metrics;
use surface::{ExtendedPaintOp, PaintOp, Rect};
use surface_app::Runtime;
use weave_desktop::WeaveApp;

const SIZE: (f32, f32) = (1280., 800.);

/// The page, with Claude Haiku chosen by the action of its card.
fn page() -> (Runtime<WeaveApp>, Vec<ExtendedPaintOp>) {
    let session = Session::new("~/dev/rusterm", None, Program::Claude, Status::Done);
    let rusterm = Rusterm::new(vec![Workspace::new("devops", vec![session])]);
    let mut ui = Runtime::new(rusterm::app(|| {}, rusterm)).expect("valid view");
    ui.set_viewport(SIZE.0, SIZE.1).unwrap();
    for id in ["app-settings-button", "app-auto-judge-more", "judge-haiku"] {
        ui.activate(id).unwrap();
    }
    let mut ops = Vec::new();
    // Far enough on for every spring to have come to rest.
    for step in 1..=3 {
        ui.set_time(f64::from(step) * 10_000.);
        let list = ui.render_extended(SIZE.0, SIZE.1, &mut Metrics).unwrap();
        ops = list.ops().to_vec();
    }
    (ui, ops)
}

fn bounds(ui: &Runtime<WeaveApp>, id: &str) -> Rect {
    let node = ui.dom().by_id(id).unwrap_or_else(|| panic!("no {id}"));
    ui.computed().expect("a layout").nodes[node.index()].bounds
}

/// Whether `ops` strokes a shape of `width` around `of`, and not four edges.
fn rounded_stroke(ops: &[ExtendedPaintOp], of: Rect, width: f32) -> bool {
    let near = |a: f32, b: f32| (a - b).abs() <= 2.;
    ops.iter().any(|op| {
        let (rect, w) = match op {
            ExtendedPaintOp::Legacy(PaintOp::Stroke {
                rect,
                radius,
                width,
                ..
            }) if *radius > 0. => (rect, width),
            ExtendedPaintOp::Legacy(PaintOp::ShapeStroke { rect, width, .. }) => (rect, width),
            _ => return false,
        };
        *w == width
            && near(rect.x, of.x)
            && near(rect.y, of.y)
            && near(rect.width, of.width)
            && near(rect.height, of.height)
    })
}

#[test]
fn the_cards_have_an_outline_and_a_round_focus_ring() {
    let (ui, ops) = page();
    for card in ["judge-rules", "judge-haiku"] {
        let of = bounds(&ui, card);
        assert!(rounded_stroke(&ops, of, 1.), "no outline around {card}");
    }
    let chosen = bounds(&ui, "judge-haiku");
    assert!(
        rounded_stroke(&ops, chosen, 2.),
        "the focus ring has corners"
    );
}

#[test]
fn the_choices_stand_at_the_left_edge_of_the_texts() {
    let (ui, _) = page();
    let edge = bounds(&ui, "judge-rules").x;
    for first in ["judge-auto-ask-off", "judge-alone-leave"] {
        let x = bounds(&ui, first).x;
        assert!(
            (x - edge).abs() < 1.,
            "{first} is at {x}, the texts at {edge}"
        );
    }
}

#[test]
fn the_cross_closes_the_dialog() {
    let (mut ui, _) = page();
    ui.activate("judge-close").unwrap();
    assert!(ui.dom().by_id("judge-dialog").is_none());
}
