//! Tab Inspector `Messages` section (#539 PR 2): waiting messages on top,
//! followed by `Received` / `Sent` in-memory history.
//!
//! Design: `inspector-539.html` v2 (`frame=sections`), approved 2027-01-01.
//! History is only read while the Inspector is shown and `Messages` is
//! unfolded; changes to `MessageHub` wake the window without polling.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use surface::{Align, Color, Corners, Edges, Length, Node, Role, Style};
use surface_app::{CursorStyle, Roving, View};
use unicode_segmentation::UnicodeSegmentation;
use weave_desktop::{action, Setup};
use weave_reactive::{effect, ReadSignal, WriteSignal};

use crate::look::{
    ERROR, ON_SECONDARY_CONTAINER, ON_SURFACE, ON_SURFACE_VARIANT, OUTLINE, PRIMARY,
    SECONDARY_CONTAINER,
};
use crate::process_page::InspectorSection;
use crate::view::{group, medium, mono, spacer, text, V};
use crate::{msg_queue_view, Rusterm, Session, SessionId, Shared, Ui};

/// Divider between history rows (`--line: #253944` in `inspector-539.html`).
const LINE: Color = Color::rgb(0x25, 0x39, 0x44);
/// Maximum history entries shown before `Show all`.
pub(crate) const PREVIEW_LIMIT: usize = 5;
/// Maximum history entries retained in `MessageHub` (and shown with `Show all`).
pub(crate) const MAX_HISTORY_CAP: usize = 500;
/// Maximum sanitized characters copied from a message body while holding the
/// history lock (keeps lock time short even for 64 KiB bodies).
pub(crate) const HISTORY_COPY_CHARS: usize = 240;
/// Maximum sanitized characters copied for sender/receiver names and reasons.
const META_COPY_CHARS: usize = 160;
/// Text width inside the `Messages` section body:
/// `320 - 2 * 8 (outer pad) - 2 * 10 (section body pad) = 284`.
const BODY_TEXT_WIDTH: f32 = 284.;
const BODY_TEXT_SIZE: f32 = 12.5;
const STATUS_TEXT_SIZE: f32 = 11.;
const EMPTY_ALL_TEXT: &str = "No messages. What other tabs send to this tab appears here.";
const EMPTY_WAITING_TEXT: &str = "No message waits.";
const RESTART_NOTE: &str = concat!(
    "The list starts again when ",
    crate::names::app!(),
    " restarts."
);

/// Which direction of message history the `Messages` section shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum MessageDirection {
    #[default]
    Received,
    Sent,
}

/// Cache key identifying what history snapshot is currently wanted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WatchKey {
    pub(crate) profile_id: String,
    pub(crate) tab_id: String,
    pub(crate) session_id: Option<SessionId>,
    pub(crate) direction: MessageDirection,
    pub(crate) show_all: bool,
}

/// Sanitized, bounded snapshot of one message history entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HistoryEntryView {
    pub(crate) id: u64,
    /// Tab id of the other party (sender for `Received`, receiver for `Sent`),
    /// when known. Used to look up its current name at render time.
    pub(crate) other_tab_id: Option<String>,
    /// Fallback sanitized name captured when the message was recorded.
    pub(crate) stored_other_name: String,
    /// Unix milliseconds when the message was sent (`0` if unknown).
    pub(crate) sent_at_ms: u64,
    /// Sanitized text prefix copied under the history lock.
    pub(crate) preview: String,
    /// Whether the body exceeded what was copied.
    pub(crate) truncated: bool,
    pub(crate) status: String,
    pub(crate) reason: Option<String>,
    pub(crate) outcome_unknown: bool,
}

/// Snapshot of history entries for one tab and direction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HistorySnapshot {
    pub(crate) key: WatchKey,
    pub(crate) entries: Vec<HistoryEntryView>,
    /// Total number of matching entries (including those past `PREVIEW_LIMIT`).
    pub(crate) total_count: usize,
    /// Whether the same tab has any entry in the opposite direction.
    pub(crate) has_any_in_other_direction: bool,
}

