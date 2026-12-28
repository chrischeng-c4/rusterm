//! The name of a tab, changed in the window (#471): `docs/pane-names.md`.
//!
//! One field at a time: in the tab strip, in the place of the name, or in Tab
//! settings. What is typed is kept here until it is taken.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use surface::{Align, Edges, Length, Node, Role, Style};
use surface_app::{Key, KeyPress, PointerButton, PointerInput, PointerPhase, View};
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

/// What the first press of a click was on. The second press of a double click
/// belongs to it, wherever the strip stands by then.
#[derive(Default)]
pub(crate) struct Presses {
    first: RefCell<First>,
    /// Said by an x, the field or a tab to the handlers around it, which get
    /// the same press after it.
    on_x: Cell<bool>,
    on_field: Cell<bool>,
    in_tab: Cell<bool>,
}

#[derive(Clone, Default)]
enum First {
    #[default]
    Elsewhere,
    Tab(String),
    Close,
}

impl Rusterm {
    /// The tab that Tab settings was opened for, which stays when another is
    /// shown meanwhile.
    pub(crate) fn settings_tab(&self) -> Option<(usize, usize)> {
        let tab_id = self.tab_settings_for.as_deref();
        let found = self.workspaces.iter().enumerate().find_map(|(w, ws)| {
            let t = ws
                .sessions
                .iter()
                .position(|pane| Some(pane.tab_id()) == tab_id)?;
            Some((w, t))
        });
        match tab_id {
            Some(_) => found,
            None => Some((self.selected, self.current()?.selected)),
        }
    }

    /// The edit, while the tab that it is for is the one in view.
    pub(crate) fn name_edit_in(&self, settings: bool) -> Option<&NameEdit> {
        let edit = self.name_edit.as_ref()?;
        let shown = if settings {
            let (w, t) = self.settings_tab().filter(|_| self.tab_settings_open)?;
            self.workspaces.get(w)?.sessions.get(t)?
        } else {
            self.current()?.current()?
        };
        (edit.settings == settings && edit.tab_id == shown.tab_id).then_some(edit)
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
        // The field makes the tab wider: the strip scrolls to all of it.
        self.moves += 1;
        Some(shown)
    }

    fn type_name(&mut self, typed: &str) {
        if let Some(edit) = &mut self.name_edit {
            typed.clone_into(&mut edit.text);
        }
    }

    /// Takes what the field holds as the name. A name that is not allowed is
    /// not taken, and the field of the strip stays open with it.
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
        // The dialog stays open with its field, and the strip with a name
        // that is not allowed.
        let name = edit.text.trim();
        let refused = !name.is_empty() && crate::pane_name::checked(name).is_err();
        if edit.settings && self.tab_settings_open {
            edit.before.clone_from(&edit.text);
            self.name_edit = Some(edit);
        } else if !edit.settings && refused && edit.text != edit.before {
            self.name_edit = Some(edit);
        }
    }

    /// Ends the edit of the strip when something else is pressed or shown.
    pub(crate) fn leave_name_edit(&mut self) {
        if self.name_edit.as_ref().is_some_and(|edit| !edit.settings) {
            self.keep_name();
            self.name_edit = None;
        }
    }

    pub(crate) fn drop_name_edit(&mut self) {
        self.name_edit = None;
    }

    /// Ends an edit whose tab is not in view any more, so that it does not
    /// come back with the tab. What the strip held is kept.
    pub(crate) fn end_lost_name_edit(&mut self) {
        let settings = self.name_edit.as_ref().map(|edit| edit.settings);
        if settings.is_some_and(|settings| self.name_edit_in(settings).is_none()) {
            self.leave_name_edit();
            self.name_edit = None;
        }
        // The tab of the dialog was closed.
        if self.tab_settings_open && self.settings_tab().is_none() {
            self.tab_settings_open = false;
        }
    }

    /// The workspaces hold another pane with the name that the field holds.
    fn name_is_taken(&self, edit: &NameEdit) -> bool {
        let name = edit.text.trim();
        let panes = self.workspaces.iter().flat_map(|w| &w.sessions);
        panes
            .filter(|pane| pane.tab_id() != edit.tab_id)
            // A tab without a name answers to that of its folder.
            .any(|pane| !name.is_empty() && pane.display_name() == name)
    }
}

