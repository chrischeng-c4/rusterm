//! Entry points and layout for the Questions page of the Tab Inspector (#501).

mod support;

use support::Window;

const WIDE: (f32, f32) = (1280., 800.);
const AGENT: &str = "printf '\\033]7501;state=working:app=claude-code\\033\\\\'";

fn wide(script: &str) -> Window {
    let mut window = Window::sh(script);
    window.resize(WIDE.0, WIDE.1);
    window
}

fn open(window: &mut Window) {
    window.press("inspector-toggle-btn");
    assert!(window.has("inspector-pane"), "{}", window.texts());
}

fn inside(window: &Window, root: &str, id: &str) -> bool {
    let dom = window.runtime().dom();
    let (Some(root), Some(node)) = (dom.by_id(root), dom.by_id(id)) else {
        return false;
    };
    let mut left = vec![root];
    while let Some(next) = left.pop() {
        for child in dom.children(next) {
            if child == node {
                return true;
            }
            left.push(child);
        }
    }
    false
}

#[track_caller]
fn assert_within(window: &Window, root: &str) {
    let dom = window.runtime().dom();
    let layout = window.runtime().computed().expect("a layout");
    let top = dom.by_id(root).unwrap_or_else(|| panic!("no {root}"));
    let outer = layout.nodes[top.index()].bounds;
    let mut left = vec![top];
    while let Some(next) = left.pop() {
        for child in dom.children(next) {
            let at = layout.nodes[child.index()].bounds;
            assert!(
                at.width == 0.
                    || (at.x >= outer.x - 0.5 && at.x + at.width <= outer.x + outer.width + 0.5),
                "{:?} at {at:?} leaves {root} at {outer:?}",
                dom.get(child).unwrap().name()
            );
            left.push(child);
        }
    }
}

fn y_of(window: &Window, id: &str) -> f32 {
    let dom = window.runtime().dom();
    let layout = window.runtime().computed().expect("a layout");
    let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
    layout.nodes[node.index()].bounds.y
}

#[test]
fn agent_tab_shows_sections_in_decided_order_and_within_panel() {
    let mut window = wide(&format!("stty -echo; {AGENT}; read a"));
    open(&mut window);
    window.wait("the sections", |w| w.has("inspector-section-processes"));

    for id in [
        "inspector-section-overview",
        "inspector-section-processes",
        "inspector-section-questions",
    ] {
        assert!(
            inside(&window, "inspector-pane", id),
            "expected {id} inside inspector-pane:\n{}",
            window.texts()
        );
    }

    let oy = y_of(&window, "inspector-section-overview");
    let py = y_of(&window, "inspector-section-processes");
    let qy = y_of(&window, "inspector-section-questions");
    assert!(
        oy < py && py < qy,
        "expected Overview ({oy}) < Processes ({py}) < Questions ({qy})"
    );
    assert_within(&window, "inspector-pane");
}

#[test]
fn shell_tab_hides_processes_and_questions_sections_when_empty() {
    let mut window = wide("read a");
    open(&mut window);
    assert!(window.has("inspector-section-overview"));
    assert!(!window.has("inspector-section-processes"));
    assert!(!window.has("inspector-section-questions"));
}

#[test]
fn questions_section_opens_empty_card_and_keeps_terminal_focus_and_rows() {
    let mut window = wide(&format!("stty -echo; {AGENT}; read a"));
    open(&mut window);
    window.wait("the sections", |w| w.has("inspector-section-questions"));
    let grid = window.until("a grid", |g| g.columns() > 0 && g.rows() > 0);
    let (cols, rows) = (grid.columns(), grid.rows());
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));

    window.press("inspector-section-questions");
    assert!(window.has("inspector-questions"));
    assert!(
        window.texts().contains("No waiting question"),
        "{}",
        window.texts()
    );
    assert!(!window.has("inspector-processes"));
    assert!(!window.has("inspector-changes"));
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
    let after = window.until("same grid", |_| true);
    assert_eq!((after.columns(), after.rows()), (cols, rows));
    assert_within(&window, "inspector-pane");

    window.press("inspector-section-questions");
    assert!(window.has("inspector-pane"));
    assert!(!window.has("inspector-questions"));
    window.press("inspector-section-processes");
    assert!(window.has("inspector-processes"));
}

#[test]
fn questions_section_survives_inspector_toggle_and_tab_switch() {
    let script = format!("stty -echo; {AGENT}; read a");
    let mut window = Window::tabs(&[&script, &script]);
    window.resize(WIDE.0, WIDE.1);
    open(&mut window);
    window.wait("the sections", |w| w.has("inspector-section-questions"));
    window.press("inspector-section-questions");
    assert!(window.has("inspector-questions"));

    window.chord("i");
    assert!(!window.has("inspector-pane"));
    window.chord("i");
    assert!(window.has("inspector-questions"));

    window.chord("t");
    window.wait("second tab questions", |w| w.has("inspector-questions"));
    window.press("session-0");
    assert!(window.has("inspector-questions"));
}