/// Transient UI state and cached history snapshot for the `Messages` section.
/// Never saved to disk.
#[derive(Clone, Debug, Default)]
pub(crate) struct MessagesPanelState {
    pub(crate) direction: MessageDirection,
    /// Set to `(tab_id, direction)` while `Show all` is active; cleared when
    /// the user switches tab or direction, or on restart.
    pub(crate) show_all_for: Option<(String, MessageDirection)>,
    /// Last tab whose `Messages` section was actually shown, so a tab change
    /// that happens while the section is folded/closed still clears `Show all`.
    pub(crate) last_shown_tab_id: Option<String>,
    pub(crate) snapshot: Option<HistorySnapshot>,
    /// Tracks how many times `MessageHub` was actually read (for tests).
    #[cfg(test)]
    pub(crate) read_count: usize,
}

impl MessagesPanelState {
    pub(crate) fn is_show_all(&self, tab_id: &str) -> bool {
        self.show_all_for
            .as_ref()
            .is_some_and(|(t, d)| t == tab_id && *d == self.direction)
    }

    pub(crate) fn set_direction(&mut self, tab_id: &str, dir: MessageDirection) {
        if self.direction != dir {
            self.direction = dir;
            self.show_all_for = None;
            self.snapshot = None;
        } else if self
            .show_all_for
            .as_ref()
            .is_some_and(|(t, d)| t != tab_id || *d != dir)
        {
            self.show_all_for = None;
        }
    }

    pub(crate) fn activate_show_all(&mut self, tab_id: &str) {
        self.show_all_for = Some((tab_id.to_owned(), self.direction));
    }

    /// Drops `show_all` when the inspected tab changes so revisiting a tab
    /// returns to the 5-entry preview.
    pub(crate) fn clear_show_all_if_other_tab(&mut self, tab_id: &str) {
        if self.show_all_for.as_ref().is_some_and(|(t, _)| t != tab_id) {
            self.show_all_for = None;
        }
    }

    #[cfg(test)]
    pub(crate) fn read_count(&self) -> usize {
        self.read_count
    }
}

fn is_forbidden_bidi(c: char) -> bool {
    matches!(
        c,
        '\u{2028}' | '\u{2029}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// Slices at most `max_chars` raw Unicode scalar values from `raw` so holding
/// the history lock is always O(max_chars), even for 64 KiB of control chars.
fn raw_prefix(raw: &str, max_chars: usize) -> (&str, bool) {
    match raw.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => (&raw[..byte_idx], true),
        None => (raw, false),
    }
}

/// Wraps and clamps status text (including long `Not certain: ...` reasons) to
/// at most 2 visual lines fitting `width` at `STATUS_TEXT_SIZE`, ending with
/// `…` if truncated so nothing is ever cut without a sign.
pub(crate) fn status_lines(raw: &str, width: f32) -> Vec<String> {
    two_lines(raw, false, width, STATUS_TEXT_SIZE)
}

/// Sanitizes at most `max_chars` characters from `raw`, stopping early so a
/// 64 KiB body is never scanned or copied in full.
///
/// Strips control characters (preserving `\n` when `!single_line`) and
/// direction/bidi override characters. Returns `(clean, truncated)`.
pub(crate) fn sanitize_prefix(raw: &str, max_chars: usize, single_line: bool) -> (String, bool) {
    let mut out = String::with_capacity(max_chars.min(raw.len()));
    let mut chars = raw.chars().peekable();
    let mut count = 0usize;
    let mut lines = 1usize;
    let mut prev_space = true;
    let mut truncated = false;

    while let Some(c) = chars.next() {
        let mapped = match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                if single_line {
                    Some(' ')
                } else {
                    Some('\n')
                }
            }
            '\n' => {
                if single_line {
                    Some(' ')
                } else {
                    Some('\n')
                }
            }
            c if is_forbidden_bidi(c) => None,
            c if c.is_control() => None,
            c => Some(c),
        };
        let Some(ch) = mapped else {
            continue;
        };
        if single_line {
            if ch.is_whitespace() {
                if !prev_space {
                    if count >= max_chars {
                        truncated = true;
                        break;
                    }
                    out.push(' ');
                    count += 1;
                    prev_space = true;
                }
                continue;
            }
            prev_space = false;
        } else if ch == '\n' {
            lines += 1;
            if lines > 2 {
                truncated = true;
                break;
            }
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }

    if single_line && out.ends_with(' ') {
        out.pop();
    }
    (out, truncated)
}

