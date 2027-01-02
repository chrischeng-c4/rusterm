//! The "New workspace" dialog: Surface's basic dialog and outlined text
//! fields in the colors of rusterm.

use crate::names::{APP, CLI, DAEMON};
use std::rc::Rc;
use std::sync::OnceLock;

use surface::{Align, Color, Insets, Length, Node, Role, Style};
use surface_app::{CursorStyle, DisplayContrast, Key, KeyPress, ModalDismissal, View};
use surface_material::shape::LayoutDirection;
use surface_material::{
    BaselineClearableSegmentedButtonOptions, BaselineSegmentedItem, BaselineSegmentedStyle,
    BasicDialogConfirmOptions, BasicDialogConfirmStyle, BasicDialogContent, BasicDialogOptions,
    ButtonAppearance, ButtonIcon, ButtonOptions, ButtonShape, ButtonSize, MaterialSymbol,
    OutlinedTextFieldOptions, TextFieldAdornments, TextFieldAppearance, Theme,
};
use weave_desktop::action;
use weave_surface::desktop::{Density, DesktopTheme, SegmentedChoice, SegmentedControl};

use crate::look::{
    DIALOG, DONE, ERROR, ERROR_CONTAINER, ON_SECONDARY_CONTAINER, ON_SURFACE, ON_SURFACE_VARIANT,
    OUTLINE, PRIMARY, PRIMARY_CONTAINER, SECONDARY_CONTAINER, SURFACE_HIGH, SURFACE_LOWEST,
    WAITING, WARNING_CONTAINER,
};
use crate::new_workspace::{Form, FOLDER_FIELD};
use crate::store::FeatureFlag;
use crate::view::{gap, group, inline, medium, mono, pad, spacer, symbol, text, V};
use crate::{quick_tabs, QuickTabPicker, Rusterm, Shared, Ui, Workspace};

const ROW_HEIGHT: f32 = 36.;
/// The rows in sight; the list scrolls to the others.
const ROWS_IN_SIGHT: usize = 5;

/// Rusterm's shared Material 3 desktop theme (`Density::Compact`,
/// `TargetMode::Auto`, `MotionScheme::Expressive`) with Rusterm's dark palette.
pub(crate) fn desktop_theme() -> &'static DesktopTheme {
    static THEME: OnceLock<DesktopTheme> = OnceLock::new();
    THEME.get_or_init(|| {
        DesktopTheme::dark(Density::Compact).with_colors(|colors| {
            colors.primary = PRIMARY;
            colors.on_primary = SURFACE_LOWEST;
            colors.primary_container = PRIMARY_CONTAINER;
            colors.on_primary_container = ON_SECONDARY_CONTAINER;
            colors.secondary = PRIMARY;
            colors.secondary_container = SECONDARY_CONTAINER;
            colors.on_secondary_container = ON_SECONDARY_CONTAINER;
            colors.tertiary = WAITING;
            colors.tertiary_container = WARNING_CONTAINER;
            colors.on_tertiary_container = WAITING;
            colors.surface = DIALOG;
            colors.surface_container = SURFACE_HIGH;
            colors.surface_container_high = DIALOG;
            colors.on_surface = ON_SURFACE;
            colors.on_surface_variant = ON_SURFACE_VARIANT;
            colors.outline = OUTLINE;
            colors.outline_variant = OUTLINE;
            colors.error = ERROR;
            colors.error_container = ERROR_CONTAINER;
            colors.on_error_container = ERROR;
        })
    })
}

/// Surface's dark theme with the colors and Compact desktop defaults of rusterm.
pub(crate) fn theme() -> &'static Theme {
    desktop_theme().theme()
}

/// Theme variant where the outlined field error outline uses Rusterm's amber
/// (`WAITING`) token for refused workspace names (`#561`).
fn name_warning_theme() -> &'static Theme {
    static THEME: OnceLock<DesktopTheme> = OnceLock::new();
    THEME
        .get_or_init(|| {
            DesktopTheme::dark(Density::Compact).with_colors(|colors| {
                colors.primary = WAITING;
                colors.on_primary = SURFACE_LOWEST;
                colors.primary_container = WARNING_CONTAINER;
                colors.on_primary_container = WAITING;
                colors.secondary = WAITING;
                colors.secondary_container = WARNING_CONTAINER;
                colors.on_secondary_container = WAITING;
                colors.tertiary = WAITING;
                colors.tertiary_container = WARNING_CONTAINER;
                colors.on_tertiary_container = WAITING;
                colors.surface = DIALOG;
                colors.surface_container = SURFACE_HIGH;
                colors.surface_container_high = DIALOG;
                colors.on_surface = ON_SURFACE;
                colors.on_surface_variant = ON_SURFACE_VARIANT;
                colors.outline = OUTLINE;
                colors.outline_variant = OUTLINE;
                colors.error = WAITING;
                colors.error_container = WARNING_CONTAINER;
                colors.on_error_container = WAITING;
            })
        })
        .theme()
}

/// Where a new worktree of the main checkout `repo` goes, from the folder that
/// holds it. It is drawn, so it does not read the disk.
pub(crate) fn worktree_preview(
    repo: &std::path::Path,
    layout: crate::discover::WorktreeLayout,
) -> Option<String> {
    let path = crate::discover::worktree_place(repo, "name", layout)?;
    let above = repo.parent()?.parent()?;
    let shown = path.strip_prefix(above).ok()?.parent()?;
    Some(format!("{}/<name>", shown.display()))
}

