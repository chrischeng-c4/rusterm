//! The name of a pane (#471): `docs/pane-names.md`.
//!
//! A pane is what has the `session_id`. Its name is `Session::session_name`.
//! It comes from Rusterm (`named_here`) or from the Claude Code in it, and the
//! latest change counts. Nothing here reads a time: what Claude Code last
//! showed is kept, and another name than that is a change.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::claude_session::{ClaudeSessionInfo, NameSource};
use crate::tab_id::TabRef;
use crate::{Rusterm, SessionId, SortOrder};

/// The name that Claude Code last showed in a pane, and for which conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ClaudeName {
    pub(crate) conversation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    /// Where `name` came from. Omitted for `Given` so older versions read it
    /// and older saved files without the field count as `Given`.
    #[serde(default, skip_serializing_if = "NameSource::is_given")]
    pub(crate) source: NameSource,
}

/// Of which conversation the current name of the tab is: the one in
/// `claude_name` when there is one, otherwise the id that the tab holds.
pub(crate) fn name_owner<'a>(
    seen: Option<&'a ClaudeName>,
    held_id: Option<&'a str>,
) -> Option<&'a str> {
    seen.map(|seen| seen.conversation.as_str()).or(held_id)
}

/// Remembers which conversation owns an unnamed tab's existing name before an
/// inner `claude` replaces `claude_session_id`.
pub(crate) fn keep_owner_for_inner(
    current: Option<&str>,
    here: bool,
    held_id: Option<&str>,
    seen: Option<&ClaudeName>,
) -> Option<ClaudeName> {
    if here || seen.is_some() {
        return None;
    }
    Some(ClaudeName {
        conversation: held_id?.to_owned(),
        name: Some(current?.to_owned()),
        source: NameSource::Given,
    })
}

/// What a pane has after the conversation `id` was seen in it with the name
/// `found`: its name, and what was seen. `here` says that Rusterm named it,
/// `held_id` is the conversation id the tab held before this look (used only
/// when `seen` is `None`; see [`name_owner`]).
pub(crate) fn follow(
    current: Option<&str>,
    here: bool,
    held_id: Option<&str>,
    seen: Option<&ClaudeName>,
    id: &str,
    found: Option<&str>,
    source: NameSource,
) -> (Option<String>, Option<ClaudeName>) {
    let found = found
        .map(crate::start_claude::clean)
        .filter(|name| !name.trim().is_empty());
    let current = current.map(str::to_owned);
    let now = || ClaudeName {
        conversation: id.to_owned(),
        name: found.clone(),
        source,
    };
    let own = name_owner(seen, held_id) == Some(id);
    let before = seen.filter(|seen| seen.conversation == id);
    let kept_none = || ClaudeName {
        conversation: id.to_owned(),
        name: None,
        source: NameSource::Given,
    };
    // A name that Claude Code made up replaces no name that was set here, and
    // no name of its own conversation. An automatic title replaces no name set
    // here, and no given name of its own conversation (a name without a source
    // counts as given). What was seen of a `/rename` is kept, so that it does
    // not count as a new one later.
    let skip = match source {
        NameSource::Given => false,
        NameSource::Derived => here || current.is_some() && (before.is_some() || own),
        NameSource::Auto => {
            here || current.is_some()
                && match before {
                    Some(b) => b.source == NameSource::Given,
                    None => own,
                }
        }
    };
    if skip {
        let kept = before.cloned().unwrap_or_else(kept_none);
        return (current, Some(kept));
    }
    match before {
        Some(before) => match &found {
            // Claude Code does not say its name. Because `before` is of this
            // conversation, the current name is already its own (even when an
            // inner `claude` held `claude_session_id` in between, making `own`
            // false), so nothing changes.
            None => (current, Some(before.clone())),
            Some(_) if before.name == found && before.source == source && here => {
                (current, Some(before.clone()))
            }
            // Another name in the same conversation: a `/rename` (or the same
            // words changing source, e.g. automatic to given).
            Some(_) => (found.clone(), Some(now())),
        },
        // Another conversation changes no name that Rusterm gave.
        None if here => (current, Some(now())),
        None => (found.clone().or(current.filter(|_| own)), Some(now())),
    }
}