/// Wraps and clamps sanitized text to at most 2 visual lines fitting `width`
/// at `size` px, appending `…` when truncated. Character-safe for UTF-8, CJK,
/// and emoji.
pub(crate) fn two_lines(clean: &str, truncated: bool, width: f32, size: f32) -> Vec<String> {
    if clean.is_empty() {
        return if truncated {
            vec!["…".to_owned()]
        } else {
            Vec::new()
        };
    }
    let mut lines: Vec<String> = Vec::with_capacity(2);
    let mut was_cut = truncated;
    let ellipsis_w = crate::inspector::width_of("…", size);

    for (para_idx, para) in clean.split('\n').enumerate() {
        if para_idx >= 2 || lines.len() >= 2 {
            was_cut = true;
            break;
        }
        let mut remaining = para;
        while lines.len() < 2 {
            let max_w = if lines.len() == 1 && was_cut {
                (width - ellipsis_w).max(0.)
            } else {
                width
            };
            if crate::inspector::width_of(remaining, size) <= max_w {
                lines.push(remaining.to_owned());
                remaining = "";
                break;
            }
            let is_last_line = lines.len() == 1;
            let limit = if is_last_line {
                (width - ellipsis_w).max(0.)
            } else {
                width
            };
            let mut used = 0.;
            let mut fit_end = 0usize;
            let mut last_space = None;
            for (start, g) in remaining.grapheme_indices(true) {
                let gw = crate::inspector::width_of(g, size);
                if used + gw > limit && start > 0 {
                    break;
                }
                used += gw;
                fit_end = start + g.len();
                if g.chars().all(char::is_whitespace) {
                    last_space = Some((start, fit_end));
                }
            }
            if fit_end == 0 {
                // Always advance by at least one grapheme.
                if let Some((_, g)) = remaining.grapheme_indices(true).next() {
                    fit_end = g.len();
                } else {
                    break;
                }
            }
            if is_last_line {
                let cut = if let Some((ws_start, _)) = last_space.filter(|(s, _)| *s > 0) {
                    if ws_start + remaining[ws_start..].len() > fit_end {
                        ws_start
                    } else {
                        fit_end
                    }
                } else {
                    fit_end
                };
                lines.push(remaining[..cut].trim_end().to_owned());
                was_cut = true;
                remaining = "";
                break;
            }
            let (line_end, next_start) = match last_space {
                Some((ws_start, ws_end)) if ws_start > 0 => (ws_start, ws_end),
                _ => (fit_end, fit_end),
            };
            lines.push(remaining[..line_end].trim_end().to_owned());
            remaining = remaining[next_start..].trim_start();
            if remaining.is_empty() {
                break;
            }
        }
        if !remaining.is_empty() {
            was_cut = true;
            break;
        }
    }

    if lines.is_empty() {
        if was_cut {
            lines.push("…".to_owned());
        }
        return lines;
    }
    if was_cut {
        if let Some(last) = lines.last_mut() {
            // Ensure adding `…` stays within `width`.
            while !last.is_empty() && crate::inspector::width_of(last, size) + ellipsis_w > width {
                if let Some((start, _)) = last.grapheme_indices(true).next_back() {
                    last.truncate(start);
                } else {
                    break;
                }
            }
            let trimmed = last.trim_end().len();
            last.truncate(trimmed);
            last.push('…');
        }
    }
    lines
}

/// Human-readable status text and whether a red dot is shown (Rule 8).
pub(crate) fn status_display(
    status: &str,
    reason: Option<&str>,
    outcome_unknown: bool,
) -> (String, bool) {
    let reason = reason.map(str::trim).filter(|r| !r.is_empty());
    match status {
        "delivered" => ("Delivered".to_owned(), false),
        "taken" => ("Taken by the agent".to_owned(), false),
        "withdrawn" => ("Withdrawn by the sender".to_owned(), false),
        "queued" | "starting" => match reason {
            Some(why) => (format!("Waiting: {why}"), false),
            None => ("Waiting".to_owned(), false),
        },
        "failed" if outcome_unknown => match reason {
            Some(why) => (format!("Not certain: {why}"), false),
            None => ("Not certain".to_owned(), false),
        },
        "failed" => match reason {
            Some(why) => (format!("Not delivered: {why}"), true),
            None => ("Not delivered".to_owned(), true),
        },
        other => match reason {
            Some(why) => (format!("{other}: {why}"), false),
            None => (other.to_owned(), false),
        },
    }
}

