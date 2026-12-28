//! The name of a tab, changed in the window (#471): `docs/pane-names.md`.
//!
//! One field at a time: in the tab strip, in the place of the name, or in Tab
//! settings. What is typed is kept here until it is taken.

use surface::{Align, Edges, Length, Node, Role, Style};
use surface_app::{Key, KeyPress, ModalDismissal, PointerButton, PointerInput, PointerPhase, View};
use surface_material::MaterialSymbol;
use weave_desktop::{action, Action};

use crate::look::{
    ON_SURFACE, ON_SURFACE_VARIANT, OUTLINE, PRIMARY, SURFACE_LOWEST, UI_FONT_FAMILY, WAITING,
};
use crate::view::{inline, mono, symbol, text, type_style, V};
use crate::{Rusterm, Session, Shared, Ui};

/// The field in the tab strip.
pub(crate) const FIELD: &str = "tab-name-field";
/// The field in Tab settings.
pub(crate) const SETTING: &str = "tab-settings-name";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NameEdit {
    tab_id: String,
    text: String,
    /// What the field held at the start. Text that is still that changes
    /// nothing, so a name that arrived meanwhile stays.
    before: String,
    /// The field of Tab settings, else that of the tab strip.
    settings: bool,
}

impl Rusterm {
    /// The edit, while the tab that it is for is the one in view.
    pub(crate) fn name_edit_in(&self, settings: bool) -> Option<&NameEdit> {
        let shown = self.current()?.current()?;
        let edit = self.name_edit.as_ref()?;
        (edit.settings == settings
            && edit.tab_id == shown.tab_id
            && (!settings || self.tab_settings_open))
            .then_some(edit)
    }

    /// Starts to edit the name of the shown tab. Returns what the field holds.
    pub(crate) fn begin_name_edit(&mut self, settings: bool) -> Option<String> {
        let tab = self.current()?.current()?;
        // A temporary TTY tab is private.
        if tab.is_temporary() {
            return None;
        }
        let shown = if settings {
            tab.session_name.clone().unwrap_or_default()
        } else {
            tab.display_name().to_owned()
        };
        self.name_edit = Some(NameEdit {
            tab_id: tab.tab_id().to_owned(),
            text: shown.clone(),
            before: shown.clone(),
            settings,
        });
        Some(shown)
    }

    fn type_name(&mut self, typed: &str) {
        if let Some(edit) = &mut self.name_edit {
            edit.text = crate::start_claude::clean(typed);
        }
    }

    /// Takes what the field holds as the name. A name that is not allowed is
    /// not taken.
    pub(crate) fn keep_name(&mut self) {
        let Some(mut edit) = self.name_edit.take() else {
            return;
        };
        if edit.text != edit.before {
            let name = edit.text.trim();
            if name.is_empty() {
                self.clear_name(&edit.tab_id);
            } else if let Ok(name) = crate::pane_name::checked(name) {
                self.rename_named(&edit.tab_id, &name);
            }
        }
        // The dialog stays open with its field.
        if edit.settings && self.tab_settings_open {
            edit.before.clone_from(&edit.text);
            self.name_edit = Some(edit);
        }
    }

    pub(crate) fn drop_name_edit(&mut self) {
        self.name_edit = None;
    }

    /// Ends an edit whose tab is not in view any more, so that it does not
    /// come back with the tab.
    pub(crate) fn end_lost_name_edit(&mut self) {
        let settings = self.name_edit.as_ref().map(|edit| edit.settings);
        if settings.is_some_and(|settings| self.name_edit_in(settings).is_none()) {
            self.name_edit = None;
        }
    }

    /// The workspaces hold another pane with the name that the field holds.
    fn name_is_taken(&self, edit: &NameEdit) -> bool {
        let name = edit.text.trim();
        let panes = self.workspaces.iter().flat_map(|w| &w.sessions);
        panes
            .filter(|pane| pane.tab_id() != edit.tab_id)
            .any(|pane| pane.session_name.as_deref() == Some(name))
    }
}

/// Ends the edit and gives the keyboard back to the terminal.
fn end(state: Shared, ui: &Ui, keep: bool) -> Action {
    let ui = ui.clone();
    action(move || {
        state.1.update(|rusterm| {
            if keep {
                rusterm.keep_name();
            } else {
                rusterm.drop_name_edit();
            }
        });
        if let Some(sessions) = &ui {
            sessions.focus(state.0.with(Rusterm::shown_live));
        }
    })
}

/// Starts to edit and gives the field the keys, with all of its text selected.
pub(crate) fn begin(state: Shared, ui: &Ui, settings: bool) {
    let mut shown = None;
    state
        .1
        .update(|rusterm| shown = rusterm.begin_name_edit(settings));
    if let (Some(sessions), Some(shown)) = (ui, shown) {
        let field = if settings { SETTING } else { FIELD };
        sessions.start_has_keyboard.set(false);
        sessions.focus_node(field);
        sessions.select_text(field, shown.len());
    }
}