/// The "New workspace" or "Workspace settings" dialog, to be mounted beside the
/// window. `None` only for a window that has no size.
pub(crate) fn workspace_dialog(
    form: &Form,
    window: (f32, f32),
    state: Shared,
    ui: &Ui,
) -> Option<V> {
    let theme = theme();
    let close = || {
        let ui = ui.clone();
        action(move || crate::close_workspace_dialog(state, &ui))
    };
    let submit = {
        let ui = ui.clone();
        move || {
            let ui = ui.clone();
            action(move || crate::submit_workspace(state, &ui))
        }
    };

    let mut folder_opts =
        OutlinedTextFieldOptions::new(form.folder_field(), "Folder", &form.folder);
    folder_opts.error = form.error;
    let keyed_ui = ui.clone();
    let typed_ui = ui.clone();
    let enter = submit.clone();
    let folder = theme
        .text_fields_for(DisplayContrast::Normal)
        .caret_at_end_on_value_change()
        .with_key_handler(move |press: &KeyPress| {
            if !press.modifiers.is_empty() {
                return None;
            }
            match press.key {
                Key::ArrowDown | Key::ArrowUp => {
                    let has_rows = state.0.with(|rusterm| {
                        rusterm
                            .form
                            .as_ref()
                            .is_some_and(|form| form.completion().is_some())
                    });
                    if !has_rows {
                        return None;
                    }
                    let forward = matches!(press.key, Key::ArrowDown);
                    let ui = keyed_ui.clone();
                    Some(action(move || crate::choose_folder(state, &ui, forward)))
                }
                Key::Tab => {
                    let path = state.0.with(|rusterm| {
                        let form = rusterm.form.as_ref()?;
                        form.completion().filter(|path| path != &form.folder)
                    })?;
                    let ui = keyed_ui.clone();
                    Some(action(move || crate::take_folder(state, &ui, path.clone())))
                }
                _ => None,
            }
        })
        .single_line(
            TextFieldAppearance::Outlined,
            folder_opts,
            TextFieldAdornments::default(),
            None,
            move |text| {
                let ui = typed_ui.clone();
                action(move || crate::type_folder(state, &ui, text.clone()))
            },
            move || Some(enter()),
        )?;

    let browse = {
        let ui = ui.clone();
        let mut options = ButtonOptions::new("browse-workspace-folder", "Browse…", 180.);
        options.appearance = ButtonAppearance::Tonal;
        options.size = ButtonSize::Medium;
        options.shape = ButtonShape::Square;
        options.icon = Some(ButtonIcon::Leading(MaterialSymbol::FolderOpen.icon()));
        theme.button_with_options(
            options,
            action(move || crate::browse_workspace_folder(state, &ui)),
        )?
    };
    let folder_wrap = View::new(
        Node::new(Role::Group, "")
            .styled(Style::column().grow(1.))
            .shrink_to_fit_width(),
    )
    .children([folder]);
    let folder_row = group(
        "",
        Style::row()
            .width(Length::Percent(1.))
            .gap(10.)
            .align(Align::Start),
        [folder_wrap, browse],
    );

    let home = ui.as_ref().and_then(|sessions| sessions.home());
    let name = state.0.with(|rusterm| {
        let editing = form
            .editing
            .and_then(|key| {
                rusterm
                    .workspaces
                    .iter()
                    .position(|ws| ws.key.number() == key)
            })
            .map(|wi| (rusterm.profile_index, wi));
        let taken = crate::unique_names::taken_workspaces(rusterm, rusterm.profile_index, editing);
        form.name_shown(home, &taken)
    });
    let enter = submit.clone();
    let mut name_opts = OutlinedTextFieldOptions::new("workspace-name", "Name", &name);
    let field_theme = if form.name_error.is_some() {
        name_opts.error = form.name_error.as_deref();
        name_warning_theme()
    } else {
        theme
    };
    let name = field_theme.outlined_text_field_with_submit(
        name_opts,
        move |text| {
            action(move || {
                state.1.update(|rusterm| {
                    if let Some(form) = &mut rusterm.form {
                        form.name = Some(text.clone());
                        form.name_error = None;
                    }
                });
            })
        },
        move || Some(enter()),
    )?;

    let hint_text = if form.editing.is_some() {
        "↑↓ choose · Tab complete · Enter save · Esc cancel"
    } else {
        "↑↓ choose · Tab complete · Enter create · Esc cancel"
    };
    let hint = View::new(
        Node::new(Role::Group, hint_text)
            .id("workspace-dialog-hint")
            .styled(Style::row().height(Length::Px(18.)).align(Align::Center)),
    )
    .children([mono(hint_text, 11., ON_SURFACE_VARIANT)]);

    let mut extra = vec![folder_row];
    if !form.rows.is_empty() {
        extra.push(list(form, state, ui));
    }
    extra.push(name);
    use crate::discover::WorktreeLayout::{Alongside, Grouped};
    let layout_action = |value| {
        action(move || {
            state.1.update(|h| {
                if let Some(form) = &mut h.form {
                    form.layout = Some(value)
                }
            })
        })
    };
    let choice = |id, label, value| BaselineSegmentedItem {
        id,
        label: Some(label),
        name: None,
        icon: None,
        disabled: false,
        on_activate: layout_action(value),
    };
    // `SegmentedControl` takes no press on the choice that is on. Here it is a
    // choice too: a later answer about the folder must not change it.
    let choices = theme.baseline_clearable_segmented_button_styled(
        BaselineClearableSegmentedButtonOptions {
            id: "ws-layout",
            name: "Worktree location",
            available_width: 252.,
            direction: LayoutDirection::LeftToRight,
            text_scale: 1.,
            selected: Some(match form.layout() {
                Alongside => "ws-alongside",
                Grouped => "ws-grouped",
            }),
        },
        [
            choice("ws-grouped", "Grouped", Grouped),
            choice("ws-alongside", "Alongside", Alongside),
        ],
        DisplayContrast::Normal,
        BaselineSegmentedStyle::default().with_single_line_labels(true),
    )?;
    extra.push(inline(
        8.,
        [
            medium("Worktree location", 12., ON_SURFACE),
            spacer(),
            choices,
        ],
    ));
    if let Some(ws_key) = form.editing {
        let ws_idx = state.0.with(|rusterm| {
            rusterm
                .workspaces
                .iter()
                .position(|ws| ws.key.number() == ws_key)
        })?;
        let checkout = form.checkout.as_deref();
        if let Some(preview) = checkout.and_then(|repo| worktree_preview(repo, form.layout())) {
            extra.push(mono(
                &format!("New worktree: {preview}"),
                11.,
                ON_SURFACE_VARIANT,
            ));
        }
        let (ws_flag, subtitle) = state.0.with(|rusterm| {
            let ws_flag = rusterm
                .workspaces
                .get(ws_idx)
                .map_or(FeatureFlag::Inherit, |ws| ws.features.auto_nudge);
            (
                ws_flag,
                inheritance(
                    rusterm,
                    rusterm.profile.resolve(rusterm.features.auto_nudge),
                ),
            )
        });
        let section_label = View::new(
            Node::new(Role::Group, "FEATURE FLAGS")
                .id("ws-feature-flags-heading")
                .styled(Style::row().height(Length::Px(20.)).align(Align::Center)),
        )
        .children([mono("FEATURE FLAGS", 11., ON_SURFACE_VARIANT)]);
        let ui_flag = ui.clone();
        let flag_row = feature_flag_row_3(
            "ws-auto-nudge",
            "Auto-Ask Nudge",
            &subtitle,
            ws_flag,
            move |flag| {
                let ui = ui_flag.clone();
                action(move || crate::set_workspace_auto_nudge(state, &ui, ws_idx, flag))
            },
        );
        extra.push(gap(4.));
        extra.push(section_label);
        extra.push(flag_row);
    }
    extra.push(hint);

    let (id, label, heading, supporting, confirm) = if form.editing.is_some() {
        (
            "workspace-settings-dialog",
            "Workspace settings",
            "Workspace settings",
            "Update workspace folder and name. New tabs and ⌘⌥T discovery use this folder.",
            "Save",
        )
    } else {
        (
            "new-workspace-dialog",
            "New workspace",
            "New workspace",
            "New tabs in this workspace start in its folder.",
            "Create",
        )
    };

    theme.basic_dialog_with_confirm(
        BasicDialogOptions {
            id,
            label,
            heading: Some(heading),
            supporting: Some(supporting),
            icon: None,
            window_size: ui.as_ref().map_or(window, |sessions| sessions.viewport()),
            preferred_width: 520.,
            direction: LayoutDirection::LeftToRight,
            dismissal: ModalDismissal::Escape,
            alert: false,
            initial_focus: Some(FOLDER_FIELD),
            restore_focus_to: None,
        },
        BasicDialogContent {
            extra,
            confirm: (confirm, submit()),
            cancel: Some(("Cancel", close())),
            on_dismiss: close(),
        },
        BasicDialogConfirmOptions {
            style: BasicDialogConfirmStyle::Filled,
            disabled: form.checking || form.name_error.is_some(),
        },
    )
}

