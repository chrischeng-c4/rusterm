//! "Go to tab" (`⌘P`) search modal across all workspaces.

use surface::{Align, Color, Insets, Length, Node, Role, Style};
use surface_app::{CursorStyle, DisplayContrast, Key, ModalDismissal, Modifiers, View};
use surface_material::{
    MaterialSymbol, OutlinedTextFieldOptions, TextFieldAdornments, TextFieldAppearance,
};
use weave_desktop::action;

use crate::dialog::theme;
use crate::look::{
    DIALOG, ON_SECONDARY_CONTAINER, ON_SURFACE, ON_SURFACE_VARIANT, OUTLINE, PRIMARY,
    SECONDARY_CONTAINER, SURFACE_HIGH,
};
use crate::view::{
    gap, group, icon, inline, medium, mono, name_ink, pad, spacer, spoken, state_of, symbol,
    tab_of, text, V,
};
use crate::{Rusterm, Session, Shared, Ui, Workspace};

const ROW_HEIGHT: f32 = 52.;
const ROWS_IN_SIGHT: usize = 6;
const PANEL_WIDTH: f32 = 560.;

/// State of the "Go to tab" modal while it is open.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Picker {
    pub query: String,
    pub chosen: usize,
}

/// One tab matching the current query.
pub(crate) struct Match<'a> {
    pub workspace_index: usize,
    pub session_index: usize,
    pub workspace: &'a Workspace,
    pub session: &'a Session,
    /// Byte range inside `session.display_name()` that matched the query, if any.
    pub name_match: Option<(usize, usize)>,
}

impl Picker {
    pub fn set_query(&mut self, query: String) {
        self.query = query;
        self.chosen = 0;
    }

    pub fn step(&mut self, count: usize, forward: bool) {
        if count == 0 {
            self.chosen = 0;
            return;
        }
        let current = self.chosen.min(count - 1);
        self.chosen = if forward {
            (current + 1) % count
        } else {
            (current + count - 1) % count
        };
    }

    pub fn selected_index(&self, count: usize) -> Option<usize> {
        (count > 0).then(|| self.chosen.min(count - 1))
    }

    /// Matching tabs across all workspaces.
    ///
    /// Order:
    /// 1. Start-of-display-name matches (`session_name` or folder basename)
    /// 2. Other display-name or folder-basename matches
    /// 3. Workspace-name matches
    /// 4. Branch or folder path matches
    ///
    /// Within each tier, original `(workspace, tab)` order is preserved so
    /// live status changes never jump the list.
    pub fn matches<'a>(&self, workspaces: &'a [Workspace]) -> Vec<Match<'a>> {
        let needle = self.query.trim().to_lowercase();
        let mut ranked: Vec<(u8, Match<'a>)> = Vec::new();
        for (workspace_index, workspace) in workspaces.iter().enumerate() {
            let ws_lower = if needle.is_empty() {
                String::new()
            } else {
                workspace.name.to_lowercase()
            };
            for (session_index, session) in workspace.sessions.iter().enumerate() {
                if needle.is_empty() {
                    ranked.push((
                        0,
                        Match {
                            workspace_index,
                            session_index,
                            workspace,
                            session,
                            name_match: None,
                        },
                    ));
                    continue;
                }
                let display = session.display_name();
                if let Some(span) = find_case_insensitive(display, &needle) {
                    let rank = if span.0 == 0 { 0 } else { 1 };
                    ranked.push((
                        rank,
                        Match {
                            workspace_index,
                            session_index,
                            workspace,
                            session,
                            name_match: Some(span),
                        },
                    ));
                } else if session.session_name.is_some()
                    && find_case_insensitive(session.name(), &needle).is_some()
                {
                    ranked.push((
                        1,
                        Match {
                            workspace_index,
                            session_index,
                            workspace,
                            session,
                            name_match: None,
                        },
                    ));
                } else if ws_lower.contains(&needle) {
                    ranked.push((
                        2,
                        Match {
                            workspace_index,
                            session_index,
                            workspace,
                            session,
                            name_match: None,
                        },
                    ));
                } else if session
                    .branch
                    .as_deref()
                    .is_some_and(|b| b.to_lowercase().contains(&needle))
                    || session.folder.to_lowercase().contains(&needle)
                {
                    ranked.push((
                        3,
                        Match {
                            workspace_index,
                            session_index,
                            workspace,
                            session,
                            name_match: None,
                        },
                    ));
                }
            }
        }
        ranked.sort_by_key(|(rank, _)| *rank);
        ranked.into_iter().map(|(_, m)| m).collect()
    }
}

