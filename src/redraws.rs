//! Counts what makes the window draw, for the tests and for a debug build.
//!
//! Every value that reaches the thread of the window costs a rebuild of the
//! view and a frame, also when nothing changed: Surface asks for the frame
//! before it knows. See `docs/window-and-rustermd.md`. A release build keeps
//! none of these counts, and adds each source to the count of its turns (see
//! `docs/slow-record.md`). Only the kind of a source is kept, never a text of
//! a terminal.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use weave_desktop::Setup;

/// Has a debug build print its counts to stderr.
const PRINT: &str = "RUSTERM_COUNT_REDRAWS";
const PRINT_EVERY: Duration = Duration::from_secs(10);

/// What this thread has counted since its window opened.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Layouts of the window, for whatever reason. Not each one
    /// reaches the screen: Surface
    /// lays out too when it then has no frame to draw on, and for a click, the
    /// wheel or a key that it handles itself, such as an arrow in a menu, while
    /// it holds a redraw. Compare `values` between two versions of Surface, not
    /// this.
    pub frames: u64,
    /// The values that arrived, by what sent them. Several can share a frame.
    pub values: BTreeMap<&'static str, u64>,
}

thread_local! {
    static COUNTS: RefCell<Counts> = RefCell::default();
}

/// The counts of the window on this thread.
pub fn counts() -> Counts {
    COUNTS.with_borrow(Clone::clone)
}

/// A value of `source` has reached the window.
pub(crate) fn arrived(source: &'static str) {
    // Also in a release build: the count of the turns (#467).
    crate::slow_record::came(source);
    if cfg!(debug_assertions) {
        COUNTS.with_borrow_mut(|counts| *counts.values.entry(source).or_default() += 1);
    }
}

/// Counts the frames of this window from now on, also those of the real host.
pub(crate) fn watch(cx: &mut Setup) {
    if !cfg!(debug_assertions) {
        return;
    }
    COUNTS.take();
    let print = std::env::var_os(PRINT).is_some();
    let mut last = Instant::now();
    cx.animation_frame(move |_| {
        COUNTS.with_borrow_mut(|counts| counts.frames += 1);
        if print && last.elapsed() >= PRINT_EVERY {
            last = Instant::now();
            eprintln!("{}: redraws so far: {:?}", crate::names::CLI, counts());
        }
        Default::default()
    });
}