/// Ends the edit and gives the keyboard back to the terminal. A name that is
/// not allowed leaves the field of the strip as it is.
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
        let open = state
            .0
            .with(|rusterm| rusterm.name_edit_in(false).is_some());
        if let Some(sessions) = ui.as_ref().filter(|_| !open) {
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
        // The caret is at the start, so that a long name shows from there.
        sessions.select_text(field, shown.len());
    }
}

fn primary_down(input: &PointerInput) -> bool {
    input.phase == PointerPhase::Down && input.button == Some(PointerButton::Primary)
}

/// Tells the handler of the tab that the press is on its x.
pub(crate) fn on_close_press(close: V, presses: &Rc<Presses>) -> V {
    let presses = Rc::clone(presses);
    close.on_pointer_input(move |input: PointerInput| {
        if primary_down(&input) {
            presses.on_x.set(true);
        }
        None
    })
}

/// Shows the tab `tab_id` and edits its name in the strip.
fn edit_tab(state: Shared, ui: &Ui, tab_id: &str) -> Action {
    let (ui, tab_id) = (ui.clone(), tab_id.to_owned());
    action(move || {
        if let Some(index) = place_of(state, &tab_id) {
            crate::select(state.1, &ui, move |rusterm| rusterm.select_session(index))();
            begin(state, &ui, false);
        }
    })
}

/// Where the tab is in the shown workspace.
fn place_of(state: Shared, tab_id: &str) -> Option<usize> {
    state.0.with(|rusterm| {
        let ws = rusterm.current()?;
        ws.sessions.iter().position(|pane| pane.tab_id() == tab_id)
    })
}

/// The presses on a tab. A first press is noted and goes on to the tab or its
/// x. A second one opens the name of the tab that the first was on, and never
/// closes one. While a name is edited, one press keeps it and does its work.
pub(crate) fn on_tab_press(
    tab: V,
    presses: &Rc<Presses>,
    state: Shared,
    ui: &Ui,
    tab_id: &str,
) -> V {
    let (presses, ui, tab_id) = (Rc::clone(presses), ui.clone(), tab_id.to_owned());
    tab.on_pointer_input(move |input: PointerInput| {
        if !primary_down(&input) {
            return None;
        }
        let on_x = presses.on_x.take();
        presses.in_tab.set(true);
        if presses.on_field.take() {
            *presses.first.borrow_mut() = First::Elsewhere;
            return None;
        }
        let edited = state.0.with(|rusterm| {
            let edit = rusterm.name_edit_in(false);
            edit.map(|edit| edit.tab_id.clone())
        });
        if input.click_count >= 2 {
            let first = presses.first.borrow().clone();
            return match first {
                First::Tab(first) if input.click_count == 2 && edited.as_ref() != Some(&first) => {
                    Some(edit_tab(state, &ui, &first))
                }
                First::Tab(_) => Some(action(|| {})),
                First::Close if on_x => Some(action(|| {})),
                _ => None,
            };
        }
        *presses.first.borrow_mut() = if on_x {
            First::Close
        } else {
            First::Tab(tab_id.clone())
        };
        edited.as_ref()?;
        // The strip moves when the field goes, so the release would miss.
        let (ui, tab_id) = (ui.clone(), tab_id.clone());
        Some(action(move || {
            state.1.update(Rusterm::leave_name_edit);
            let Some(index) = place_of(state, &tab_id) else {
                return;
            };
            if on_x {
                crate::close_tab(state, &ui, Some(index))();
            } else {
                crate::select(state.1, &ui, move |rusterm| rusterm.select_session(index))();
                if let Some(sessions) = &ui {
                    sessions.focus(state.0.with(Rusterm::shown_live));
                }
            }
        }))
    })
}

/// The presses that no tab took: in the strip, where the second press of a
/// double click can be beside its tab, and in the rest of the window.
pub(crate) fn on_window_press(view: V, presses: &Rc<Presses>, state: Shared, ui: &Ui) -> V {
    let (presses, ui) = (Rc::clone(presses), ui.clone());
    view.on_pointer_input(move |input: PointerInput| {
        if !primary_down(&input) {
            return None;
        }
        let in_tab = presses.in_tab.take();
        presses.on_x.set(false);
        if presses.on_field.take() || in_tab {
            return None;
        }
        if input.click_count >= 2 {
            let first = presses.first.borrow().clone();
            return match first {
                First::Tab(first) if input.click_count == 2 => Some(edit_tab(state, &ui, &first)),
                _ => None,
            };
        }
        *presses.first.borrow_mut() = First::Elsewhere;
        // Nothing moves where this press is, so it goes on to do its work.
        if state
            .0
            .with(|rusterm| rusterm.name_edit_in(false).is_some())
        {
            state.1.update(Rusterm::leave_name_edit);
        }
        None
    })
}

