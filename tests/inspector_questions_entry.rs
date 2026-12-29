//! Entry points and layout for the Questions page of the Tab Inspector (#501).

mod support;

use std::time::Duration;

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

fn x_of(window: &Window, id: &str) -> f32 {
    let dom = window.runtime().dom();
    let layout = window.runtime().computed().expect("a layout");
    let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
    layout.nodes[node.index()].bounds.x
}

#[test]
fn agent_tab_shows_questions_tab_in_decided_order_and_within_panel() {
    let mut window = wide(&format!("stty -echo; {AGENT}; read a"));
    open(&mut window);
    window.wait("the page row", |w| w.has("inspector-tab-processes"));

    for id in [
        "inspector-tab-overview",
        "inspector-tab-processes",
        "inspector-tab-questions",
    ] {
        assert!(
            inside(&window, "inspector-pane", id),
            "expected {id} inside inspector-pane:\n{}",
            window.texts()
        );
    }

    let ox = x_of(&window, "inspector-tab-overview");
    let px = x_of(&window, "inspector-tab-processes");
    let qx = x_of(&window, "inspector-tab-questions");
    assert!(
        ox < px && px < qx,
        "expected Overview ({ox}) < Processes ({px}) < Questions ({qx})"
    );
    assert_within(&window, "inspector-pane");
}

#[test]
fn shell_tab_hides_questions_tab_when_empty() {
    let mut window = wide("read a");
    open(&mut window);
    assert!(!window.has("inspector-tab-overview"));
    assert!(!window.has("inspector-tab-processes"));
    assert!(!window.has("inspector-tab-questions"));
}

#[test]
fn questions_tab_opens_empty_page_and_keeps_terminal_focus_and_rows() {
    let mut window = wide(&format!("stty -echo; {AGENT}; read a"));
    open(&mut window);
    window.wait("the page row", |w| w.has("inspector-tab-questions"));
    let grid = window.until("a grid", |g| g.columns() > 0 && g.rows() > 0);
    let (cols, rows) = (grid.columns(), grid.rows());
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));

    window.press("inspector-tab-questions");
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

    window.press("inspector-tab-overview");
    assert!(window.has("inspector-pane"));
    assert!(!window.has("inspector-questions"));
    window.press("inspector-tab-processes");
    assert!(window.has("inspector-processes"));
}

#[test]
fn questions_page_survives_inspector_toggle_and_tab_switch() {
    let script = format!("stty -echo; {AGENT}; read a");
    let mut window = Window::tabs(&[&script, &script]);
    window.resize(WIDE.0, WIDE.1);
    open(&mut window);
    window.wait("the page row", |w| w.has("inspector-tab-questions"));
    window.press("inspector-tab-questions");
    assert!(window.has("inspector-questions"));

    window.chord("i");
    assert!(!window.has("inspector-pane"));
    window.chord("i");
    assert!(window.has("inspector-questions"));

    window.press("session-1");
    window.settle(Duration::from_millis(50));
    window.wait("second tab questions", |w| w.has("inspector-questions"));
    window.press("session-0");
    assert!(window.has("inspector-questions"));
}