/// Confirmation dialog shown before closing a workspace that has active
/// (`Running` or `Waiting`) sessions.
pub(crate) fn close_workspace_confirm(
    workspace: &Workspace,
    window: (f32, f32),
    state: Shared,
    ui: &Ui,
) -> Option<V> {
    let theme = theme();
    let active = workspace.active_count();
    let noun = if active == 1 { "session" } else { "sessions" };
    let name = &workspace.name;
    let message = match active {
        // Only tabs that have not started, and nothing stops.
        0 => format!("Close workspace \"{name}\"?"),
        _ => format!("Close workspace \"{name}\" and stop {active} active {noun}?"),
    };
    let cancel = || {
        let ui = ui.clone();
        action(move || crate::cancel_close_workspace(state, &ui))
    };
    let confirm = {
        let ui = ui.clone();
        action(move || crate::confirm_close_workspace(state, &ui))
    };

    theme.basic_dialog(
        BasicDialogOptions {
            id: "close-workspace-dialog",
            label: "Close workspace",
            heading: Some("Close workspace"),
            supporting: Some(&message),
            icon: None,
            window_size: window,
            preferred_width: 440.,
            direction: LayoutDirection::LeftToRight,
            dismissal: ModalDismissal::Escape,
            alert: true,
            initial_focus: Some("close-workspace-dialog-cancel"),
            restore_focus_to: None,
        },
        BasicDialogContent {
            extra: Vec::new(),
            confirm: ("Close", confirm),
            cancel: Some(("Cancel", cancel())),
            on_dismiss: cancel(),
        },
    )
}

/// The `⌘⌥T` Quick Tab Picker dialog.
pub(crate) fn quick_tab_picker(
    picker: &QuickTabPicker,
    rusterm: &Rusterm,
    state: Shared,
    ui: &Ui,
) -> Option<V> {
    let theme = theme();
    let close = || {
        let ui = ui.clone();
        action(move || crate::close_quick_tab_picker(state, &ui))
    };

    let window = rusterm.window;
    let supporting = match picker.kind.as_deref() {
        Some("group") => "Select a repository to open or focus a tab.",
        Some("folder") => "Open a new tab in this workspace folder.",
        _ => "Select a worktree or create a new sibling worktree.",
    };
    let items: Vec<_> = picker
        .rows
        .iter()
        .map(|row| (row, picker.open(rusterm, ui, row)))
        .collect();

    let visible_rows = items.len().clamp(1, 7);
    let list_height = visible_rows as f32 * ROW_HEIGHT;
    let list_style = Style::column()
        .height(Length::Px(list_height))
        .radius(12.)
        .clip(true)
        .background(SURFACE_HIGH);

    let row_views = items.into_iter().map(|(item, open)| {
        let icon = match item.kind {
            quick_tabs::Kind::Root if picker.kind.as_deref() == Some("group") => {
                MaterialSymbol::FolderOpen
            }
            quick_tabs::Kind::Worktree => MaterialSymbol::CallSplit,
            _ => MaterialSymbol::Folder,
        };
        let mut children = vec![
            pad(4.),
            symbol(
                &format!("{}-symbol", quick_tabs::row_id(item)),
                icon,
                ON_SURFACE_VARIANT,
            ),
            mono(&item.label, 13., ON_SURFACE),
            spacer(),
        ];
        if let Some(branch) = &item.branch {
            children.push(mono(branch, 11., ON_SURFACE_VARIANT));
        }
        if open.any {
            children.push(mono("open", 11., PRIMARY));
        }
        children.push(pad(4.));

        let style = Style::row()
            .height(Length::Px(ROW_HEIGHT))
            .radius(8.)
            .gap(10.)
            .align(Align::Center)
            .state_layer(ON_SURFACE);

        let ui = ui.clone();
        let path = item.path.clone();
        let existing = (open.number, open.not_started);
        let row =
            crate::look::focusable(Role::Button, &item.label, style).id(quick_tabs::row_id(item));
        View::new(row)
            .children(children)
            .cursor(CursorStyle::Pointer)
            .on_press(action(move || {
                crate::pick_quick_tab_target(state, &ui, path.clone(), &existing)
            }))
    });

    let list_node = View::new(
        Node::new(Role::Group, "Targets")
            .id("quick-tab-list")
            .styled(list_style),
    )
    .children([group("", Style::column(), row_views)])
    .vertical_touch_scroll()
    .accessibility_scroll_pages();

    let mut extra = vec![list_node];

    if picker.has_field() {
        let mut wt_opts = OutlinedTextFieldOptions::new(
            "quick-tab-worktree-input",
            "New worktree",
            &picker.new_worktree_name,
        );
        wt_opts.error = picker.error.as_deref();
        let submit_ui = ui.clone();
        let wt_field = theme.outlined_text_field_with_submit(
            wt_opts,
            move |text| {
                action(move || {
                    state.1.update(|rusterm| {
                        if let Some(picker) = &mut rusterm.quick_tab_picker {
                            picker.new_worktree_name.clone_from(&text);
                            picker.error = None;
                        }
                    });
                })
            },
            move || {
                let ui = submit_ui.clone();
                Some(action(move || crate::create_quick_tab_worktree(state, &ui)))
            },
        )?;

        let create_btn = {
            let ui = ui.clone();
            let mut options = ButtonOptions::new("quick-tab-worktree-create", "Create", 140.);
            options.appearance = ButtonAppearance::Tonal;
            options.size = ButtonSize::Medium;
            options.shape = ButtonShape::Square;
            options.icon = Some(ButtonIcon::Leading(MaterialSymbol::Add.icon()));
            theme.button_with_options(
                options,
                action(move || crate::create_quick_tab_worktree(state, &ui)),
            )?
        };

        let field_wrap = View::new(
            Node::new(Role::Group, "")
                .styled(Style::column().grow(1.))
                .shrink_to_fit_width(),
        )
        .children([wt_field]);

        let wt_row = group(
            "",
            Style::row()
                .width(Length::Percent(1.))
                .gap(10.)
                .align(Align::Start),
            [field_wrap, create_btn],
        );
        extra.push(wt_row);
        if !picker.new_worktree_name.trim().is_empty() {
            let layout = rusterm
                .workspaces
                .get(picker.workspace_index)
                .map(|w| w.worktree_layout)
                .unwrap_or_default();
            if let Some(path) = picker.place(layout) {
                extra.push(mono(&path.to_string_lossy(), 11., ON_SURFACE_VARIANT));
            }
        }
    }

    let heading = format!("Open tab — {}", picker.workspace_name);
    let first_row = picker.rows.first().map(quick_tabs::row_id);
    let initial_focus = if picker.has_field() {
        Some("quick-tab-worktree-input")
    } else {
        first_row.as_deref()
    };

    let (confirm, cancel) = if picker.kind.as_deref() == Some("folder") {
        let ui = ui.clone();
        // The folder of the workspace, whatever row comes first.
        let root = picker.root.clone();
        let open_root =
            action(move || crate::pick_quick_tab_target(state, &ui, root.clone(), &(None, None)));
        (("Open tab", open_root), Some(("Cancel", close())))
    } else {
        (("Close", close()), None)
    };

    theme.basic_dialog(
        BasicDialogOptions {
            id: "quick-tab-picker-dialog",
            label: "Quick open tab",
            heading: Some(&heading),
            supporting: Some(supporting),
            icon: None,
            window_size: window,
            preferred_width: 520.,
            direction: LayoutDirection::LeftToRight,
            dismissal: ModalDismissal::Escape,
            alert: false,
            initial_focus,
            restore_focus_to: None,
        },
        BasicDialogContent {
            extra,
            confirm,
            cancel,
            on_dismiss: close(),
        },
    )
}

