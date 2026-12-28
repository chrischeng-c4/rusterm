//! What the program of a tab did while the echo of a key was late (#478).
//! See `docs/slow-record.md`.

use std::time::Duration;

/// A program and what it used so far.
#[derive(Clone, Copy)]
pub(crate) struct Used {
    pub(crate) pid: i32,
    /// Its time on a processor.
    pub(crate) ran: Duration,
    /// Its time on a processor or in the line for one.
    pub(crate) ready: Duration,
}

/// The job in the front of a terminal at one moment.
pub(crate) struct Sample {
    pub(crate) members: Vec<Used>,
    /// Bytes that were typed and that nobody has read.
    pub(crate) unread: usize,
}

pub(crate) struct Verdict {
    pub(crate) was: &'static str,
    pub(crate) ran: Duration,
    pub(crate) waited: Duration,
}

/// The job in the front of the terminal of `program`.
pub(crate) fn sample(_program: u32) -> Option<Sample> {
    None
}

/// What the job did in the `looked` time between two samples.
pub(crate) fn verdict(_before: &Sample, _after: &Sample, _looked: Duration) -> Verdict {
    Verdict {
        was: "",
        ran: Duration::ZERO,
        waited: Duration::ZERO,
    }
}