/// Resolves the display name of the other tab at render time: its current name
/// if it is still open in the profile, otherwise the name stored in the record.
/// Prefixes `"To "` for `Sent` entries (Rule 6).
pub(crate) fn other_tab_label(
    app: &Rusterm,
    entry: &HistoryEntryView,
    direction: MessageDirection,
) -> String {
    let live_name = entry.other_tab_id.as_deref().and_then(|tid| {
        app.workspaces
            .iter()
            .flat_map(|ws| &ws.sessions)
            .find(|s| s.tab_id == tid)
            .map(|s| s.display_name().to_owned())
    });
    let raw = live_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(entry.stored_other_name.as_str());
    let (clean, truncated) = sanitize_prefix(raw, META_COPY_CHARS, true);
    let shown = if clean.is_empty() {
        "Unknown tab".to_owned()
    } else if truncated {
        format!("{clean}…")
    } else {
        clean
    };
    match direction {
        MessageDirection::Received => shown,
        MessageDirection::Sent => format!("To {shown}"),
    }
}

struct RawHistoryEntry {
    id: u64,
    other_tab_id: Option<String>,
    raw_other_name: String,
    other_name_cut: bool,
    sent_at_ms: u64,
    raw_message: String,
    message_cut: bool,
    status: String,
    raw_reason: Option<(String, bool)>,
    outcome_unknown: bool,
}

struct RawHistoryBatch {
    key: WatchKey,
    entries: Vec<RawHistoryEntry>,
    total_count: usize,
    has_any_in_other_direction: bool,
}

/// Copies only the top `cap` bounded raw prefixes while holding the `MSG_HUB`
/// lock, ordered by `(sent_at_ms desc, id desc)` (so a slow earlier message
/// recorded after newer ones never pushes a newer entry out).
fn copy_raw_history_from(hub: &crate::MessageHub, key: WatchKey) -> RawHistoryBatch {
    let cap = if key.show_all {
        MAX_HISTORY_CAP
    } else {
        PREVIEW_LIMIT
    };
    let mut matches = Vec::new();
    let mut has_any_in_other_direction = false;

    for r in hub.history.iter() {
        if r.profile_id != key.profile_id {
            continue;
        }
        let is_received = r.tab_id == key.tab_id && r.status != "queued" && r.status != "starting";
        let is_sent = match r.from_tab_id.as_deref() {
            Some(ft) => ft == key.tab_id,
            None => key.session_id.is_some() && r.from_session_id == key.session_id,
        };
        let matches_dir = match key.direction {
            MessageDirection::Received => is_received,
            MessageDirection::Sent => is_sent,
        };
        let matches_other = match key.direction {
            MessageDirection::Received => is_sent,
            MessageDirection::Sent => is_received,
        };
        if matches_other {
            has_any_in_other_direction = true;
        }
        if matches_dir {
            matches.push((r.sent_at_ms, r.id, r));
        }
    }

    let total_count = matches.len();
    matches.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let entries = matches
        .into_iter()
        .take(cap)
        .map(|(_, _, r)| {
            let (raw_msg, message_cut) = raw_prefix(&r.message, HISTORY_COPY_CHARS);
            let raw_reason = r.reason.as_deref().map(|why| {
                let (s, cut) = raw_prefix(why, META_COPY_CHARS);
                (s.to_owned(), cut)
            });
            let (other_tab_id, raw_other) = match key.direction {
                MessageDirection::Received => (r.from_tab_id.clone(), r.from_label.as_str()),
                MessageDirection::Sent => (
                    Some(r.tab_id.clone()),
                    r.to_name.as_deref().unwrap_or(r.tab_id.as_str()),
                ),
            };
            let (raw_name, other_name_cut) = raw_prefix(raw_other, META_COPY_CHARS);
            RawHistoryEntry {
                id: r.id,
                other_tab_id,
                raw_other_name: raw_name.to_owned(),
                other_name_cut,
                sent_at_ms: r.sent_at_ms,
                raw_message: raw_msg.to_owned(),
                message_cut,
                status: r.status.clone(),
                raw_reason,
                outcome_unknown: r.outcome_unknown,
            }
        })
        .collect();

    RawHistoryBatch {
        key,
        entries,
        total_count,
        has_any_in_other_direction,
    }
}

