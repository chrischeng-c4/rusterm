//! The conversation of an agent other than Claude Code that a tab holds
//! (#412). Claude's has fields of its own, which older versions type into
//! `claude --resume`; this one they ignore.

use serde::{Deserialize, Deserializer, Serialize};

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
    /// The tab got a new shell and no `agy` was seen in it since: that none is
    /// there ends nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waits: bool,
    /// Rusterm typed the line that resumes it, and no `agy` with its lock has
    /// been seen since. A window that attaches meanwhile needs it too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asked: bool,
}

impl AgentSession {
    pub(crate) fn agy(id: &str) -> Self {
        Self {
            kind: AGY.to_owned(),
            session_id: id.to_owned(),
            waits: false,
            asked: false,
        }
    }

    /// Whether it may be kept, and later typed into a shell.
    pub(crate) fn is_well_formed(&self) -> bool {
        match self.kind.as_str() {
            AGY => is_agy_id(&self.session_id),
            "" => false,
            // A later version's: kept, not typed by this one.
            _ => crate::claude_session::is_valid_session_id(&self.session_id),
        }
    }
}

/// Reads the field of a saved tab. A shape that this version does not know,
/// as a later one may write, is no agent: it must not make the file unreadable.
pub(crate) fn lenient<'de, D: Deserializer<'de>>(
    from: D,
) -> Result<Option<AgentSession>, D::Error> {
    let value = serde_json::Value::deserialize(from)?;
    // Serde would also take a list for the fields.
    let agent = value
        .is_object()
        .then(|| serde_json::from_value(value).ok());
    Ok(agent.flatten())
}

/// Whether `id` has the form of the ids of `agy`: 8-4-4-4-12 hex digits.
pub(crate) fn is_agy_id(id: &str) -> bool {
    let hyphen = |at| matches!(at, 8 | 13 | 18 | 23);
    id.len() == 36
        && id.bytes().enumerate().all(|(at, b)| {
            if hyphen(at) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

#[cfg(test)]
#[path = "agy_resume_tests.rs"]
mod resume_tests;