/// The folders that match what is typed. A click takes one.
fn list(form: &Form, state: Shared, ui: &Ui) -> V {
    let rows = &form.rows;
    let height = rows.len().min(ROWS_IN_SIGHT) as f32 * ROW_HEIGHT;
    let style = Style::column()
        .height(Length::Px(height))
        .radius(12.)
        .clip(true)
        .background(SURFACE_HIGH);
    let rows = rows.iter().enumerate().map(|(index, folder)| {
        let chosen = form.chosen() == Some(index);
        let ink = if chosen {
            ON_SECONDARY_CONTAINER
        } else {
            ON_SURFACE
        };
        let mut children = vec![
            pad(4.),
            symbol(
                &format!("folder-row-{index}-symbol"),
                MaterialSymbol::Folder,
                ON_SURFACE_VARIANT,
            ),
            mono(&folder.path, 13., ink),
            spacer(),
        ];
        if folder.git {
            children.push(mono("git", 11., OUTLINE));
        }
        children.push(pad(4.));
        let mut style = Style::row()
            .height(Length::Px(ROW_HEIGHT))
            .radius(8.)
            .gap(10.)
            .align(Align::Center)
            .state_layer(ON_SURFACE);
        if chosen {
            style = style.background(SECONDARY_CONTAINER);
        }
        let ui = ui.clone();
        let path = folder.path.clone();
        // Not a Tab stop: Tab goes from the field to the next one.
        let row = crate::look::focusable(Role::Button, &folder.path, style)
            .id(format!("folder-row-{index}"))
            .tab_index(-1);
        View::new(row)
            .children(children)
            .cursor(CursorStyle::Pointer)
            .on_press(action(move || {
                crate::browse_into_folder(state, &ui, path.clone())
            }))
    });
    let column = group("", Style::column(), rows);
    View::new(
        Node::new(Role::Group, "Folders")
            .id("folder-list")
            .styled(style),
    )
    .children([column])
    .vertical_touch_scroll()
    .accessibility_scroll_pages()
}

/// Material 3 Quit Choice Dialog (`⌘Q` / window close) aligned with Stitch
/// screen `2fd783aba7f2439891285dff2286e494` (`Hangar Material: Quit & Daemon
/// Detach Dialog`).
pub(crate) fn quit_dialog(app: &Rusterm, state: Shared, ui: &Ui) -> Option<V> {
    let dialog = app.quit_dialog.as_ref()?;
    let sessions = ui.as_ref()?;

    let cancel_sessions = Rc::clone(sessions);
    let cancel_action = move || {
        let sessions = Rc::clone(&cancel_sessions);
        action(move || crate::close_quit_dialog(state, &sessions))
    };

    let stop_sessions = Rc::clone(sessions);
    let stop_action = action(move || crate::stop_check::open_quit(state, &stop_sessions));

    let detach_sessions = Rc::clone(sessions);
    let detach_action = action(move || crate::quit_detach(state, &detach_sessions));

    let summary_text = if dialog.daemon_connected {
        match dialog.daemon_pid {
            Some(pid) => format!(
                "{DAEMON} • live (PID {pid}) · {} 個執行中 Sessions",
                dialog.live_sessions
            ),
            None => format!(
                "{DAEMON} • live · {} 個執行中 Sessions",
                dialog.live_sessions
            ),
        }
    } else {
        format!("{} 個執行中 Sessions", dialog.live_sessions)
    };

    let dot = group(
        "",
        Style::default()
            .width(Length::Px(8.))
            .height(Length::Px(8.))
            .radius(4.)
            .background(if dialog.daemon_connected {
                DONE
            } else {
                PRIMARY
            }),
        [],
    );
    let status_chip = View::new(
        Node::new(Role::Group, &summary_text)
            .id("quit-dialog-summary")
            .styled(
                Style::row()
                    .height(Length::Px(32.))
                    .radius(16.)
                    .gap(8.)
                    .align(Align::Center)
                    .background(SURFACE_HIGH),
            ),
    )
    .children([
        pad(12.),
        dot,
        mono(&summary_text, 12., ON_SURFACE),
        pad(12.),
    ]);

    let headline = medium(
        concat!("離開 ", crate::names::app!(), "？"),
        20.,
        ON_SURFACE,
    );
    let supporting = text(
        concat!(
            "目前有執行中的終端機 session。選擇「僅關閉視窗」會讓 ",
            crate::names::daemon!(),
            " 在背景保持所有程式運作，下次啟動 ",
            crate::names::app!(),
            " 時自動無縫接回。"
        ),
        13.,
        ON_SURFACE_VARIANT,
    );

    let cancel_btn = View::new(
        crate::look::focusable(
            Role::Button,
            "取消",
            Style::row()
                .height(Length::Px(36.))
                .radius(18.)
                .align(Align::Center)
                .foreground(ON_SURFACE_VARIANT)
                .state_layer(ON_SURFACE),
        )
        .id("quit-cancel"),
    )
    .children([pad(14.), medium("取消", 13., ON_SURFACE_VARIANT), pad(14.)])
    .cursor(CursorStyle::Pointer)
    .on_press(cancel_action());

    let stop_btn = View::new(
        crate::look::focusable(
            Role::Button,
            "全部停止並離開",
            Style::row()
                .height(Length::Px(36.))
                .radius(18.)
                .align(Align::Center)
                .border(1., ERROR)
                .foreground(ERROR)
                .state_layer(ERROR),
        )
        .id("quit-stop-all"),
    )
    .children([pad(14.), medium("全部停止並離開", 13., ERROR), pad(14.)])
    .cursor(CursorStyle::Pointer)
    .on_press(stop_action);

    let detach_btn = View::new(
        crate::look::focusable(
            Role::Button,
            "僅關閉視窗（保留 Sessions）",
            Style::row()
                .height(Length::Px(36.))
                .radius(18.)
                .align(Align::Center)
                .background(PRIMARY)
                .foreground(SURFACE_LOWEST)
                .state_layer(SURFACE_LOWEST),
        )
        .id("quit-detach"),
    )
    .children([
        pad(16.),
        medium("僅關閉視窗（保留 Sessions）", 13., SURFACE_LOWEST),
        pad(16.),
    ])
    .cursor(CursorStyle::Pointer)
    .on_press(detach_action);

    let actions = inline(8., [cancel_btn, spacer(), stop_btn, detach_btn]);

    let width = 540_f32.min((app.window.0 - 32.).max(360.));
    let left = ((app.window.0 - width) / 2.).max(16.);
    let top = ((app.window.1 - 240.) / 2.).max(48.);
    let panel_style = Style::column()
        .width(Length::Px(width))
        .padding(24.)
        .gap(14.)
        .radius(28.)
        .background(DIALOG)
        .foreground(ON_SURFACE)
        .absolute(Insets {
            left: Length::Px(left),
            top: Length::Px(top),
            right: Length::Auto,
            bottom: Length::Auto,
        });

    let restart_sessions = Rc::clone(sessions);
    let restart_action = action(move || {
        crate::restart_window::press(state, Some(&restart_sessions));
    });
    let restart_hint = text(
        concat!(
            "重新啟動會關閉視窗並重新開啟 ",
            crate::names::app!(),
            "。所有分頁留在 ",
            crate::names::daemon!(),
            " 中，不會停止，也不會重新啟動。"
        ),
        12.,
        ON_SURFACE_VARIANT,
    );
    let restart_btn = View::new(
        crate::look::focusable(
            Role::Button,
            concat!("重新啟動 ", crate::names::app!()),
            Style::row()
                .height(Length::Px(36.))
                .radius(18.)
                .align(Align::Center)
                .justify(Align::Center)
                .background(PRIMARY_CONTAINER)
                .foreground(ON_SECONDARY_CONTAINER)
                .state_layer(ON_SECONDARY_CONTAINER),
        )
        .id("quit-restart"),
    )
    .children([
        pad(16.),
        medium(
            concat!("重新啟動 ", crate::names::app!()),
            13.,
            ON_SECONDARY_CONTAINER,
        ),
        pad(16.),
    ])
    .cursor(CursorStyle::Pointer)
    .on_press(restart_action);

    let panel = View::new(
        Node::new(Role::Dialog, concat!("離開 ", crate::names::app!(), "？"))
            .id("quit-dialog")
            .styled(panel_style),
    )
    .children([
        headline,
        supporting,
        status_chip,
        gap(4.),
        actions,
        gap(2.),
        group(
            "",
            Style::default().height(Length::Px(1.)).background(OUTLINE),
            [],
        ),
        restart_hint,
        restart_btn,
    ]);

    let backdrop = Node::new(Role::Group, "")
        .id("quit-dialog-backdrop")
        .styled(
            Style::default()
                .background(Color(0, 0, 0, 153))
                .absolute(Insets::all(0.)),
        );

    Some(
        panel
            .modal_with_backdrop(backdrop, cancel_action())
            .modal_dismissal(ModalDismissal::Escape)
            .modal_initial_focus("quit-detach"),
    )
}

