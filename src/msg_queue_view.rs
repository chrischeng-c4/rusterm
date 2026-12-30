//! Tab Inspector `Queued messages` section and quiet count pills (#510, Part 2).
//!
//! No steer button or steer text in this version: messages are delivered in
//! order after the current turn ends.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use surface::{Align, Edges, Length, Node, Role, Style};
use surface_app::View;
use weave_desktop::action;

use crate::look::{
    ON_SECONDARY_CONTAINER, ON_SURFACE, ON_SURFACE_VARIANT, PRIMARY, SECONDARY_CONTAINER,
    SURFACE_HIGH,
};
use crate::msg_queue::QueuedMsg;
use crate::view::{group, medium, mono, spacer, text, V};
use crate::{Rusterm, Session, Shared, Status, Ui};

/// Messages longer than this many characters show a 3-line preview with Expand/Collapse.
pub(crate) const LONG_MSG_CHARS: usize = 120;
/// Waiting threshold for showing the calm long-wait note (never amber).
pub(crate) const LONG_WAIT_SECS: u64 = 3 * 3600;
/// Characters shown when a long message is collapsed (roughly 3 lines in 320 px).
const COLLAPSED_CHARS: usize = 96;
/// Maximum lines shown when a message preview is collapsed.
const MAX_PREVIEW_LINES: usize = 3;
/// Height cap for the scrollable list when many messages are queued.
const LIST_MAX_HEIGHT: f32 = 280.;
const DELIVERY_HINT: &str = "Delivered in order after this turn ends.";

/// Quiet blue-grey count pill (`SECONDARY_CONTAINER` / `ON_SECONDARY_CONTAINER`).
/// Never uses amber (`WAITING`), which stays reserved for prompts waiting on the user.
pub(crate) fn count_pill(id: &str, count: usize) -> Option<V> {
    if count == 0 {
        return None;
    }
    let label = count.to_string();
    Some(
        V::new(
            Node::new(Role::Group, format!("{count} queued messages"))
                .id(id)
                .styled(
                    Style::row()
                        .height(Length::Px(18.))
                        .radius(9.)
                        .padding_edges(Edges {
                            left: 6.,
                            right: 6.,
                            top: 0.,
                            bottom: 0.,
                        })
                        .align(Align::Center)
                        .justify(Align::Center)
                        .background(SECONDARY_CONTAINER),
                ),
        )
        .children([medium(&label, 10.5, ON_SECONDARY_CONTAINER)]),
    )
}

/// Human-readable waiting time derived from `queued_at_ms` and wall clock.
pub(crate) fn wait_label(queued_at_ms: u64, now_ms: u64) -> (String, bool) {
    let secs = now_ms.saturating_sub(queued_at_ms) / 1000;
    let is_long = secs >= LONG_WAIT_SECS;
    let text = match secs {
        0..=59 => "now".to_owned(),
        60..=3599 => format!("{} min", secs / 60),
        _ => {
            let h = secs / 3600;
            let m = (secs % 3600) / 60;
            if m == 0 {
                format!("{h} h")
            } else {
                format!("{h} h {m} min")
            }
        }
    };
    (text, is_long)
}

/// Plain-language waiting reason for the queued messages section header.
pub(crate) fn waiting_reason(status: Status, has_retry_block: bool) -> &'static str {
    if has_retry_block {
        "Draft or prompt in input box — waiting to retry."
    } else {
        match status {
            Status::Running => "Agent is working.",
            Status::Waiting => "Waiting for your answer.",
            Status::Idle | Status::Done | Status::Failed => DELIVERY_HINT,
        }
    }
}

/// Strips control characters (preserving `\n`) and bidirectional/direction
/// override characters before displaying queued message text.
fn sanitize_preview(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    normalized
        .chars()
        .filter(|&c| {
            c == '\n'
                || (!c.is_control()
                    && !matches!(
                        c,
                        '\u{2028}'
                            | '\u{2029}'
                            | '\u{200e}'
                            | '\u{200f}'
                            | '\u{202a}'..='\u{202e}'
                            | '\u{2066}'..='\u{2069}'
                    ))
        })
        .collect()
}

/// Collapse helper for long messages (pure, character-safe for UTF-8/CJK).
/// Clamps collapsed previews to at most [`MAX_PREVIEW_LINES`] lines and
/// [`COLLAPSED_CHARS`] characters, removing control and direction characters.
pub(crate) fn preview_text(raw: &str, expanded: bool) -> (String, bool) {
    let clean = sanitize_preview(raw);
    let total_chars = clean.chars().count();
    let lines: Vec<&str> = clean.split('\n').collect();
    let is_long = lines.len() > MAX_PREVIEW_LINES || total_chars > LONG_MSG_CHARS;
    if !is_long || expanded {
        return (clean, is_long);
    }
    let line_clamped = if lines.len() > MAX_PREVIEW_LINES {
        lines[..MAX_PREVIEW_LINES].join("\n")
    } else {
        clean
    };
    let shortened: String = line_clamped.chars().take(COLLAPSED_CHARS).collect();
    (format!("{shortened}…"), true)
}

/// When the displayed waiting time on a queued message next changes (reuses
/// `inspector::next_change` cadence so no extra timer runs when idle/empty).
pub(crate) fn next_wait_tick(queued_at_ms: u64, now_wall_ms: u64, now_mono: Instant) -> Instant {
    let elapsed = Duration::from_millis(now_wall_ms.saturating_sub(queued_at_ms));
    let since = now_mono.checked_sub(elapsed).unwrap_or(now_mono);
    crate::inspector::next_change(since, now_mono)
}

