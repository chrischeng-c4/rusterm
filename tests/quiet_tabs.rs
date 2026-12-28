//! A tab in which nothing happens tells the window nothing (#412). Each value
//! that reaches the window costs a frame.

mod support;

use std::time::{Duration, Instant};

use rusterm::redraws::counts;
use support::slow_app::{empty_home, App};
use support::PATIENCE;

/// Longer than one period of the looks at the processes of the tabs.
const PASSES: Duration = Duration::from_secs(8);

/// The values of tabs that the window has heard.
fn tabs_heard() -> u64 {
    let values = counts().values;
    ["shown tab", "hidden tab"]
        .iter()
        .map(|source| values.get(source).copied().unwrap_or(0))
        .sum()
}

/// The looks at the processes of a tab find nothing new in a shell, also the
/// first one of each kind, which can come seconds after the tab.
#[test]
fn tabs_in_which_nothing_happens_give_no_news() {
    empty_home();
    let mut app = App::open("nothing");
    // Lets the start pass.
    app.harness.settle(Duration::from_millis(1300), PATIENCE);
    let before = tabs_heard();
    let end = Instant::now() + PASSES;
    while Instant::now() < end {
        app.harness
            .take_wake(end.saturating_duration_since(Instant::now()));
    }
    assert_eq!(tabs_heard() - before, 0, "{:?}", counts());
}