/// Finds `needle_lower` (already lowercased) in `haystack` case-insensitively,
/// returning a valid UTF-8 byte range `(start, end)` in `haystack`.
fn find_case_insensitive(haystack: &str, needle_lower: &str) -> Option<(usize, usize)> {
    if needle_lower.is_empty() {
        return None;
    }
    let mut lower = String::with_capacity(haystack.len());
    let mut starts = Vec::with_capacity(haystack.len());
    let mut ends = Vec::with_capacity(haystack.len());
    for (byte_idx, ch) in haystack.char_indices() {
        let end_idx = byte_idx + ch.len_utf8();
        for lc in ch.to_lowercase() {
            let mut buf = [0u8; 4];
            let s = lc.encode_utf8(&mut buf);
            lower.push_str(s);
            for _ in 0..s.len() {
                starts.push(byte_idx);
                ends.push(end_idx);
            }
        }
    }
    let pos = lower.find(needle_lower)?;
    let last = pos + needle_lower.len() - 1;
    Some((*starts.get(pos)?, *ends.get(last)?))
}

/// Renders the "Go to tab" modal when open.
pub(crate) fn view(app: &Rusterm, state: Shared, ui: &Ui) -> Option<V> {
    let picker = app.picker.as_ref()?;
    let matches = picker.matches(&app.workspaces);
    let chosen = picker.selected_index(matches.len());

    let close = {
        let ui = ui.clone();
        move || {
            let ui = ui.clone();
            action(move || crate::close_picker(state, &ui))
        }
    };
    let confirm = {
        let ui = ui.clone();
        move || {
            let ui = ui.clone();
            action(move || crate::confirm_picker(state, &ui))
        }
    };

    let key_ui = ui.clone();
    let input_opts = OutlinedTextFieldOptions::new("go-to-tab-input", "Go to tab", &picker.query);
    let font = crate::dialog::ui_font();
    let search_field = theme()
        .text_fields_for(DisplayContrast::Normal)
        .with_value_font(&font)
        .with_key_handler(move |press| {
            let cmd = Modifiers {
                meta: true,
                ..Modifiers::default()
            };
            if press.modifiers == cmd
                && matches!(&press.key, Key::Character(c) if c.eq_ignore_ascii_case("p"))
            {
                let ui = key_ui.clone();
                return Some(action(move || crate::close_picker(state, &ui)));
            }
            if !press.modifiers.is_empty() {
                return None;
            }
            match press.key {
                Key::Escape => {
                    let ui = key_ui.clone();
                    Some(action(move || crate::close_picker(state, &ui)))
                }
                Key::ArrowDown => {
                    let ui = key_ui.clone();
                    Some(action(move || crate::step_picker(state, &ui, true)))
                }
                Key::ArrowUp => {
                    let ui = key_ui.clone();
                    Some(action(move || crate::step_picker(state, &ui, false)))
                }
                _ => None,
            }
        })
        .single_line(
            TextFieldAppearance::Outlined,
            input_opts,
            TextFieldAdornments::default(),
            None,
            move |value| {
                action(move || {
                    state.1.update(|rusterm| {
                        if let Some(p) = &mut rusterm.picker {
                            p.set_query(value.clone());
                        }
                    });
                })
            },
            move || Some(confirm()),
        )?;

    let list_view = if matches.is_empty() {
        let empty_node = Node::new(Role::Group, "No matching tabs")
            .id("go-to-tab-empty")
            .styled(
                Style::row()
                    .height(Length::Px(56.))
                    .align(Align::Center)
                    .justify(Align::Center)
                    .radius(12.)
                    .background(SURFACE_HIGH),
            );
        View::new(empty_node).children([text("No matching tabs", 13., ON_SURFACE_VARIANT)])
    } else {
        let height = matches.len().min(ROWS_IN_SIGHT) as f32 * ROW_HEIGHT;
        let rows = matches
            .iter()
            .enumerate()
            .map(|(index, m)| row_view(index, m, chosen == Some(index), state, ui));
        let list_style = Style::column()
            .height(Length::Px(height))
            .radius(12.)
            .clip(true)
            .background(SURFACE_HIGH);
        View::new(
            Node::new(Role::Group, "Matching tabs")
                .id("go-to-tab-list")
                .styled(list_style),
        )
        .children([group("", Style::column(), rows)])
        .vertical_touch_scroll()
        .accessibility_scroll_pages()
    };

    let hint = View::new(
        Node::new(Role::Group, "↑↓ choose · Enter open · Esc close")
            .id("go-to-tab-hint")
            .styled(Style::row().height(Length::Px(18.)).align(Align::Center)),
    )
    .children([mono(
        "↑↓ choose · Enter open · Esc close",
        11.,
        ON_SURFACE_VARIANT,
    )]);

    let width = PANEL_WIDTH.min((app.window.0 - 32.).max(320.));
    let left = ((app.window.0 - width) / 2.).max(16.);
    let top = 72.;
    let panel_style = Style::column()
        .width(Length::Px(width))
        .padding(16.)
        .gap(12.)
        .radius(20.)
        .background(DIALOG)
        .foreground(ON_SURFACE)
        .absolute(Insets {
            left: Length::Px(left),
            top: Length::Px(top),
            right: Length::Auto,
            bottom: Length::Auto,
        });

    let header = inline(
        8.,
        [
            symbol("go-to-tab-search-icon", MaterialSymbol::Search, PRIMARY),
            medium("Go to tab", 14., ON_SURFACE),
            spacer(),
            mono("⌘P", 11., ON_SURFACE_VARIANT),
        ],
    );

    let panel = View::new(
        Node::new(Role::Dialog, "Go to tab")
            .id("go-to-tab-dialog")
            .styled(panel_style),
    )
    .children([header, search_field, list_view, hint]);

    let backdrop = Node::new(Role::Group, "").id("go-to-tab-backdrop").styled(
        Style::default()
            .background(Color(0, 0, 0, 128))
            .absolute(Insets::all(0.)),
    );

    Some(
        panel
            .modal_with_backdrop(backdrop, close())
            .modal_dismissal(ModalDismissal::Escape)
            .modal_initial_focus("go-to-tab-input"),
    )
}