fn inheritance(app: &Rusterm, (on, source): (bool, crate::AutoNudgeSource)) -> String {
    let scope = match source {
        crate::AutoNudgeSource::Profile => app.profile.name.as_str(),
        crate::AutoNudgeSource::Workspace => "Workspace",
        _ => "App Settings",
    };
    format!("Inherits {scope} ({})", if on { "On" } else { "Off" })
}

pub(crate) fn feature_flag_row_2(
    id_prefix: &str,
    title: &str,
    subtitle: &str,
    value: bool,
    on_select: impl Fn(bool) -> weave_desktop::Action,
) -> V {
    let segments = on_off_segments(id_prefix, title, value, on_select);
    feature_flag_card(title, subtitle, segments)
}

/// The Off and On of [`feature_flag_row_2`].
pub(crate) fn on_off_segments(
    id_prefix: &str,
    title: &str,
    value: bool,
    on_select: impl Fn(bool) -> weave_desktop::Action,
) -> V {
    let segments_id = format!("{id_prefix}-segments");
    let off_id = format!("{id_prefix}-off");
    let on_id = format!("{id_prefix}-on");
    let selected_id = if value {
        on_id.as_str()
    } else {
        off_id.as_str()
    };
    let segments = SegmentedControl::new(&segments_id, title)
        .width(200.)
        .single_line_labels(true)
        .choices([
            SegmentedChoice::new(&off_id, "Off", on_select(false)),
            SegmentedChoice::new(&on_id, "On", on_select(true)),
        ])
        .single(theme(), selected_id)
        .unwrap_or_else(|| group("", Style::row(), []));
    segments
}

pub(crate) fn feature_flag_row_3(
    id_prefix: &str,
    title: &str,
    subtitle: &str,
    value: FeatureFlag,
    on_select: impl Fn(FeatureFlag) -> weave_desktop::Action,
) -> V {
    let segments_id = format!("{id_prefix}-segments");
    let inherit_id = format!("{id_prefix}-inherit");
    let on_id = format!("{id_prefix}-on");
    let off_id = format!("{id_prefix}-off");
    let selected_id = match value {
        FeatureFlag::Inherit => inherit_id.as_str(),
        FeatureFlag::On => on_id.as_str(),
        FeatureFlag::Off => off_id.as_str(),
    };
    let segments = SegmentedControl::new(&segments_id, title)
        .width(300.)
        .single_line_labels(true)
        .choices([
            SegmentedChoice::new(&inherit_id, "Inherit", on_select(FeatureFlag::Inherit)),
            SegmentedChoice::new(&on_id, "On", on_select(FeatureFlag::On)),
            SegmentedChoice::new(&off_id, "Off", on_select(FeatureFlag::Off)),
        ])
        .single(theme(), selected_id)
        .unwrap_or_else(|| group("", Style::row(), []));
    feature_flag_card(title, subtitle, segments)
}

/// Stacked Feature Flag item: full-width title and supporting description over
/// a spacious single-line MD3 segmented control so neither the subtitle nor the
/// active checkmark-bearing segment wraps even at minimum dialog width (`360 dp`).
fn feature_flag_card(title: &str, subtitle: &str, segments: V) -> V {
    let header = View::new(
        Node::new(Role::Group, title)
            .styled(Style::column().width(Length::Percent(1.)).gap(2.))
            .shrink_to_fit_width(),
    )
    .children([
        medium(title, 13., ON_SURFACE),
        text(subtitle, 11., ON_SURFACE_VARIANT),
    ]);
    View::new(
        Node::new(Role::Group, title)
            .styled(Style::column().width(Length::Percent(1.)).gap(8.))
            .shrink_to_fit_width(),
    )
    .children([header, segments])
}

fn build_versions(app: &Rusterm) -> V {
    use crate::build_info::{components, rush_state, RUSTERM};

    let rows = std::iter::once((crate::names::APP, RUSTERM))
        .chain(components(app.rush_version.version()))
        .map(|(name, version)| {
            inline(
                8.,
                [
                    medium(name, 12., ON_SURFACE),
                    spacer(),
                    mono(&version.to_string(), 12., ON_SURFACE_VARIANT),
                ],
            )
        });
    View::new(
        Node::new(Role::Group, "Build versions")
            .id("app-build-versions")
            .styled(
                Style::column()
                    .width(Length::Percent(1.))
                    .gap(6.)
                    .padding(12.)
                    .radius(12.)
                    .background(SURFACE_HIGH),
            ),
    )
    .children(rows.chain(std::iter::once({
        let snap = app.telemetry.as_ref();
        let build = snap.map(|s| &s.build);
        let state = rush_state(
            snap,
            &app.rush_version,
            option_env!(crate::names::var!("RUSH_SHA")),
        );
        let version = build
            .and_then(|b| b["version"].as_str())
            .unwrap_or("unknown");
        let sha = build
            .and_then(|b| b["build_id"].as_str())
            .unwrap_or("unknown");
        let detail = if build.is_some_and(|b| b["version"].is_string()) {
            format!("{version} ({sha:.8}) · {state}")
        } else {
            state.to_string()
        };
        inline(
            8.,
            [
                medium("Rush daemon", 12., ON_SURFACE),
                spacer(),
                mono(&detail, 11., ON_SURFACE_VARIANT),
            ],
        )
    })))
}

