//! A model judges before Auto-Ask whether the user is needed (#468). The rules
//! here are outside the model, see docs/auto-nudge.md, section 7.

use serde::{Deserialize, Serialize};

use crate::profiles::Binding;

/// What the model gets of the last message of an agent, from its end.
pub const MESSAGE_LIMIT: usize = 2000;

/// The line that tells an agent to decide by itself.
pub const DECIDE_PROMPT: &str = "Decide this yourself and go on: the user is not needed for it. Say in your report what you decided. If it would delete, merge or release something, cost money, or need a permission or a secret, ask with the AskUserQuestion tool instead.";

/// Who judges whether the user is needed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JudgeChoice {
    #[default]
    Rules,
    Haiku,
}

/// What happens when the agent can decide alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WhenAlone {
    #[default]
    Decide,
    Leave,
}

/// The two App settings of the judge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeSettings {
    #[serde(default)]
    pub judge: JudgeChoice,
    #[serde(default)]
    pub alone: WhenAlone,
}

impl JudgeSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The three results.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Needed,
    Alone,
    NoQuestion,
}

/// Why there is no result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JudgeFailure {
    /// No answer in time.
    Timeout,
    /// The login has ended, or there is none.
    SignedOut,
    /// Any other error, or an answer outside the three words.
    Failed,
    /// Two calls run already. No notice.
    Busy,
}

/// The interface of every judge.
pub trait Judge: Send + Sync {
    /// Sorts `message` with the login of `binding`.
    fn judge(&self, message: &str, binding: &Binding) -> Result<Verdict, JudgeFailure>;
}

/// What the notice in the tab is about. It travels as the reason of a fired
/// nudge, so a window and a `rustermd` of different versions still agree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    Nudged,
    Decided { question: String },
    Failed(JudgeFailure),
}

impl Notice {
    pub fn reason(&self) -> String {
        String::new()
    }

    pub fn of(_reason: &str) -> Self {
        Self::Nudged
    }
}

/// Whether the rules see a sign of a question. Without one nothing is sent.
pub fn has_sign(_text: &str) -> bool {
    false
}

/// Whether the message names what always goes to the user.
pub fn must_ask(_text: &str) -> bool {
    false
}

/// The end of the message, at most [`MESSAGE_LIMIT`] characters.
pub fn cut(text: &str) -> &str {
    text
}

/// The last question of the message, short enough for a notice.
pub fn short_question(_text: &str) -> String {
    String::new()
}