/// The handler that starts the edit at a double click on the name of the
/// shown tab. A single click goes on to the tab.
pub(crate) fn on_double_click(name: V, state: Shared, ui: &Ui, index: usize) -> V {
    let ui = ui.clone();
    name.on_pointer_input(move |input: PointerInput| {
        let second = input.phase == PointerPhase::Down
            && input.button == Some(PointerButton::Primary)
            && input.click_count == 2;
        if !second {
            return None;
        }
        let ui = ui.clone();
        Some(action(move || {
            // The first click showed the tab, unless a scroll moved it.
            if state
                .0
                .with(|h| h.current().is_some_and(|w| w.selected == index))
            {
                begin(state, &ui, false);
            }
        }))
    })
}

/// The text field itself, in the looks of `node`.
fn input(state: Shared, id: &str, shown: &str, node: Node) -> V {
    View::new(node.id(id).shrink_to_fit_width().text(shown))
        .on_input(move |typed| crate::change(state.1, move |rusterm| rusterm.type_name(&typed)))
        .center_single_line_text()
}

/// The box of a field.
fn boxed(id: &str, style: Style, border: (f32, surface::Color), field: V) -> V {
    let style = style
        .padding_edges(sides(8.))
        .align(Align::Center)
        .background(SURFACE_LOWEST)
        .border(border.0, border.1)
        .clip(true);
    let node = Node::new(Role::Group, "").id(id).styled(style);
    View::new(node).children([field])
}

fn sides(width: f32) -> Edges {
    Edges {
        left: width,
        right: width,
        top: 0.,
        bottom: 0.,
    }
}

/// The field in the place of the name in the tab strip. A press outside of it
/// keeps the name, Escape keeps the old one.
pub(crate) fn strip_field(edit: &NameEdit, window: f32, state: Shared, ui: &Ui) -> V {
    let keep = end(state, ui, true);
    let key_ui = ui.clone();
    let style = type_style(12.5, ON_SURFACE, UI_FONT_FAMILY)
        .height(Length::Px(22.))
        .grow(1.);
    let node = crate::look::focusable(Role::TextInput, "Tab name", style);
    let field = input(state, FIELD, &edit.text, node).on_key(move |press: &KeyPress| {
        (press.key == Key::Enter && press.modifiers.is_empty()).then(|| end(state, &key_ui, true))
    });
    // A narrow window has no room for all of it beside the icons of the tab.
    let width = if window < 800. { 120. } else { 168. };
    // A modal needs an id. A press outside of it keeps the name.
    let style = Style::row()
        .width(Length::Px(width))
        .height(Length::Px(26.))
        .radius(8.);
    boxed("tab-name-edit", style, (2., PRIMARY), field)
        .modal_overlay(keep)
        .modal_dismissal(ModalDismissal::EscapeOrOutside)
        .modal_escape_with(end(state, ui, false))
        .modal_initial_focus(FIELD)
}

/// The part **Name** of Tab settings.
pub(crate) fn settings_part(app: &Rusterm, session: &Session, state: Shared) -> Vec<V> {
    let Some(edit) = app.name_edit_in(true) else {
        return Vec::new();
    };
    let taken = app.name_is_taken(edit);
    let name = edit.text.trim();
    let refused = !name.is_empty() && crate::pane_name::checked(name).is_err();
    // The accent color is that of a focus ring, which a press does not show.
    let border = if taken || refused { WAITING } else { OUTLINE };
    let style = type_style(13., ON_SURFACE, UI_FONT_FAMILY)
        .height(Length::Px(22.))
        .grow(1.);
    let node = crate::look::focusable(Role::TextInput, "Tab name", style);
    let field = input(state, SETTING, &edit.text, node)
        .text_input_placeholder(session.name(), ON_SURFACE_VARIANT)
        .on_key(move |press: &KeyPress| {
            (press.key == Key::Enter && press.modifiers.is_empty())
                .then(|| crate::change(state.1, Rusterm::keep_name))
        });
    let style = Style::row().height(Length::Px(36.)).radius(12.);
    let field = boxed("tab-settings-name-box", style, (1., border), field);
    let warning = |words: &str| {
        inline(
            6.,
            [
                symbol(
                    "tab-settings-name-warning",
                    MaterialSymbol::Warning,
                    WAITING,
                ),
                text(words, 12., WAITING),
            ],
        )
    };
    let note = if refused {
        warning("A tab cannot have this name.")
    } else if taken {
        warning("Another tab has this name. Messages by name will ask which one.")
    } else if name.is_empty() {
        text("Empty: the folder name.", 12., ON_SURFACE_VARIANT)
    } else {
        text(
            concat!(
                "Shown in ",
                crate::names::app!(),
                " and used by messages between tabs. Empty: the folder name."
            ),
            12.,
            ON_SURFACE_VARIANT,
        )
    };
    vec![mono("NAME", 11., ON_SURFACE_VARIANT), field, note]
}