/// App Settings dialog (`⌘,` / sidebar `Settings`) — Stitch screen
/// `050e7fceadef428a8b91bb43dd44de2a`. Shows feature flags and build versions.
pub(crate) fn app_settings_dialog(app: &Rusterm, state: Shared, ui: &Ui) -> Option<V> {
    if !app.app_settings_open {
        return None;
    }
    if app.judge_settings {
        return Some(crate::judge_view::dialog(app, state, ui));
    }
    let close = || {
        let ui = ui.clone();
        action(move || crate::close_app_settings(state, &ui))
    };
    let header = inline(
        8.,
        [
            medium("App settings", 20., ON_SURFACE),
            spacer(),
            View::new(
                Node::new(Role::Group, "⌘,")
                    .id("app-settings-shortcut")
                    .styled(
                        Style::row()
                            .height(Length::Px(24.))
                            .radius(6.)
                            .align(Align::Center)
                            .background(SURFACE_HIGH),
                    ),
            )
            .children([pad(8.), mono("⌘,", 11., ON_SURFACE_VARIANT), pad(8.)]),
        ],
    );
    let section_heading = mono("FEATURE FLAGS", 11., ON_SURFACE_VARIANT);
    let ui_flag = ui.clone();
    let auto_nudge_row = feature_flag_row_2(
        "app-auto-nudge",
        "Auto-Ask Nudge",
        "Remind Claude Code to use AskUserQuestion. Workspaces and tabs can override this default.",
        app.features.auto_nudge,
        move |enabled| {
            let ui = ui_flag.clone();
            action(move || crate::set_global_auto_nudge(state, &ui, enabled))
        },
    );
    let ui_claude = ui.clone();
    let claude_row = feature_flag_row_2(
        "app-claude",
        crate::claude_tab::TITLE,
        crate::claude_tab::TEXT,
        !app.plain_terminal,
        move |on| {
            let ui = ui_claude.clone();
            action(move || crate::set_plain_terminal(state, &ui, !on))
        },
    );
    let close_btn = View::new(
        crate::look::focusable(
            Role::Button,
            "Close",
            Style::row()
                .height(Length::Px(36.))
                .radius(18.)
                .align(Align::Center)
                .background(PRIMARY)
                .foreground(SURFACE_LOWEST)
                .state_layer(SURFACE_LOWEST),
        )
        .id("app-settings-close"),
    )
    .children([pad(18.), medium("Close", 13., SURFACE_LOWEST), pad(18.)])
    .cursor(CursorStyle::Pointer)
    .on_press(close());
    let profiles = View::new(
        crate::look::focusable(
            Role::Button,
            "Agent profiles",
            Style::row()
                .height(Length::Px(36.))
                .radius(18.)
                .align(Align::Center)
                .background(SURFACE_HIGH)
                .state_layer(ON_SURFACE),
        )
        .id("app-agent-profiles"),
    )
    .children([pad(14.), medium("Agent profiles", 13., PRIMARY), pad(14.)])
    .cursor(CursorStyle::Pointer)
    .on_press(crate::hive_view::open(state, true));
    let restart_settings = View::new(
        crate::look::focusable(
            Role::Button,
            concat!("Restart ", crate::names::app!()),
            Style::row()
                .height(Length::Px(36.))
                .radius(18.)
                .align(Align::Center)
                .background(SURFACE_HIGH)
                .state_layer(ON_SURFACE),
        )
        .id("app-restart"),
    )
    .children([
        pad(14.),
        medium(concat!("Restart ", crate::names::app!()), 13., PRIMARY),
        pad(14.),
    ])
    .cursor(CursorStyle::Pointer)
    .on_press(restart_press(state, ui));
    let mut footer = vec![restart_settings, spacer(), close_btn];
    if crate::hive::enabled() {
        footer.insert(0, profiles);
    }
    let footer = inline(8., footer);

    let (padding, spacing) = if app.window.1 < 460. {
        (12., 6.)
    } else {
        (24., 14.)
    };
    let width = (app.window.0 - 32.).clamp(280., 480.);
    // The header and close button stay visible when the window is short.
    let chrome = 24. + 36. + 2. * (padding + spacing);
    let body = View::new(
        Node::new(Role::Group, "Settings and build versions")
            .id("app-settings-body")
            .styled(Style {
                max_height: Length::Px((app.window.1 - 24. - chrome).max(0.)),
                ..Style::column().clip(true)
            }),
    )
    .children([group(
        "",
        Style::column().gap(spacing),
        [
            section_heading,
            auto_nudge_row,
            crate::judge_view::more(state),
            claude_row,
            group(
                "",
                Style::column().gap(6.),
                [
                    mono("BUILD VERSIONS", 11., ON_SURFACE_VARIANT),
                    build_versions(app),
                ],
            ),
        ],
    )])
    .vertical_touch_scroll()
    .accessibility_scroll_pages();
    let panel = View::new(
        Node::new(Role::Dialog, "App settings")
            .id("app-settings-dialog")
            .styled(
                Style::column()
                    .width(Length::Px(width))
                    .padding(padding)
                    .gap(spacing)
                    .radius(16.)
                    .background(DIALOG)
                    .foreground(ON_SURFACE),
            ),
    )
    .children([header, body, footer]);

    let backdrop = Node::new(Role::Group, "")
        .id("app-settings-backdrop")
        .styled(
            Style::column()
                .align(Align::Center)
                .justify(Align::Center)
                .background(Color(0, 0, 0, 153))
                .absolute(Insets::all(0.)),
        );

    Some(
        panel
            .modal_with_backdrop(backdrop, close())
            .modal_dismissal(ModalDismissal::Escape)
            .modal_initial_focus("app-settings-close"),
    )
}

/// Tab Settings dialog — Stitch screen `46a99edcc08c43b6a79539a6b09f7a21`.
/// Displays Session Title + scalable `FEATURE FLAGS` list (`Inherit | On | Off`).
pub(crate) fn tab_settings_dialog(app: &Rusterm, state: Shared, ui: &Ui) -> Option<V> {
    if !app.tab_settings_open {
        return None;
    }
    let (ws_idx, tab_idx) = app.settings_tab()?;
    let session = app.workspaces.get(ws_idx)?.sessions.get(tab_idx)?;

    let close = || {
        let ui = ui.clone();
        action(move || crate::close_tab_settings(state, &ui))
    };
    // Escape keeps the old name.
    let cancel = {
        let ui = ui.clone();
        action(move || {
            state.1.update(Rusterm::drop_name_edit);
            crate::close_tab_settings(state, &ui);
        })
    };
    let named = crate::name_edit::settings_part(app, session, state, ui);
    let initial = if named.is_empty() {
        "tab-settings-close"
    } else {
        crate::name_edit::SETTING
    };

    let session_title = if let Some(name) = session
        .session_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        format!("{name} · {}", session.program.label())
    } else if let Some(branch) = &session.branch {
        format!(
            "{} · {branch} · {}",
            session.folder,
            session.program.label()
        )
    } else {
        format!("{} · {}", session.folder, session.program.label())
    };
    let badge = View::new(
        Node::new(Role::Group, &session_title)
            .id("tab-settings-session-title")
            .styled(
                Style::row()
                    .height(Length::Px(26.))
                    .radius(8.)
                    .align(Align::Center)
                    .background(SURFACE_HIGH),
            ),
    )
    .children([pad(10.), mono(&session_title, 12., ON_SURFACE), pad(10.)]);
    let header_meta = inline(8., [badge, mono(&session.folder, 11., ON_SURFACE_VARIANT)]);

    let subtitle = format!(
        "{} · Nudge Claude Code to use AskUserQuestion",
        inheritance(app, app.effective(app.features.auto_nudge, ws_idx, None))
    );

    let section_heading = mono("FEATURE FLAGS", 11., ON_SURFACE_VARIANT);
    let ui_flag = ui.clone();
    let auto_nudge_row = feature_flag_row_3(
        "tab-auto-nudge",
        "Auto-Ask Nudge",
        &subtitle,
        session.features.auto_nudge,
        move |flag| {
            let ui = ui_flag.clone();
            action(move || crate::set_tab_auto_nudge(state, &ui, ws_idx, tab_idx, flag))
        },
    );

    let close_btn = View::new(
        crate::look::focusable(
            Role::Button,
            "Close",
            Style::row()
                .height(Length::Px(36.))
                .radius(18.)
                .align(Align::Center)
                .background(PRIMARY)
                .foreground(SURFACE_LOWEST)
                .state_layer(SURFACE_LOWEST),
        )
        .id("tab-settings-close"),
    )
    .children([pad(18.), medium("Close", 13., SURFACE_LOWEST), pad(18.)])
    .cursor(CursorStyle::Pointer)
    .on_press(close());
    let footer = inline(8., [spacer(), close_btn]);

    let width = 460_f32.min((app.window.0 - 32.).max(360.));
    let left = ((app.window.0 - width) / 2.).max(16.);
    let height = if named.is_empty() { 260. } else { 370. };
    let top = ((app.window.1 - height) / 2.).max(48.);
    let mut parts = vec![medium("Tab settings", 20., ON_SURFACE), header_meta];
    parts.extend(named);
    parts.extend([section_heading, auto_nudge_row, gap(4.), footer]);
    let panel = View::new(
        Node::new(Role::Dialog, "Tab settings")
            .id("tab-settings-dialog")
            .styled(
                Style::column()
                    .width(Length::Px(width))
                    .padding(24.)
                    .gap(14.)
                    .radius(16.)
                    .background(DIALOG)
                    .foreground(ON_SURFACE)
                    .absolute(Insets {
                        left: Length::Px(left),
                        top: Length::Px(top),
                        right: Length::Auto,
                        bottom: Length::Auto,
                    }),
            ),
    )
    .children(parts);

    let backdrop = Node::new(Role::Group, "")
        .id("tab-settings-backdrop")
        .styled(
            Style::default()
                .background(Color(0, 0, 0, 153))
                .absolute(Insets::all(0.)),
        );

    Some(
        panel
            // On the panel, before it gets its backdrop.
            .modal_escape_with(cancel)
            .modal_with_backdrop(backdrop, close())
            .modal_dismissal(ModalDismissal::Escape)
            .modal_initial_focus(initial),
    )
}

