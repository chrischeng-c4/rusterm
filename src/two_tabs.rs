//! One conversation in two tabs (#291, docs/restart-window.md): what a tab
//! says of it, and "Go to that tab".

use crate::view::V;
use crate::{Rusterm, Shared, Ui};

/// What the notice of a tab says of the other tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Says {
    pub title: &'static str,
    pub text: String,
    /// The id of the tab that is named: "Go to that tab" shows it.
    pub go: String,
}

/// What the tab `tab_id` says, if its conversation is in another tab.
pub(crate) fn says(_app: &Rusterm, _tab_id: &str) -> Option<Says> {
    None
}

/// Forgets what the X has hidden and has changed since.
pub(crate) fn forget_dismissals(_app: &Rusterm) {}

/// The bar of a tab whose conversation another tab has too.
pub(crate) fn bar(_says: &Says, _go: weave_desktop::Action, _dismiss: weave_desktop::Action) -> V {
    V::new(surface::Node::new(surface::Role::Group, ""))
}

/// The action of "Go to that tab".
pub(crate) fn go(_state: Shared, _ui: &Ui, _tab_id: String) -> weave_desktop::Action {
    weave_desktop::action(|| {})
}

impl Rusterm {
    /// The X of the notice of a conversation that runs in two tabs.
    pub(crate) fn dismiss_two_tabs(&mut self, _tab_id: &str) {}

    /// Shows the tab `tab_id`, of whatever workspace and profile.
    pub(crate) fn show_tab(&mut self, _tab_id: &str) {}
}

#[cfg(test)]
#[path = "two_tabs_tests.rs"]
mod tests;
