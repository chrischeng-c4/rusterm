//! The conversations that a tab waits for (#289): the waiting one, and the
//! further ones behind it, the newest first. A tab that waits for a further one
//! always has a waiting one, so the code that only asks whether a tab has a
//! conversation needs no more than that.

use std::collections::HashSet;

use crate::claude_session::is_valid_session_id;
use crate::names::CLI;
use crate::Session;

/// How many further waiting conversations a tab keeps.
pub(crate) const MOST_FURTHER: usize = 8;

impl Session {
    /// The waiting conversation and the further ones.
    pub(crate) fn all_waiting(&self) -> impl Iterator<Item = &String> {
        let waiting = self.waiting_claude_session_id.iter();
        waiting.chain(&self.further_waiting_session_ids)
    }

    /// Every conversation that the tab has or waits for.
    pub(crate) fn conversations(&self) -> impl Iterator<Item = &String> {
        self.claude_session_id.iter().chain(self.all_waiting())
    }

    /// Brings the list in order: only safe ids, none twice and none that the
    /// tab has as its own or waiting one, at most [`MOST_FURTHER`]. Without a
    /// waiting one, the first of them is it.
    pub(crate) fn tidy_waiting(&mut self) {
        let mut seen: HashSet<String> = [&self.claude_session_id, &self.waiting_claude_session_id]
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        self.further_waiting_session_ids
            .retain(|id| is_valid_session_id(id) && seen.insert(id.clone()));
        if self.waiting_claude_session_id.is_none() && !self.further_waiting_session_ids.is_empty()
        {
            let first = self.further_waiting_session_ids.remove(0);
            self.waiting_claude_session_id = Some(first);
        }
        if let Some(dropped) = self.further_waiting_session_ids.get(MOST_FURTHER..) {
            for id in dropped {
                eprintln!(
                    "{CLI}: the tab {} no longer waits for {id}: too many",
                    self.tab_id
                );
            }
            self.further_waiting_session_ids.truncate(MOST_FURTHER);
        }
    }

    /// The tab still waits for `id`, which its two fields no longer name.
    pub(crate) fn also_waits_for(&mut self, id: String) {
        self.further_waiting_session_ids.insert(0, id);
        self.tidy_waiting();
    }

    /// Sets the own and the waiting conversation. What the tab had and neither
    /// names waits on, but not those in `gone`: they are in what it has now.
    pub(crate) fn hold_conversations(
        &mut self,
        own: Option<String>,
        waiting: Option<String>,
        gone: &[&str],
    ) {
        let had = [
            std::mem::replace(&mut self.claude_session_id, own),
            std::mem::replace(&mut self.waiting_claude_session_id, waiting),
        ];
        let lost = had.into_iter().flatten().filter(|id| {
            !gone.contains(&id.as_str())
                && self.claude_session_id.as_ref() != Some(id)
                && self.waiting_claude_session_id.as_ref() != Some(id)
        });
        // The own one of before comes first.
        let lost: Vec<String> = lost.collect();
        self.further_waiting_session_ids.splice(0..0, lost);
        self.further_waiting_session_ids
            .retain(|id| !gone.contains(&id.as_str()));
        self.tidy_waiting();
    }

    /// The tab no longer waits for `id`.
    pub(crate) fn stop_waiting_for(&mut self, id: &str) {
        self.further_waiting_session_ids.retain(|f| f != id);
        if self.waiting_claude_session_id.as_deref() == Some(id) {
            self.waiting_claude_session_id = None;
        }
        self.tidy_waiting();
    }
}