/// The place of the caret that Command and an arrow ask for, or `None` for
/// another key.
fn caret_for(press: &KeyPress, len: usize) -> Option<(usize, usize)> {
    if !press.modifiers.meta {
        return None;
    }
    let (at, other) = match press.key {
        Key::ArrowLeft | Key::ArrowUp => (0, len),
        Key::ArrowRight | Key::ArrowDown => (len, 0),
        _ => return None,
    };
    let anchor = if press.modifiers.shift { other } else { at };
    Some((anchor, at))
}

/// Command and an arrow move in the field: the shortcuts of the app would
/// show another tab and lose what is typed.
fn move_caret(press: &KeyPress, field: &'static str, len: usize, ui: &Ui) -> Option<Action> {
    let (anchor, at) = caret_for(press, len)?;
    let ui = ui.clone();
    Some(action(move || {
        if let Some(sessions) = &ui {
            sessions.set_selection(field, anchor, at);
        }
    }))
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
pub(crate) fn strip_field(
    edit: &NameEdit,
    window: f32,
    presses: &Rc<Presses>,
    state: Shared,
    ui: &Ui,
) -> V {
    let key_ui = ui.clone();
    let len = edit.text.len();
    let style = type_style(12.5, ON_SURFACE, UI_FONT_FAMILY)
        .height(Length::Px(22.))
        .grow(1.);
    let node = crate::look::focusable(Role::TextInput, "Tab name", style);
    let field = input(state, FIELD, &edit.text, node).on_key(move |press: &KeyPress| {
        let done = matches!(press.key, Key::Enter | Key::Tab) && press.modifiers.is_empty();
        move_caret(press, FIELD, len, &key_ui).or_else(|| done.then(|| end(state, &key_ui, true)))
    });
    // A narrow window has no room for all of it beside the icons of the tab.
    let width = if window < 800. { 120. } else { 168. };
    let style = Style::row()
        .width(Length::Px(width))
        .height(Length::Px(26.))
        .radius(8.);
    let name = edit.text.trim();
    let refused = !name.is_empty() && crate::pane_name::checked(name).is_err();
    let border = if refused { WAITING } else { PRIMARY };
    let presses = Rc::clone(presses);
    boxed("tab-name-edit", style, (2., border), field)
        .on_pointer_input(move |input: PointerInput| {
            if primary_down(&input) {
                presses.on_field.set(true);
            }
            None
        })
        .on_cancel_within(end(state, ui, false))
}

/// The part **Name** of Tab settings.
pub(crate) fn settings_part(app: &Rusterm, session: &Session, state: Shared, ui: &Ui) -> Vec<V> {
    let Some(edit) = app.name_edit_in(true) else {
        return Vec::new();
    };
    let taken = app.name_is_taken(edit);
    let name = edit.text.trim();
    let refused = (!name.is_empty())
        .then(|| crate::pane_name::checked(name).err())
        .flatten();
    // The accent color is that of a focus ring, which a press does not show.
    let border = if taken || refused.is_some() {
        WAITING
    } else {
        OUTLINE
    };
    let style = type_style(13., ON_SURFACE, UI_FONT_FAMILY)
        .height(Length::Px(22.))
        .grow(1.);
    let node = crate::look::focusable(Role::TextInput, "Tab name", style);
    let (key_ui, len) = (ui.clone(), edit.text.len());
    let field = input(state, SETTING, &edit.text, node)
        .text_input_placeholder(session.name(), ON_SURFACE_VARIANT)
        .on_key(move |press: &KeyPress| {
            let done = press.key == Key::Enter && press.modifiers.is_empty();
            move_caret(press, SETTING, len, &key_ui)
                .or_else(|| done.then(|| crate::change(state.1, Rusterm::keep_name)))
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
    let note = if let Some(why) = refused {
        // The reason, without the name, which the field shows.
        let why = why.rsplit_once(": ").map_or(why.as_str(), |(_, why)| why);
        warning(&format!("A tab cannot have this name: {why}"))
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