/// The press of a "Restart Rusterm" button.
fn restart_press(state: Shared, ui: &Ui) -> weave_desktop::Action {
    let sessions = ui.clone();
    action(move || {
        crate::restart_window::press(state, sessions.as_ref());
    })
}

/// The update notice: one line under the tab strip, above the terminal. It is
/// shown when a newer build is installed and was not dismissed with "Later".
pub(crate) fn update_notice(app: &Rusterm, state: Shared, ui: &Ui) -> Option<V> {
    let build = app.update_build.clone()?;
    let needs_stop = app.update_needs_stop;
    let version = build.split('+').next().unwrap_or_default().to_owned();
    let tabs = ui
        .as_ref()
        .map_or(0, |sessions| sessions.live_session_count());
    let (_, set_state) = state;
    let later_build = build.clone();
    let later = action(move || {
        crate::restart_window::dismiss_update(&later_build);
        set_state.update(|h| h.update_build = None);
    });
    let later_btn = View::new(
        crate::look::focusable(
            Role::Button,
            "Later",
            Style::row()
                .height(Length::Px(30.))
                .radius(15.)
                .align(Align::Center)
                .state_layer(ON_SURFACE),
        )
        .id("update-later"),
    )
    .children([pad(12.), medium("Later", 13., ON_SURFACE), pad(12.)])
    .cursor(CursorStyle::Pointer)
    .on_press(later);
    let (label, fill, ink) = if needs_stop {
        ("Stop all and update…", ERROR, SURFACE_LOWEST)
    } else {
        (
            concat!("Restart ", crate::names::app!()),
            PRIMARY,
            SURFACE_LOWEST,
        )
    };
    let press = match (needs_stop, ui) {
        (true, Some(sessions)) => {
            let sessions = Rc::clone(sessions);
            action(move || crate::stop_check::ask_update(state, &sessions))
        }
        _ => restart_press(state, ui),
    };
    let restart_btn = View::new(
        crate::look::focusable(
            Role::Button,
            label,
            Style::row()
                .height(Length::Px(30.))
                .radius(15.)
                .align(Align::Center)
                .background(fill)
                .state_layer(ink),
        )
        .id("update-restart"),
    )
    .children([pad(12.), medium(label, 13., ink), pad(12.)])
    .cursor(CursorStyle::Pointer)
    .on_press(press);
    let (head, rest) = if needs_stop {
        (
            format!("{APP} {version} needs a newer {DAEMON}."),
            format!(
                "All {tabs} tabs must stop before it can update. Nothing stops until you confirm."
            ),
        )
    } else {
        (
            format!("{APP} {version} is installed."),
            format!("Restart to use it. Your {tabs} tabs keep running."),
        )
    };
    let (glyph, tint) = if needs_stop {
        (MaterialSymbol::Warning, ERROR)
    } else {
        (MaterialSymbol::Download, ON_SURFACE)
    };
    let message = inline(
        6.,
        [
            symbol("update-icon", glyph, tint),
            medium(&head, 13., ON_SURFACE),
            text(&rest, 13., ON_SURFACE_VARIANT),
        ],
    );
    let background = if needs_stop {
        ERROR_CONTAINER
    } else {
        SECONDARY_CONTAINER
    };
    let bar = View::new(
        Node::new(Role::Group, "Update notice")
            .id("update-notice")
            .styled(
                Style::row()
                    .height(Length::Px(40.))
                    .align(Align::Center)
                    .padding(12.)
                    .background(background)
                    .foreground(ON_SECONDARY_CONTAINER)
                    .radius(12.),
            ),
    )
    .children([message, spacer(), later_btn, restart_btn]);
    Some(bar)
}

/// Why the last restart did not finish, with a way to close the line.
pub(crate) fn restart_error(app: &Rusterm, state: Shared) -> Option<V> {
    let reason = app.restart_error.clone()?;
    let (_, set_state) = state;
    let dismiss = View::new(
        crate::look::focusable(
            Role::Button,
            "Dismiss",
            Style::row()
                .height(Length::Px(30.))
                .radius(15.)
                .align(Align::Center)
                .state_layer(ON_SURFACE),
        )
        .id("restart-error-dismiss"),
    )
    .children([pad(12.), medium("Dismiss", 13., ON_SURFACE), pad(12.)])
    .cursor(CursorStyle::Pointer)
    .on_press(action(move || set_state.update(|h| h.restart_error = None)));
    let bar = View::new(
        Node::new(Role::Group, "Restart error")
            .id("restart-error")
            .styled(
                Style::row()
                    .height(Length::Px(40.))
                    .align(Align::Center)
                    .padding(12.)
                    .background(ERROR_CONTAINER)
                    .radius(12.),
            ),
    )
    .children([
        medium(
            &format!("Restart did not finish: {reason}"),
            13.,
            ON_SURFACE,
        ),
        spacer(),
        dismiss,
    ]);
    Some(bar)
}

/// The question of a restart: tabs would end, or every tab has to stop.
pub(crate) fn restart_ask(app: &Rusterm, state: Shared, ui: &Ui) -> Option<V> {
    use crate::stop_check::{self, Check, Stop};
    let sessions = ui.as_ref()?;
    let ask = app.restart_ask.as_ref()?;
    let cancel = || {
        let sessions = Rc::clone(sessions);
        action(move || stop_check::cancel(state, &sessions))
    };
    // No press while it checks.
    let confirm = (ask.check != Check::Checking).then(|| {
        let sessions = Rc::clone(sessions);
        action(move || stop_check::confirm(state, &sessions))
    });
    let unsaved = ask.unsaved.as_deref();
    // Asked of the tabs as they are now: no look is needed for it.
    let agy_lost = app.agy_lost(
        &|live| sessions.live(live).is_some_and(|l| l.agy_nothing_sent()),
        &|live| sessions.live(live).is_some_and(|l| l.agy_there()),
    );
    let agy_zh = stop_check::agy_line_zh(&agy_lost);
    Some(match ask.stop {
        Stop::Quit => quit_check_dialog(app, ask, agy_zh, &cancel, confirm),
        Stop::Update { tabs } => crate::daemon_upgrade::stop_dialog(
            Some(tabs),
            Some(crate::daemon_upgrade::Saved {
                agy_lost,
                ..app.saved_counts()
            }),
            match (stop_check::line_en(&ask.check), unsaved) {
                (line, None) => line,
                (line, Some(reason)) => {
                    let said = stop_check::unsaved_en(reason);
                    Some(match line {
                        Some((line, color)) => (format!("{line} {said}"), color),
                        None => (said, WAITING),
                    })
                }
            },
            (app.window.0, app.window.1),
            cancel(),
            confirm,
        ),
        Stop::WouldEnd(ending) => {
            would_end_dialog(app, ending, &ask.check, agy_zh, &cancel, confirm)
        }
    })
}

