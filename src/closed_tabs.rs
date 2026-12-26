//! The closed tabs of a window that is gone. `rustermd` keeps the terminal of a
//! tab that was closed less than 60 s ago, and the next window must not take it
//! for a tab that no list has (#291, docs/restart-window.md).

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{mpsc, Arc};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::daemon::{DaemonLayout, DaemonStatus};
use crate::daemon_client::DaemonClient;
use crate::layouts::LAST_WORDS;
use crate::live::SessionId;
use crate::store::{self, Loaded};
use crate::{restart_window, Rusterm};

/// Where the snapshot names them. A `rustermd` that already runs keeps the
/// snapshot as it is, and would drop a field of the layout that is new to it.
const KEY: &str = "closed_tabs";

/// A closed tab with the terminal that it had. Its tab id alone does not say
/// which terminal was closed: another one can have been started with it.
#[derive(PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Closed {
    tab_id: String,
    live: SessionId,
}

impl Rusterm {
    /// The state for the next window, with the closed tabs. Those whose
    /// terminal has ended are named too: the message that ends it can be lost.
    /// No other terminal of this `rustermd` gets its number.
    pub(crate) fn snapshot(&self) -> Option<Value> {
        let mut snapshot = serde_json::to_value(self.saved()).ok()?;
        let closed: Vec<Closed> = self
            .profiles
            .iter()
            .flat_map(|profile| &profile.closed_tabs)
            .filter_map(|closed| {
                Some(Closed {
                    tab_id: closed.session.tab_id.clone(),
                    live: closed.session.live?,
                })
            })
            .collect();
        if !closed.is_empty() {
            let closed = serde_json::to_value(closed).ok()?;
            snapshot.as_object_mut()?.insert(KEY.into(), closed);
        }
        Some(snapshot)
    }
}

/// The closed tabs that the layout names and that no list has open, also not
/// the one in `file`.
fn known_closed(layout: &DaemonLayout, file: Option<&Path>) -> BTreeSet<Closed> {
    let named = layout.snapshot.as_ref().and_then(|s| s.get(KEY)).cloned();
    let mut closed: BTreeSet<Closed> = named
        .and_then(|named| serde_json::from_value(named).ok())
        .unwrap_or_default();
    if closed.is_empty() {
        return closed;
    }
    let open = match file.map(store::load) {
        Some(Loaded::Saved(saved) | Loaded::Legacy(saved)) => restart_window::tab_ids(&saved),
        _ => BTreeSet::new(),
    };
    closed.retain(|closed| {
        let mut tabs = layout.workspaces.iter().flat_map(|w| &w.tabs);
        !open.contains(&closed.tab_id)
            && !tabs.any(|tab| {
                tab.live == Some(closed.live) || tab.tab_id.as_ref() == Some(&closed.tab_id)
            })
    });
    closed
}

/// Ends the terminals of the closed tabs and takes them out of `status`. Those
/// that did not end in time stay there, so that none runs unseen.
///
/// This waits for up to [`LAST_WORDS`], so it is part of the question for the
/// status, which the window asks on another thread.
pub(crate) fn end(client: &Arc<DaemonClient>, status: &mut DaemonStatus, file: Option<&Path>) {
    let Some(layout) = &status.layout else { return };
    let closed = known_closed(layout, file);
    let sessions = status.sessions.iter().filter(|session| {
        session.tab_id.clone().is_some_and(|tab_id| {
            closed.contains(&Closed {
                tab_id,
                live: session.id,
            })
        })
    });
    let ids: Vec<SessionId> = sessions.map(|session| session.id).collect();
    if ids.is_empty() {
        return;
    }
    // The one that named them. Another one that answers by now has other tabs
    // with these numbers.
    client.only(status.daemon_pid);
    let ended = end_in_time(client, ids);
    status.sessions.retain(|s| !ended.contains(&s.id));
}

/// Ends them one after the other up to the first error, and returns those that
/// ended in time.
fn end_in_time(client: &Arc<DaemonClient>, ids: Vec<SessionId>) -> Vec<SessionId> {
    let client = Arc::clone(client);
    let end = Instant::now() + LAST_WORDS;
    let (tell, told) = mpsc::channel();
    std::thread::spawn(move || {
        for id in ids {
            // One that is not ended in time is shown, so it must run on.
            if Instant::now() >= end || client.close_session(id).is_err() || tell.send(id).is_err()
            {
                return;
            }
        }
    });
    let mut ended = Vec::new();
    while let Ok(id) = told.recv_timeout(end.saturating_duration_since(Instant::now())) {
        ended.push(id);
    }
    ended
}
