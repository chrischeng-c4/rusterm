//! The judge that asks Claude Haiku with the login of the tab (#468).

use std::path::PathBuf;
use std::time::Duration;

use crate::judge::{Judge, JudgeFailure, Verdict};
use crate::profiles::Binding;

/// A judge that has not answered by then is ended.
pub const LIMIT: Duration = Duration::from_secs(5);

/// Asks `claude -p` once for each message.
pub struct HaikuJudge {
    program: PathBuf,
    folder: PathBuf,
    limit: Duration,
}

impl HaikuJudge {
    /// `folder` gets the empty working folder of the calls and their locks.
    pub fn new(program: PathBuf, folder: PathBuf) -> Self {
        Self {
            program,
            folder,
            limit: LIMIT,
        }
    }

    pub fn with_limit(mut self, limit: Duration) -> Self {
        self.limit = limit;
        self
    }
}

impl Judge for HaikuJudge {
    fn judge(&self, _message: &str, _binding: &Binding) -> Result<Verdict, JudgeFailure> {
        let _ = (&self.program, &self.folder, self.limit);
        Err(JudgeFailure::Failed)
    }
}
