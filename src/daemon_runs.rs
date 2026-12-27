//! The shorter form of the screen between `rustermd` and the window (#335).
//! The form is told in docs/window-and-rustermd.md.

use serde::{Deserialize, Serialize};

use crate::terminal::Snapshot;

/// The name of the form in the question for a screen.
pub(crate) const RUNS: &str = "runs";

/// A screen with its cells as runs, as it is sent.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct RunsScreen {
    /// The screen as in today's form, but without any cells.
    snapshot: Snapshot,
    cells: Runs,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Runs {
    text: String,
    runs: Vec<(u32, u32, u32, u32)>,
}

impl RunsScreen {
    pub(crate) fn of(screen: &Snapshot) -> Self {
        Self {
            snapshot: screen.clone(),
            cells: Runs::default(),
        }
    }

    pub(crate) fn into_snapshot(self) -> Result<Snapshot, String> {
        Err("runs are not read yet".into())
    }
}