/// Returns `name` with characters that show nothing removed, so two names
/// that differ only by invisible characters compare equal. A zero width joiner
/// holds the signs of one picture together, so only one beside plain text or
/// at an end counts; a non-joiner between two letters that are not ASCII
/// changes how they look, so it stays.
pub(crate) fn strip_invisible(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let plain = |i: Option<usize>| i.and_then(|i| chars.get(i)).is_none_or(|c| c.is_ascii());
    let letter = |i: Option<usize>| {
        i.and_then(|i| chars.get(i))
            .is_some_and(|c| c.is_alphabetic() && !c.is_ascii())
    };
    chars
        .iter()
        .enumerate()
        .filter(|(i, c)| {
            !matches!(
                c,
                '\u{ad}'
                    | '\u{180e}'
                    | '\u{200b}'
                    | '\u{3164}'
                    | '\u{feff}'
                    | '\u{2060}'..='\u{2064}'
                    | '\u{e0000}'..='\u{e007f}'
            ) && match c {
                // Persian writes it between two letters.
                '\u{200c}' => letter(i.checked_sub(1)) && letter(Some(i + 1)),
                '\u{200d}' => !plain(i.checked_sub(1)) && !plain(Some(i + 1)),
                _ => true,
            }
        })
        .map(|(_, c)| *c)
        .collect()
}

/// Whether `name` holds a character that shows nothing, so that two names can
/// look the same.
fn looks_like_another(name: &str) -> bool {
    strip_invisible(name) != name
}

