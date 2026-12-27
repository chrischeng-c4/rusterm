//! The effort levels of Claude Code (#383, #384): the one list of them.

use std::collections::BTreeMap;

/// What `claude --effort` takes.
pub(crate) const LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// `word` when it is one of [`LEVELS`]. Only such a word reaches a command line.
pub(crate) fn level(word: &str) -> Option<&'static str> {
    LEVELS.into_iter().find(|level| *level == word)
}

/// The levels that a tab keeps, by the id of the conversation.
pub(crate) type Efforts = BTreeMap<String, String>;

/// The level that is kept for the first of `ids` that has a listed one. More
/// than one id names one conversation when it was moved.
pub(crate) fn of(efforts: &Efforts, ids: &[&str]) -> Option<&'static str> {
    ids.iter()
        .find_map(|id| efforts.get(*id).and_then(|word| level(word)))
}

/// `line`, which starts or resumes Claude, with `level`.
pub(crate) fn with(line: String, level: Option<&str>) -> String {
    match level {
        Some(level) => format!("{line} --effort {level}"),
        None => line,
    }
}

/// Only the listed levels of `efforts`, and only of the conversations in `ids`
/// when given.
pub(crate) fn listed(efforts: &Efforts, ids: Option<&[&String]>) -> Efforts {
    let held = |id: &str| ids.is_none_or(|ids| ids.iter().any(|held| *held == id));
    efforts
        .iter()
        .filter(|(id, word)| held(id) && level(word).is_some())
        .map(|(id, word)| (id.clone(), word.clone()))
        .collect()
}
