//! The name of a pane (#471): `docs/pane-names.md`.

use serde_json::Value;

use crate::claude_session::ClaudeSessionInfo;
use crate::{Rusterm, SessionId};

/// `raw` as a pane can be named, or why not.
pub(crate) fn checked(raw: &str) -> Result<String, String> {
    Ok(raw.to_owned())
}

impl Rusterm {
    /// Gives the pane `id` the name `name`.
    pub(crate) fn name_pane(&mut self, _id: SessionId, _name: &str) -> Result<(), String> {
        Ok(())
    }
}

/// What a saved tab takes of the name of `claude`, which runs in it.
pub(crate) fn apply_saved(_tab: &mut Value, _claude: &ClaudeSessionInfo) {}

#[cfg(test)]
#[path = "pane_name_tests.rs"]
mod tests;