/// A filled stop button. Without a press it is greyed and does nothing.
fn stop_button(id: &str, label: &str, press: Option<weave_desktop::Action>) -> V {
    let (fill, ink) = if press.is_some() {
        (ERROR, SURFACE_LOWEST)
    } else {
        (SURFACE_HIGH, ON_SURFACE_VARIANT)
    };
    let button = View::new(
        crate::look::focusable(
            Role::Button,
            label,
            Style::row()
                .height(Length::Px(36.))
                .radius(18.)
                .align(Align::Center)
                .background(fill)
                .state_layer(ink),
        )
        .id(id),
    )
    .children([pad(16.), medium(label, 13., ink), pad(16.)]);
    match press {
        Some(press) => button.cursor(CursorStyle::Pointer).on_press(press),
        None => button,
    }
}

fn cancel_button(id: &str, press: weave_desktop::Action) -> V {
    View::new(
        crate::look::focusable(
            Role::Button,
            "取消",
            Style::row()
                .height(Length::Px(36.))
                .radius(18.)
                .align(Align::Center)
                .state_layer(ON_SURFACE),
        )
        .id(id),
    )
    .children([pad(14.), medium("取消", 13., ON_SURFACE_VARIANT), pad(14.)])
    .cursor(CursorStyle::Pointer)
    .on_press(press)
}

/// A centred question of the window, with its backdrop.
fn question(
    app: &Rusterm,
    id: &str,
    title: &str,
    children: Vec<V>,
    cancel: weave_desktop::Action,
    initial: &str,
) -> V {
    let width = 540_f32.min((app.window.0 - 32.).max(360.));
    let panel = View::new(
        Node::new(Role::Dialog, title).id(id).styled(
            Style::column()
                .width(Length::Px(width))
                .padding(24.)
                .gap(14.)
                .radius(28.)
                .background(DIALOG)
                .foreground(ON_SURFACE)
                .absolute(Insets {
                    left: Length::Px(((app.window.0 - width) / 2.).max(16.)),
                    top: Length::Px(((app.window.1 - 320.) / 2.).max(48.)),
                    right: Length::Auto,
                    bottom: Length::Auto,
                }),
        ),
    )
    .children(children);
    let backdrop = Node::new(Role::Group, "")
        .id(format!("{id}-backdrop"))
        .styled(
            Style::default()
                .background(Color(0, 0, 0, 153))
                .absolute(Insets::all(0.)),
        );
    panel
        .modal_with_backdrop(backdrop, cancel)
        .modal_dismissal(ModalDismissal::Escape)
        .modal_initial_focus(initial)
}

/// ⌘Q "stop all and quit" while it checks, or with what it found.
fn quit_check_dialog(
    app: &Rusterm,
    ask: &crate::stop_check::Ask,
    agy: Option<String>,
    cancel: &dyn Fn() -> weave_desktop::Action,
    confirm: Option<weave_desktop::Action>,
) -> V {
    let label = if confirm.is_some() {
        "仍要全部停止"
    } else {
        "全部停止並離開"
    };
    let mut children = vec![
        medium("全部停止並離開", 20., ON_SURFACE),
        text(
            "所有執行中的 session 都會停止，程式中未儲存的內容會遺失。",
            13.,
            ON_SURFACE_VARIANT,
        ),
    ];
    if ask.stopping {
        // As "Stop all and update": no buttons while it stops.
        children.push(medium(crate::daemon_upgrade::STOPPING, 13., PRIMARY));
    } else {
        if let Some((line, color)) = crate::stop_check::line_zh(&ask.check) {
            children.push(medium(&line, 13., color));
        }
        if let Some(line) = agy {
            children.push(medium(&line, 13., WAITING));
        }
        if let Some(reason) = ask.unsaved.as_deref() {
            children.push(medium(&crate::stop_check::unsaved_zh(reason), 13., WAITING));
        }
        if let Some(error) = &ask.failed {
            children.push(medium(error, 13., ERROR));
        }
        children.push(inline(
            8.,
            [
                spacer(),
                cancel_button("stop-cancel", cancel()),
                stop_button("stop-confirm", label, confirm),
            ],
        ));
    }
    question(
        app,
        "stop-dialog",
        "全部停止並離開",
        children,
        cancel(),
        "stop-cancel",
    )
}

fn would_end_dialog(
    app: &Rusterm,
    ending: crate::restart_claude::WouldEnd,
    check: &crate::stop_check::Check,
    agy: Option<String>,
    cancel: &dyn Fn() -> weave_desktop::Action,
    confirm: Option<weave_desktop::Action>,
) -> V {
    let total = ending.total();
    let headline = medium(
        concat!("重新啟動 ", crate::names::app!(), "？"),
        20.,
        ON_SURFACE,
    );
    let supporting = text(
        concat!(
            "視窗會關閉並重新開啟。分頁留在 ",
            crate::names::daemon!(),
            " 中，不會停止。"
        ),
        13.,
        ON_SURFACE_VARIANT,
    );
    let mut lines = vec![medium(
        &format!("以下 {total} 個分頁不在 {DAEMON} 中，重新啟動時會結束："),
        13.,
        ERROR,
    )];
    let dotted = |words: String| {
        inline(
            10.,
            [
                group(
                    "",
                    Style::default()
                        .width(Length::Px(8.))
                        .height(Length::Px(8.))
                        .radius(4.)
                        .background(WAITING),
                    [],
                ),
                text(&words, 13., ON_SURFACE),
            ],
        )
    };
    if ending.private > 0 {
        lines.push(dotted(format!(
            "{} 個私人終端分頁（{CLI} tty，登入用）",
            ending.private
        )));
    }
    if ending.in_window > 0 {
        lines.push(dotted(format!(
            "{} 個分頁在視窗內執行（{DAEMON} 無法連線時）",
            ending.in_window
        )));
    }
    let list = group(
        "",
        Style::column()
            .gap(10.)
            .padding(16.)
            .radius(16.)
            .background(SURFACE_HIGH),
        lines,
    );
    let note = text(
        "取消不會改變任何東西：分頁、視窗和程式都維持原樣。",
        12.,
        ON_SURFACE_VARIANT,
    );
    let label = format!("結束 {total} 個分頁並重新啟動");
    let mut children = vec![headline, supporting, list, note];
    if let Some((line, color)) = crate::stop_check::line_zh(check) {
        children.push(medium(&line, 13., color));
    }
    if let Some(line) = agy {
        children.push(medium(&line, 13., WAITING));
    }
    children.push(inline(
        8.,
        [
            spacer(),
            cancel_button("would-end-cancel", cancel()),
            stop_button("would-end-confirm", &label, confirm),
        ],
    ));
    question(
        app,
        "would-end-dialog",
        concat!("重新啟動 ", crate::names::app!(), "？"),
        children,
        cancel(),
        "would-end-cancel",
    )
}