/// Cleans an explicit sender label so it stays on one line with no control
/// characters or direction marks, keeping its full length and returning
/// `None` when nothing remains after trimming outer whitespace.
pub(crate) fn clean_sender_label(raw: &str) -> Option<String> {
    let kept: String = raw
        .chars()
        .filter(|&c| !crate::start_claude::refused(c))
        .collect();
    let trimmed = kept.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// `raw` as a pane can be named, or why not.
pub(crate) fn checked(raw: &str) -> Result<String, String> {
    let limit = crate::start_claude::NAME_LIMIT;
    let why = if raw.trim().is_empty() {
        "it is empty"
    } else if raw.len() > limit {
        return Err(format!("the name is longer than {limit} bytes."));
    } else if crate::start_claude::clean(raw) != raw {
        "it holds a control character or a direction mark"
    } else if looks_like_another(raw) {
        "it holds a character that cannot be seen"
    } else if raw.trim() != raw {
        "it starts or ends with a space"
    } else if TabRef::parse(raw).is_some() || raw.parse::<f64>().is_ok() {
        "it reads as the number or the id of a tab"
    } else if raw == "@all" {
        "@all means every tab"
    } else {
        return Ok(raw.to_owned());
    };
    Err(format!("{raw:?} is not a valid session name: {why}."))
}

impl Rusterm {
    /// Gives the pane at this place the name `name`, which was [`checked`].
    pub(crate) fn name_pane_at(&mut self, ws_idx: usize, tab_idx: usize, name: &str) {
        let Some(ws) = self.workspaces.get_mut(ws_idx) else {
            return;
        };
        let Some(pane) = ws.sessions.get_mut(tab_idx) else {
            return;
        };
        pane.session_name = Some(name.to_owned());
        pane.former_name = Some(name.to_owned());
        pane.named_here = true;
        if ws.tab_sort != SortOrder::Manual {
            ws.apply_tab_sort();
        }
    }

    /// Names the pane of the tab `tab_id` anew.
    pub(crate) fn rename_named(&mut self, tab_id: &str, name: &str) {
        let place = self.workspaces.iter().enumerate().find_map(|(w, ws)| {
            let t = ws.sessions.iter().position(|pane| pane.tab_id == tab_id)?;
            Some((w, t))
        });
        if let Some((ws_idx, tab_idx)) = place {
            self.name_pane_at(ws_idx, tab_idx, name);
        }
    }

    /// Takes the name of the pane of the tab `tab_id` away. It shows its folder
    /// until a `/rename` or a new name.
    pub(crate) fn clear_name(&mut self, tab_id: &str) {
        let mut panes = self.workspaces.iter_mut().flat_map(|w| &mut w.sessions);
        if let Some(pane) = panes.find(|pane| pane.tab_id == tab_id) {
            pane.session_name = None;
            pane.former_name = None;
            pane.named_here = true;
        }
        for ws in &mut self.workspaces {
            if ws.tab_sort != SortOrder::Manual {
                ws.apply_tab_sort();
            }
        }
    }

    /// Gives the pane `id` the name `name`.
    #[cfg(test)]
    pub(crate) fn name_pane(&mut self, id: SessionId, name: &str) -> Result<(), String> {
        let name = checked(name)?;
        let (ws_idx, tab_idx) = crate::find_session_location(self, id)
            .ok_or_else(|| format!("session {id} not found"))?;
        self.name_pane_at(ws_idx, tab_idx, &name);
        Ok(())
    }

    /// The workspace of the pane `id`, when another pane has its name: a
    /// notification has to say which of them it is.
    pub(crate) fn workspace_of_a_shared_name(&self, id: SessionId) -> Option<&str> {
        let (ws_idx, tab_idx) = crate::find_session_location(self, id)?;
        let ws = &self.workspaces[ws_idx];
        let name = ws.sessions[tab_idx].session_name.as_deref()?;
        let panes = self.workspaces.iter().flat_map(|w| &w.sessions);
        let shared = panes.filter(|pane| pane.display_name() == name).count() > 1;
        shared.then_some(ws.name.as_str())
    }
}

/// What a saved tab takes of the name of `claude`, which runs in it.
/// Returns `true` when `tab` changed.
#[cfg(test)]
pub(crate) fn apply_saved(tab: &mut Value, claude: &ClaudeSessionInfo) -> bool {
    let held_id = tab["claude_session_id"].as_str().map(str::to_owned);
    apply_saved_for(tab, claude, held_id.as_deref())
}

/// As [`apply_saved`], with `held_id` being the conversation id the tab held
/// before this look (used by `save_ids_at` after updating the id).
#[cfg(test)]
pub(crate) fn apply_saved_for(
    tab: &mut Value,
    claude: &ClaudeSessionInfo,
    held_id: Option<&str>,
) -> bool {
    apply_saved_with(tab, claude, held_id, false)
}

/// As [`apply_saved_for`], optionally keeping an existing `session_name` when
/// `follow` returns `None` (used by `move_in`, which never drops a name from
/// the old app's file).
pub(crate) fn apply_saved_with(
    tab: &mut Value,
    claude: &ClaudeSessionInfo,
    held_id: Option<&str>,
    keep_existing_name: bool,
) -> bool {
    let here = tab["named_here"] == true;
    let seen = serde_json::from_value::<ClaudeName>(tab["claude_name"].clone()).ok();
    if claude.inner {
        if let Some(owner) =
            keep_owner_for_inner(tab["session_name"].as_str(), here, held_id, seen.as_ref())
        {
            if let Ok(owner) = serde_json::to_value(owner) {
                tab["claude_name"] = owner;
                return true;
            }
        }
        return false;
    }
    let (name, seen) = follow(
        tab["session_name"].as_str(),
        here,
        held_id,
        seen.as_ref(),
        &claude.id,
        claude.name.as_deref(),
        claude.name_source(),
    );
    let mut changed = false;
    match name {
        Some(name) => {
            if tab.get("session_name").and_then(Value::as_str) != Some(name.as_str()) {
                tab["session_name"] = name.into();
                changed = true;
            }
        }
        None if keep_existing_name => {}
        None => {
            if let Some(obj) = tab.as_object_mut() {
                changed |= obj.remove("session_name").is_some_and(|v| !v.is_null());
            }
        }
    }
    if let Some(seen) = seen {
        // Skip storing an empty remembered entry when the tab was never named
        // here, had nothing remembered yet, and this look did not change the
        // name (keeps existing saved files minimal and avoids writing on
        // skipped auto titles or unnamed same-conversation looks over old files).
        let empty_new =
            seen.name.is_none() && tab.get("claude_name").is_none() && !here && !changed;
        if !empty_new {
            if let Ok(seen) = serde_json::to_value(seen) {
                if tab.get("claude_name") != Some(&seen) {
                    tab["claude_name"] = seen;
                    changed = true;
                }
            }
        }
    }
    changed
}

#[cfg(test)]
#[path = "pane_name_tests.rs"]
mod tests;