/// Current wall-clock time in Unix milliseconds.
pub(crate) fn wall_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn card(index: usize, msg: &QueuedMsg, now_ms: u64, expanded: bool, (_, set_state): Shared) -> V {
    let (elapsed, is_long_wait) = wait_label(msg.queued_at_ms, now_ms);
    let wait_color = if is_long_wait {
        ON_SECONDARY_CONTAINER
    } else {
        ON_SURFACE_VARIANT
    };
    let order = format!("#{}", index + 1);
    let order_badge = V::new(
        Node::new(Role::Group, "")
            .id(format!("inspector-queue-order-{}", msg.id))
            .styled(
                Style::row()
                    .height(Length::Px(16.))
                    .radius(4.)
                    .padding_edges(Edges {
                        left: 5.,
                        right: 5.,
                        top: 0.,
                        bottom: 0.,
                    })
                    .align(Align::Center)
                    .background(SECONDARY_CONTAINER),
            ),
    )
    .children([mono(&order, 10., ON_SECONDARY_CONTAINER)]);

    let meta = group(
        "",
        Style::row().gap(6.).align(Align::Center),
        [
            order_badge,
            mono(&msg.from_label, 11., ON_SURFACE),
            spacer(),
            text(&elapsed, 11., wait_color),
        ],
    );

    let (shown_text, is_long_msg) = preview_text(&msg.raw_message, expanded);
    let mut body_parts = vec![meta, text(&shown_text, 12.5, ON_SURFACE)];
    if is_long_wait {
        body_parts.push(text(
            "Waiting for a long time (this turn has not ended).",
            11.,
            ON_SURFACE_VARIANT,
        ));
    }
    if is_long_msg {
        let toggle_label = if expanded { "Show less" } else { "Show more" };
        let msg_id = msg.id;
        let toggle = V::new(
            crate::look::focusable(
                Role::Button,
                toggle_label,
                Style::row()
                    .padding_edges(Edges {
                        left: 0.,
                        right: 0.,
                        top: 2.,
                        bottom: 2.,
                    })
                    .state_layer(PRIMARY),
            )
            .id(format!("inspector-queue-toggle-{msg_id}")),
        )
        .children([medium(toggle_label, 11.5, PRIMARY)])
        .cursor(surface_app::CursorStyle::Pointer)
        .on_press(action(move || {
            set_state.update(|app| {
                if !app.expanded_queued_msgs.remove(&msg_id) {
                    app.expanded_queued_msgs.insert(msg_id);
                }
            });
        }));
        body_parts.push(group("", Style::row(), [toggle, spacer()]));
    }

    V::new(
        Node::new(Role::Group, format!("Queued message {order}"))
            .id(format!("inspector-queue-item-{}", msg.id))
            .styled(
                Style::column()
                    .gap(6.)
                    .padding_edges(Edges {
                        left: 12.,
                        right: 12.,
                        top: 10.,
                        bottom: 10.,
                    })
                    .radius(12.)
                    .background(SURFACE_HIGH),
            ),
    )
    .children(body_parts)
}

/// The `Queued messages` section inside the Inspector `Overview` page.
/// Shows one quiet line when empty, and a scrollable list of cards when busy.
/// Contains no steer button or steer copy.
pub(crate) fn section(app: &Rusterm, session: &Session, state: Shared, _ui: &Ui) -> Option<V> {
    let messages = app.msg_queue.list_for_tab(&session.tab_id);
    let block = app.msg_queue.block_reason(&session.tab_id);
    if messages.is_empty() {
        let mut children = vec![
            medium("QUEUED MESSAGES", 11., ON_SURFACE_VARIANT),
            text("No queued messages.", 12., ON_SURFACE_VARIANT),
        ];
        if let Some(reason) = block {
            children.push(text(reason, 11.5, ON_SURFACE_VARIANT));
        }
        return Some(
            V::new(
                Node::new(Role::Group, "Queued messages")
                    .id("inspector-queue-empty")
                    .styled(Style::column().gap(4.)),
            )
            .children(children),
        );
    }

    let now_ms = wall_now_ms();
    let count = messages.len();
    let mut header_row = vec![medium("QUEUED MESSAGES", 11., ON_SURFACE_VARIANT), spacer()];
    if let Some(pill) = count_pill("inspector-queue-section-count", count) {
        header_row.push(pill);
    }
    let header = group("", Style::row().align(Align::Center), header_row);

    let reason = block.unwrap_or_else(|| waiting_reason(session.status, false));
    let sub = text(reason, 11.5, ON_SURFACE_VARIANT);
    let mut section_children = vec![header, sub];
    if reason != DELIVERY_HINT {
        section_children.push(text(DELIVERY_HINT, 11., ON_SURFACE_VARIANT));
    }

    let cards: Vec<V> = messages
        .iter()
        .enumerate()
        .map(|(idx, msg)| {
            let expanded = app.expanded_queued_msgs.contains(&msg.id);
            card(idx, msg, now_ms, expanded, state)
        })
        .collect();
    let list_inner = group("", Style::column().gap(8.), cards);
    let list = if count >= 4 {
        View::new(
            Node::new(Role::Group, "Queued messages list")
                .id("inspector-queue-scroll")
                .styled(
                    Style::column()
                        .height(Length::Px(LIST_MAX_HEIGHT))
                        .clip(true),
                ),
        )
        .children([list_inner])
        .on_scroll_input(|_| None)
        .vertical_touch_scroll()
    } else {
        list_inner
    };
    section_children.push(list);

    Some(
        V::new(
            Node::new(Role::Group, "Queued messages")
                .id("inspector-queue-section")
                .styled(Style::column().gap(8.)),
        )
        .children(section_children),
    )
}

#[cfg(test)]
#[path = "msg_queue_view_tests.rs"]
mod tests;