fn row_view(index: usize, m: &Match<'_>, selected: bool, state: Shared, ui: &Ui) -> V {
    let (art, status_color, _) = state_of(m.session, tab_of(m.session, ui).as_ref());
    let ink = if selected {
        ON_SECONDARY_CONTAINER
    } else {
        name_ink(m.session, ON_SURFACE)
    };
    let sub_ink = if selected {
        ON_SECONDARY_CONTAINER
    } else {
        ON_SURFACE_VARIANT
    };

    let name = m.session.display_name();
    let name_view = match m.name_match {
        Some((start, end)) if start < end && end <= name.len() => {
            let mut parts = Vec::new();
            if start > 0 {
                parts.push(medium(&name[..start], 13., ink));
            }
            let matched_style = Style::default()
                .font_family(surface::FontFamily::Named(
                    crate::look::UI_FONT_FAMILY.to_owned(),
                ))
                .font_size(13.)
                .line_height(18.)
                .font_weight(600)
                .foreground(PRIMARY);
            parts.push(View::new(
                Node::new(Role::Text, &name[start..end])
                    .id(format!("go-to-tab-match-{index}"))
                    .text(&name[start..end])
                    .styled(matched_style),
            ));
            if end < name.len() {
                parts.push(medium(&name[end..], 13., ink));
            }
            inline(0., parts)
        }
        _ => medium(name, 13., ink),
    };

    let top_line = inline(
        8.,
        [
            name_view,
            text(&m.workspace.name, 12., sub_ink),
            spacer(),
            mono(m.session.program.label(), 11., OUTLINE),
        ],
    );
    let bottom_line = match &m.session.branch {
        Some(branch) => inline(
            8.,
            [
                mono(&m.session.folder, 11., sub_ink),
                text(branch, 11., OUTLINE),
            ],
        ),
        None => mono(&m.session.folder, 11., sub_ink),
    };
    let body = group(
        "",
        Style::column().grow(1.).clip(true),
        [top_line, gap(2.), bottom_line],
    );

    let mut style = Style::row()
        .height(Length::Px(ROW_HEIGHT))
        .radius(8.)
        .gap(10.)
        .align(Align::Center)
        .state_layer(ON_SURFACE);
    if selected {
        style = style.background(SECONDARY_CONTAINER);
    }

    let ws_idx = m.workspace_index;
    let sess_idx = m.session_index;
    let click_ui = ui.clone();
    let node = crate::look::focusable(Role::Button, spoken(m.session, name.to_owned()), style)
        .id(format!("go-to-tab-row-{index}"))
        .tab_index(-1);
    View::new(node)
        .children([
            pad(8.),
            icon(&format!("go-to-tab-status-{index}"), art, status_color),
            body,
            pad(8.),
        ])
        .cursor(CursorStyle::Pointer)
        .on_press(action(move || {
            crate::select_picker_match(state, &click_ui, ws_idx, sess_idx)
        }))
}