/// Sanitizes the copied raw prefixes *after* the `MSG_HUB` lock is released.
fn finish_history_snapshot(batch: RawHistoryBatch) -> HistorySnapshot {
    let entries = batch
        .entries
        .into_iter()
        .map(|raw| {
            let (preview, clean_cut) = sanitize_prefix(&raw.raw_message, HISTORY_COPY_CHARS, false);
            let reason = raw.raw_reason.map(|(why, raw_cut)| {
                let (clean, clean_cut) = sanitize_prefix(&why, META_COPY_CHARS, true);
                if raw_cut || clean_cut {
                    format!("{clean}…")
                } else {
                    clean
                }
            });
            let (name, name_clean_cut) =
                sanitize_prefix(&raw.raw_other_name, META_COPY_CHARS, true);
            let stored_other_name = if raw.other_name_cut || name_clean_cut {
                format!("{name}…")
            } else {
                name
            };
            HistoryEntryView {
                id: raw.id,
                other_tab_id: raw.other_tab_id,
                stored_other_name,
                sent_at_ms: raw.sent_at_ms,
                preview,
                truncated: raw.message_cut || clean_cut,
                status: raw.status,
                reason,
                outcome_unknown: raw.outcome_unknown,
            }
        })
        .collect();

    HistorySnapshot {
        key: batch.key,
        entries,
        total_count: batch.total_count,
        has_any_in_other_direction: batch.has_any_in_other_direction,
    }
}

/// Reads the minimal snapshot needed for `key`. Holds the `MSG_HUB` lock only
/// to select the top entries by `(sent_at_ms desc, id desc)` and copy bounded
/// raw prefixes; sanitization runs after the lock is dropped.
pub(crate) fn read_history_snapshot(key: WatchKey) -> HistorySnapshot {
    let batch = match crate::msg_hub().lock() {
        Ok(hub) => copy_raw_history_from(&hub, key),
        Err(_) => {
            return HistorySnapshot {
                key,
                entries: Vec::new(),
                total_count: 0,
                has_any_in_other_direction: false,
            };
        }
    };
    finish_history_snapshot(batch)
}

#[cfg(test)]
fn read_history_snapshot_from(hub: &crate::MessageHub, key: WatchKey) -> HistorySnapshot {
    finish_history_snapshot(copy_raw_history_from(hub, key))
}

impl Rusterm {
    /// Returns the history cache key when `Messages` is visible on screen, or
    /// `None` when the Inspector is closed/hidden or `Messages` is folded.
    pub(crate) fn messages_watch_key(&self) -> Option<WatchKey> {
        let session = self.inspected()?;
        if !self.section_open(session, InspectorSection::Messages) {
            return None;
        }
        Some(WatchKey {
            profile_id: self.profile.id.clone(),
            tab_id: session.tab_id.clone(),
            session_id: session.live,
            direction: self.messages_panel.direction,
            show_all: self.messages_panel.is_show_all(&session.tab_id),
        })
    }

    /// Refreshes the cached history snapshot if `Messages` is open and either
    /// `force` is set (background hub change) or the key changed.
    /// When hidden/folded, clears the cached snapshot without locking `MSG_HUB`
    /// so reopening always reads fresh once.
    pub(crate) fn sync_messages_history(&mut self, force: bool) {
        if let Some(active_tab_id) = self
            .current()
            .and_then(crate::Workspace::current)
            .map(|s| s.tab_id.clone())
        {
            if self.messages_panel.last_shown_tab_id.as_deref() != Some(active_tab_id.as_str()) {
                self.messages_panel
                    .clear_show_all_if_other_tab(&active_tab_id);
                self.messages_panel.last_shown_tab_id = Some(active_tab_id);
            }
        }
        let Some(key) = self.messages_watch_key() else {
            self.messages_panel.snapshot = None;
            return;
        };
        let needs_read = force
            || self
                .messages_panel
                .snapshot
                .as_ref()
                .is_none_or(|snap| snap.key != key);
        if !needs_read {
            return;
        }
        #[cfg(test)]
        {
            self.messages_panel.read_count += 1;
        }
        let snapshot = read_history_snapshot(key);
        self.messages_panel.snapshot = Some(snapshot);
    }

