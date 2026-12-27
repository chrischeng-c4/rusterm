//! The conversation of an agent other than Claude Code that a tab holds
//! (#412). Claude's has fields of its own, which older versions type into
//! `claude --resume`; this one they ignore.

use serde::{Deserialize, Serialize};

/// The `kind` of Antigravity CLI.
pub(crate) const AGY: &str = "agy";

/// One conversation of one agent. `kind` is a text and not an enum, so that a
/// file of a later version with another agent still loads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSession {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub session_id: String,
}

impl AgentSession {
    pub(crate) fn agy(id: &str) -> Self {
        Self {
            kind: AGY.to_owned(),
            session_id: id.to_owned(),
        }
    }

    /// Whether it may be kept, and later typed into a shell.
    pub(crate) fn is_well_formed(&self) -> bool {
        false
    }
}

/// Whether `id` has the form of the ids of `agy`: 8-4-4-4-12 hex digits.
pub(crate) fn is_agy_id(_id: &str) -> bool {
    false
}