    /// Earliest instant when any displayed waiting-message or history-entry
    /// elapsed label in `Messages` changes next.
    pub(crate) fn earliest_messages_tick(
        &self,
        session: &Session,
        now_wall_ms: u64,
        now_mono: Instant,
    ) -> Option<Instant> {
        let wait_tick = self
            .msg_queue
            .list_for_tab(&session.tab_id)
            .into_iter()
            .map(|m| msg_queue_view::next_wait_tick(m.queued_at_ms, now_wall_ms, now_mono))
            .min();
        let history_tick = self
            .messages_panel
            .snapshot
            .as_ref()
            .filter(|snap| {
                snap.key.profile_id == self.profile.id
                    && snap.key.tab_id == session.tab_id
                    && snap.key.direction == self.messages_panel.direction
            })
            .and_then(|snap| {
                snap.entries
                    .iter()
                    .filter(|e| e.sent_at_ms > 0)
                    .map(|e| msg_queue_view::next_wait_tick(e.sent_at_ms, now_wall_ms, now_mono))
                    .min()
            });
        match (wait_tick, history_tick) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

/// Watches `MessageHub` updates without polling. While `Messages` is folded or
/// the Inspector is closed, background hub updates do not even wake the UI.
pub(crate) fn watch(cx: &mut Setup, state: ReadSignal<Rusterm>, set_state: WriteSignal<Rusterm>) {
    let (changed_tx, changed_rx) = cx.channel::<()>();
    let visible = Arc::new(AtomicBool::new(false));
    let visible_for_hub = Arc::clone(&visible);
    let guard = crate::watch_msg_hub(Arc::new(move || {
        if visible_for_hub.load(Ordering::Acquire) {
            changed_tx.send(());
        }
    }));

    let last_key = RefCell::new(None::<WatchKey>);
    let last_active_tab_id = RefCell::new(None::<String>);
    effect(move || {
        let (active_tab_id, key) = state.with(|app| {
            let active = app
                .current()
                .and_then(crate::Workspace::current)
                .map(|s| s.tab_id.clone());
            (active, app.messages_watch_key())
        });
        let tab_changed = match (
            last_active_tab_id.borrow().as_deref(),
            active_tab_id.as_deref(),
        ) {
            (Some(prev), Some(next)) => prev != next,
            _ => false,
        };
        if last_active_tab_id.borrow().as_deref() != active_tab_id.as_deref() {
            last_active_tab_id.replace(active_tab_id.clone());
        }
        let is_open = key.is_some();
        visible.store(is_open, Ordering::Release);
        let key_changed = *last_key.borrow() != key;
        if tab_changed || key_changed {
            let was_open = last_key.borrow().is_some();
            last_key.replace(key);
            if is_open {
                set_state.update(move |app| {
                    app.sync_messages_history(false);
                });
            } else if was_open || tab_changed {
                set_state.update(move |app| {
                    app.messages_panel.snapshot = None;
                    if let Some(tid) = active_tab_id.as_deref() {
                        app.messages_panel.clear_show_all_if_other_tab(tid);
                        app.messages_panel.last_shown_tab_id = Some(tid.to_owned());
                    }
                });
            }
        }
    });

    cx.receive(changed_rx, move |()| {
        let _keep_alive = &guard;
        if state.with(|app| app.messages_watch_key().is_some()) {
            crate::redraws::arrived("messages history");
            set_state.update(|app| app.sync_messages_history(true));
        }
    });
}

fn direction_switch(current: MessageDirection, tab_id: String, (_, set_state): Shared) -> V {
    let choices = [
        (
            "inspector-messages-dir-received",
            "Received",
            MessageDirection::Received,
        ),
        (
            "inspector-messages-dir-sent",
            "Sent",
            MessageDirection::Sent,
        ),
    ];
    let count = choices.len();
    let items: Vec<V> = choices
        .into_iter()
        .enumerate()
        .map(|(i, (cid, label, dir))| {
            let selected = current == dir;
            let corners = Corners {
                top_left: if i == 0 { 14. } else { 0. },
                bottom_left: if i == 0 { 14. } else { 0. },
                top_right: if i + 1 == count { 14. } else { 0. },
                bottom_right: if i + 1 == count { 14. } else { 0. },
            };
            let mut style = Style::row()
                .height(Length::Px(26.))
                .grow(1.)
                .align(Align::Center)
                .justify(Align::Center)
                .corners(corners)
                .foreground(if selected {
                    ON_SECONDARY_CONTAINER
                } else {
                    ON_SURFACE
                })
                .state_layer(ON_SURFACE);
            if selected {
                style = style.background(SECONDARY_CONTAINER);
            }
            let shown = if selected {
                format!("✓ {label}")
            } else {
                label.to_owned()
            };
            let ink = if selected {
                ON_SECONDARY_CONTAINER
            } else {
                ON_SURFACE
            };
            let tid = tab_id.clone();
            let make_pick = move || {
                let tid = tid.clone();
                action(move || {
                    set_state.update(|app| {
                        app.messages_panel.set_direction(&tid, dir);
                        app.sync_messages_history(false);
                    });
                })
            };
            let key_pick = make_pick.clone();
            let btn = View::new(
                crate::look::focusable(Role::Radio, label, style)
                    .id(cid)
                    .checked(selected),
            )
            .children([medium(&shown, 12., ink)])
            .cursor(CursorStyle::Pointer)
            .on_key(move |press| {
                if press.modifiers != surface_app::Modifiers::default() || press.repeat {
                    return None;
                }
                matches!(press.key, surface_app::Key::Enter | surface_app::Key::Space)
                    .then(&key_pick)
            })
            .on_press(make_pick());
            if i > 0 {
                group(
                    "",
                    Style::row().grow(1.).align(Align::Center),
                    [
                        group(
                            "",
                            Style::default()
                                .width(Length::Px(1.))
                                .height(Length::Px(26.))
                                .background(OUTLINE),
                            [],
                        ),
                        btn,
                    ],
                )
            } else {
                btn
            }
        })
        .collect();
    View::new(
        Node::new(Role::RadioGroup, "Which messages")
            .id("inspector-messages-direction")
            .styled(
                Style::row()
                    .height(Length::Px(28.))
                    .radius(14.)
                    .border(1., OUTLINE)
                    .shrink(0.),
            ),
    )
    .children(items)
    .roving_first(Roving::horizontal(false))
}

fn history_row(
    app: &Rusterm,
    entry: &HistoryEntryView,
    direction: MessageDirection,
    now_ms: u64,
    first: bool,
) -> V {
    let who = other_tab_label(app, entry, direction);
    let ago = if entry.sent_at_ms > 0 {
        msg_queue_view::wait_label(entry.sent_at_ms, now_ms).0
    } else {
        String::new()
    };
    let mut header_children = vec![
        group(
            "",
            Style::row().shrink(1.).clip(true),
            [mono(&who, 11., ON_SURFACE)],
        ),
        spacer(),
    ];
    if !ago.is_empty() {
        header_children.push(text(&ago, 11., ON_SURFACE_VARIANT));
    }
    let meta = group(
        "",
        Style::row().gap(6.).align(Align::Center),
        header_children,
    );

    let mut rows = vec![meta];
    for line in two_lines(
        &entry.preview,
        entry.truncated,
        BODY_TEXT_WIDTH,
        BODY_TEXT_SIZE,
    ) {
        rows.push(text(&line, BODY_TEXT_SIZE, ON_SURFACE));
    }

    let (status_text, is_error) = status_display(
        &entry.status,
        entry.reason.as_deref(),
        entry.outcome_unknown,
    );
    let status_color = if is_error { ERROR } else { ON_SURFACE_VARIANT };
    let status_width = (BODY_TEXT_WIDTH - if is_error { 8. + 6. } else { 0. }).max(40.);
    let status_text_lines = status_lines(&status_text, status_width)
        .into_iter()
        .map(|line| text(&line, STATUS_TEXT_SIZE, status_color))
        .collect::<Vec<_>>();
    let mut status_children = Vec::new();
    if is_error {
        status_children.push(group(
            "",
            Style::row()
                .padding_edges(Edges {
                    left: 0.,
                    right: 0.,
                    top: 3.,
                    bottom: 0.,
                })
                .shrink(0.),
            [V::new(
                Node::new(Role::Group, "").styled(
                    Style::default()
                        .width(Length::Px(8.))
                        .height(Length::Px(8.))
                        .radius(4.)
                        .background(ERROR)
                        .shrink(0.),
                ),
            )],
        ));
    }
    status_children.push(group(
        "",
        Style::column().gap(1.).shrink(1.),
        status_text_lines,
    ));
    rows.push(group(
        "",
        Style::row().gap(6.).align(Align::Start),
        status_children,
    ));

    let mut row_children = Vec::new();
    if !first {
        row_children.push(group(
            "",
            Style::default()
                .height(Length::Px(1.))
                .background(LINE)
                .shrink(0.),
            [],
        ));
    }
    row_children.push(group(
        "",
        Style::column().gap(3.).padding_edges(Edges {
            left: 0.,
            right: 0.,
            top: if first { 0. } else { 7. },
            bottom: 0.,
        }),
        rows,
    ));

    V::new(
        Node::new(Role::Group, format!("Message {who}"))
            .id(format!("inspector-messages-item-{}", entry.id))
            .styled(Style::column().gap(7.).shrink(0.)),
    )
    .children(row_children)
}

fn next_focus_after_show_all(app: &Rusterm, session: &Session) -> &'static str {
    let order = app.effective_section_order(session);
    if let Some(pos) = order.iter().position(|s| *s == InspectorSection::Messages) {
        if let Some(next) = order.get(pos + 1) {
            return next.header_id();
        }
    }
    InspectorSection::Messages.header_id()
}

/// Renders the `Messages` section body. Reads only `app.msg_queue` and the
/// cached `app.messages_panel.snapshot`; never locks `MSG_HUB` during render.
pub(crate) fn body(app: &Rusterm, session: &Session, state: Shared, ui: &Ui) -> V {
    let waiting_count = app.msg_queue.count_for_tab(&session.tab_id);
    let block = app.msg_queue.block_reason(&session.tab_id);
    let direction = app.messages_panel.direction;
    let snapshot = app.messages_panel.snapshot.as_ref().filter(|snap| {
        snap.key.profile_id == app.profile.id
            && snap.key.tab_id == session.tab_id
            && snap.key.direction == direction
    });
    let total_count = snapshot.map_or(0, |s| s.total_count);
    let has_other = snapshot.is_some_and(|s| s.has_any_in_other_direction);
    let empty_all = waiting_count == 0 && block.is_none() && total_count == 0 && !has_other;

    if empty_all {
        return V::new(
            Node::new(Role::Group, "Messages")
                .id("inspector-messages")
                .styled(Style::column().gap(6.).shrink(0.)),
        )
        .children([text(EMPTY_ALL_TEXT, 11.5, ON_SURFACE_VARIANT)]);
    }

    let mut children = Vec::new();
    if waiting_count > 0 {
        if let Some(queue_view) = msg_queue_view::section(app, session, state, ui) {
            children.push(queue_view);
        }
    } else {
        children.push(text(EMPTY_WAITING_TEXT, 11.5, ON_SURFACE_VARIANT));
        if let Some(reason) = block {
            children.push(text(reason, 11.5, ON_SURFACE_VARIANT));
        }
    }

    children.push(direction_switch(direction, session.tab_id.clone(), state));

    let now_ms = msg_queue_view::wall_now_ms();
    let entries = snapshot.map_or(&[][..], |s| s.entries.as_slice());
    if entries.is_empty() {
        let empty_dir = match direction {
            MessageDirection::Received => "Nothing received yet.",
            MessageDirection::Sent => "Nothing sent yet.",
        };
        children.push(text(empty_dir, 11.5, ON_SURFACE_VARIANT));
    } else {
        let list: Vec<V> = entries
            .iter()
            .enumerate()
            .map(|(idx, entry)| history_row(app, entry, direction, now_ms, idx == 0))
            .collect();
        children.push(group("", Style::column().gap(7.).shrink(0.), list));
    }

    if total_count > entries.len() {
        let label = format!("Show all ({total_count})");
        let tid = session.tab_id.clone();
        let next_focus = next_focus_after_show_all(app, session);
        let focus_ui = ui.clone();
        let btn = V::new(
            crate::look::focusable(
                Role::Button,
                &label,
                Style::row()
                    .padding_edges(Edges {
                        left: 0.,
                        right: 0.,
                        top: 2.,
                        bottom: 2.,
                    })
                    .state_layer(PRIMARY),
            )
            .id("inspector-messages-show-all"),
        )
        .children([medium(&label, 11.5, PRIMARY)])
        .cursor(CursorStyle::Pointer)
        .on_press(action(move || {
            state.1.update(|app| {
                app.messages_panel.activate_show_all(&tid);
                app.sync_messages_history(false);
            });
            if let Some(sessions) = &focus_ui {
                sessions.focus_node(next_focus);
            }
        }));
        children.push(group("", Style::row().shrink(0.), [btn, spacer()]));
    } else {
        children.push(text(RESTART_NOTE, 11., ON_SURFACE_VARIANT));
    }

    V::new(
        Node::new(Role::Group, "Messages")
            .id("inspector-messages")
            .styled(Style::column().gap(9.).shrink(0.)),
    )
    .children(children)
}

#[cfg(test)]
#[path = "messages_view_tests.rs"]
mod tests;
