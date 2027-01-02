//! The main window: top bar, workspace drawer, session tabs, context row,
//! terminal pane and shortcut bar. Layout follows `design/main-window.html`.
//!
//! The icons are Surface's Material Symbols. The controls are plain nodes:
//! Surface's Material components keep a 48px touch target, and the design is
//! drawn with 20px to 36px controls.

use std::rc::Rc;
use std::sync::OnceLock;

use surface::{Align, Color, EdgeFade, Edges, Insets, Length, Node, Rect, Role, Style};
use surface_app::{CursorStyle, Key, Modifiers, View};
use surface_material::{IconSize, MaterialSymbol, Theme, VectorIcon};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use weave_desktop::{action, Action};
use weave_surface::desktop::{
    context_menu, context_menu_custom, menu_separator, place_menu, BannerSeverity, BannerView,
    Density, DesktopMenuItem, LayoutDirection, MenuAnchor, MenuAtOptions, SegmentedChoice,
    SegmentedControl,
};

use crate::inspector;
use crate::live::Live;
use crate::look::{
    DONE, ERROR, FONT_FAMILY, ON_SECONDARY_CONTAINER, ON_SURFACE, ON_SURFACE_VARIANT, OUTLINE,
    PRIMARY, RUNNING, SECONDARY_CONTAINER, SURFACE, SURFACE_HIGH, SURFACE_LOWEST, UI_FONT_FAMILY,
    WAITING, WARNING_CONTAINER,
};
use crate::sessions::Tab;
use crate::sort::SortOrder;
use crate::strip::{FADE, GAP};
use crate::terminal::ExitStatus;
use crate::{
    close_search, close_tab, close_tab_list, close_tab_menu, close_workspace_menu,
    close_workspace_sort_menu, dismiss_auto_nudge_notice, move_selected_workspace, move_tab_at,
    move_workspace_at, open_app_settings, open_quick_tab_picker, open_tab, open_tab_menu,
    open_workspace_menu, open_workspace_settings, open_workspace_settings_for, reopen_closed_tab,
    request_close_workspace, request_close_workspace_at, select, set_current_tab_sort,
    set_workspace_sort_action, start_again, step_search, telemetry_view, toggle_pin_tab,
    toggle_pin_workspace, toggle_workspace_console, toggle_workspace_sort_menu,
    update_search_query, Program, Rusterm, Session, Shared, Status, Ui, Workspace,
};

const SIDEBAR_WIDTH: f32 = 264.;
/// The width of the sidebar without the space at its sides.
pub(crate) const SIDEBAR_CONTENT: f32 = SIDEBAR_WIDTH - 2. * 12.;
const TOP_BAR_HEIGHT: f32 = 48.;
const TAB_BAR_HEIGHT: f32 = 40.;
const TAB_HEIGHT: f32 = 36.;
/// The space to the right of the tabs and the terminal.
const MARGIN: f32 = 8.;
const COUNT_WIDTH: f32 = 56.;
const COUNT_SORTED_WIDTH: f32 = 72.;
const NEW_TAB_SIZE: f32 = 32.;
const QUICK_TAB_SIZE: f32 = 28.;
const TAB_LIST_WIDTH: f32 = 280.;
const TAB_LIST_REOPEN_FOOTER_HEIGHT: f32 = 37.;
const TAB_MENU_WIDTH: f32 = 176.;
/// "Unpin workspace" with its symbol and its checkmark needs 225, so at this
/// width each entry stays on one line.
const WORKSPACE_MENU_WIDTH: f32 = 228.;
const WORKSPACE_SORT_MENU_WIDTH: f32 = 188.;
const TAB_ROW_HEIGHT: f32 = 36.;

fn menu_compact_padding() -> f32 {
    use weave_surface::desktop::tokens::components::menu as tok;
    dialog_theme().density.scale_padding(
        tok::CONTAINER_PADDING_BLOCK,
        tok::MIN_CONTAINER_PADDING_BLOCK,
    )
}

fn tab_list_sort_header_height() -> f32 {
    use weave_surface::desktop::tokens::components::segmented_button as tok;
    // Dense segmented face height + 2×5 dp exterior focus outset + 4 dp gap + 1 dp divider.
    const SEGMENTED_FOCUS_OUTSET: f32 = 5.;
    Density::Dense.scale_height(tok::HEIGHT, tok::MIN_VISUAL_HEIGHT)
        + 2. * SEGMENTED_FOCUS_OUTSET
        + 4.
        + 1.
}

pub(crate) type V = View<Action>;

/// A decorative icon of 16px. The ID only has to be unique.
pub(crate) fn icon(id: &str, artwork: &VectorIcon, color: Color) -> V {
    static THEME: OnceLock<Theme> = OnceLock::new();
    THEME
        .get_or_init(Theme::dark)
        .decorative_icon_with_color(id, artwork, IconSize::Dp16, color)
}

pub(crate) fn symbol(id: &str, symbol: MaterialSymbol, color: Color) -> V {
    icon(id, symbol.icon(), color)
}

/// How an agent / program looks: its Material Symbol icon and subtle distinct tint.
pub(crate) fn agent_look(program: Program) -> (MaterialSymbol, Color) {
    match program {
        Program::Claude => (MaterialSymbol::Star, Color(232, 145, 108, 255)),
        Program::Codex => (MaterialSymbol::Code, Color(82, 209, 138, 255)),
        Program::Agy => (MaterialSymbol::Bolt, Color(168, 139, 250, 255)),
        Program::Shell => (MaterialSymbol::Terminal, ON_SURFACE_VARIANT),
    }
}

/// How a status looks: its icon and color.
pub(crate) fn status_look(status: Status) -> (&'static VectorIcon, Color) {
    match status {
        Status::Failed => (MaterialSymbol::Error.icon(), ERROR),
        Status::Waiting => (MaterialSymbol::HourglassEmpty.icon(), WAITING),
        Status::Running => (MaterialSymbol::PlayArrow.icon(), RUNNING),
        Status::Done => (MaterialSymbol::CheckCircle.icon(), DONE),
        Status::Idle => (MaterialSymbol::Remove.icon(), OUTLINE),
    }
}

/// What a screen reader calls a tab: `usual`, or that it has not started.
pub(crate) fn spoken(session: &Session, usual: String) -> String {
    if session.not_started() {
        let agent = if session.has_claude_conversation() {
            "Claude"
        } else {
            "agy"
        };
        return format!("{}, {agent}, Not started", session.display_name());
    }
    usual
}

/// The color of a tab's name: dimmer while the tab has not started.
pub(crate) fn name_ink(session: &Session, ink: Color) -> Color {
    if session.not_started() {
        return ON_SURFACE_VARIANT;
    }
    ink
}

/// The icon, color and words for what a session does now.
pub(crate) fn state_of(
    session: &Session,
    tab: Option<&Tab>,
) -> (&'static VectorIcon, Color, String) {
    if session.not_started() {
        let moon = MaterialSymbol::DarkMode.icon();
        return (moon, OUTLINE, "Not started".to_owned());
    }
    let error = MaterialSymbol::Error.icon();
    if matches!(tab, Some(Tab::Failed(_))) {
        return (error, ERROR, "Failed to start".to_owned());
    }
    match session.exit {
        Some(ExitStatus::Code(0)) => {
            let (done, color) = status_look(Status::Done);
            (done, color, "Exited".to_owned())
        }
        Some(ExitStatus::Code(code)) => (error, ERROR, format!("Exited with code {code}")),
        Some(ExitStatus::Signal(signal)) => (error, ERROR, format!("Exited by signal {signal}")),
        None => {
            let (icon, color) = status_look(session.shown_status());
            let label = match (session.asking, session.forwarded_waiting) {
                (true, _) => "Waiting for your answer",
                (false, true) if session.has_independent_wait() => match session.block_kind {
                    Some(crate::terminal::BlockKind::Permission) => "Waiting for permission",
                    Some(crate::terminal::BlockKind::Auth) => "Waiting for sign-in",
                    _ => session.shown_status().label(),
                },
                (false, true) => "Waiting in console",
                (false, false) => session.shown_status().label(),
            };
            (icon, color, label.to_owned())
        }
    }
}

pub(crate) fn tab_of(session: &Session, ui: &Ui) -> Option<Tab> {
    ui.as_ref()?.tab(session.live?)
}

fn styled_text(content: &str, style: Style) -> V {
    View::new(Node::new(Role::Text, content).text(content).styled(style))
}

pub(crate) fn type_style(size: f32, color: Color, family: &str) -> Style {
    let line = match size {
        size if size >= 20. => 28.,
        size if size >= 14. => 20.,
        size if size >= 13. => 18.,
        _ => 16.,
    };
    Style::default()
        .font_family(surface::FontFamily::Named(family.to_owned()))
        .font_size(size)
        .line_height(line)
        .foreground(color)
}

pub(crate) fn text(content: &str, size: f32, color: Color) -> V {
    styled_text(content, type_style(size, color, UI_FONT_FAMILY))
}

/// A title: what the design draws in the medium weight.
pub(crate) fn medium(content: &str, size: f32, color: Color) -> V {
    styled_text(
        content,
        type_style(size, color, UI_FONT_FAMILY).font_weight(500),
    )
}

pub(crate) fn mono(content: &str, size: f32, color: Color) -> V {
    styled_text(content, type_style(size, color, FONT_FAMILY))
}

pub(crate) fn group(name: &str, style: Style, children: impl IntoIterator<Item = V>) -> V {
    View::new(Node::new(Role::Group, name).styled(style)).children(children)
}

/// A horizontal run of small items, centred on the cross axis.
pub(crate) fn inline(gap: f32, children: impl IntoIterator<Item = V>) -> V {
    group("", Style::row().gap(gap).align(Align::Center), children)
}

/// An empty box that takes the free space of its row or column.
pub(crate) fn spacer() -> V {
    group("", Style::default().grow(1.), [])
}

/// A fixed-width gap. `Style::padding` is the same on all four sides, so
/// side margins come from these.
pub(crate) fn pad(width: f32) -> V {
    group("", Style::default().width(Length::Px(width)), [])
}

/// A fixed-height gap.
pub(crate) fn gap(height: f32) -> V {
    group("", Style::default().height(Length::Px(height)), [])
}

/// A row of fixed height with side margins.
fn bar(name: &str, id: &str, height: f32, side: f32, children: impl IntoIterator<Item = V>) -> V {
    let style = Style::row().height(Length::Px(height)).align(Align::Center);
    View::new(Node::new(Role::Group, name).id(id).styled(style))
        .children([pad(side)].into_iter().chain(children).chain([pad(side)]))
}

/// A box with a name that takes presses.
pub(crate) fn control(
    id: &str,
    name: &str,
    style: Style,
    children: impl IntoIterator<Item = V>,
) -> V {
    View::new(crate::look::focusable(Role::Button, name, style).id(id))
        .children(children)
        .cursor(CursorStyle::Pointer)
}

pub(crate) fn icon_button(id: &str, name: &str, diameter: f32, artwork: MaterialSymbol) -> V {
    icon_button_colored(id, name, diameter, artwork, ON_SURFACE_VARIANT)
}

pub(crate) fn icon_button_colored(
    id: &str,
    name: &str,
    diameter: f32,
    artwork: MaterialSymbol,
    color: Color,
) -> V {
    let style = Style::row()
        .width(Length::Px(diameter))
        .height(Length::Px(diameter))
        .radius(diameter / 2.)
        .align(Align::Center)
        .justify(Align::Center)
        .foreground(color)
        .state_layer(ON_SURFACE);
    let art = symbol(&format!("{id}-symbol"), artwork, color);
    control(id, name, style, [art])
}

fn text_button(id: &str, label: &str, fill: Color, color: Color) -> V {
    let style = Style::row()
        .height(Length::Px(32.))
        .radius(16.)
        .align(Align::Center)
        .background(fill)
        .foreground(color)
        .state_layer(color);
    control(
        id,
        label,
        style,
        [pad(16.), medium(label, 13., color), pad(16.)],
    )
}

fn sessions_label(count: usize) -> String {
    match count {
        1 => "1 session".to_owned(),
        count => format!("{count} sessions"),
    }
}

pub fn window(app: &Rusterm, state: Shared, ui: &Ui) -> V {
    let _part = crate::slow_record::part("view");
    if let Some(sessions) = ui {
        sessions.show(app.shown_live());
    }
    if let Some(login) = crate::profile_view::login_view(app, state, ui) {
        return login;
    }
    // The body gives up height, so that a tall panel cannot push the
    // shortcut bar out of a low window.
    let body = Node::new(Role::Group, "")
        .styled(Style::row().grow(1.).clip(true))
        .shrink_to_fit_height();
    let body = View::new(body).children([sidebar(app, state, ui), main_area(app, state, ui)]);
    View::new(
        Node::new(Role::Window, crate::names::CLI)
            .id("window")
            .styled(
                Style::column()
                    .clip(true)
                    .background(SURFACE)
                    .foreground(ON_SURFACE),
            ),
    )
    .children(
        [top_bar(app, state, ui), body]
            .into_iter()
            .chain(overlay_inspector_layer(app, state, ui))
            .chain(dialog(app, state, ui))
            .chain(crate::dialog::app_settings_dialog(app, state, ui))
            .chain(crate::hive_view::dialog(app, state, ui))
            .chain(crate::profile_view::dialog_view(app, state, ui))
            .chain(crate::dialog::tab_settings_dialog(app, state, ui))
            .chain(crate::dialog::quit_dialog(app, state, ui))
            .chain(crate::dialog::restart_ask(app, state, ui))
            .chain(tab_list(app, state, ui))
            .chain(tab_context_menu(app, state, ui))
            .chain(workspace_sort_menu(app, state, ui))
            .chain(workspace_context_menu(app, state, ui))
            .chain(crate::picker::view(app, state, ui)),
    )
}

fn dialog_theme() -> &'static Theme {
    crate::dialog::theme()
}

fn dialog(app: &Rusterm, state: Shared, ui: &Ui) -> Option<V> {
    if let Some(form) = app.form.as_ref() {
        return crate::dialog::workspace_dialog(form, app.window, state, ui);
    }
    if let Some(picker) = app.quick_tab_picker.as_ref() {
        return crate::dialog::quick_tab_picker(picker, app, state, ui);
    }
    if let Some(index) = app.close_confirm {
        let workspace = app.workspaces.get(index)?;
        return crate::dialog::close_workspace_confirm(workspace, app.window, state, ui);
    }
    None
}

/// The round button that opens the "New workspace" dialog.
fn new_workspace_button(state: Shared, ui: &Ui) -> V {
    let style = Style::row()
        .width(Length::Px(36.))
        .height(Length::Px(36.))
        .radius(18.)
        .align(Align::Center)
        .justify(Align::Center)
        .background(SURFACE_HIGH)
        .foreground(ON_SURFACE)
        .state_layer(ON_SURFACE);
    let art = symbol("new-workspace-symbol", MaterialSymbol::Add, ON_SURFACE);
    let button = control("new-workspace", "New workspace", style, [art]);
    // Sample data has nothing to make a workspace from.
    match ui {
        Some(sessions) => {
            let sessions = Rc::clone(sessions);
            button.on_press(action(move || {
                crate::open_workspace_dialog(state, &sessions)
            }))
        }
        None => button,
    }
}

/// The window keeps the title bar of macOS, so this has no window controls.
fn top_bar(app: &Rusterm, state: Shared, ui: &Ui) -> V {
    let title = app.current().map_or(crate::names::CLI, |w| w.name.as_str());
    let mut left_items: Vec<V> = if let Some(current_ws) = app.current() {
        let can_move_up = app.can_move_workspace(app.selected, -1);
        let can_move_down = app.can_move_workspace(app.selected, 1);
        let settings = icon_button(
            "rename-workspace",
            "Workspace settings",
            24.,
            MaterialSymbol::Edit,
        )
        .on_press(open_workspace_settings(state, ui));
        let move_up = icon_button_colored(
            "move-workspace-up",
            "Move workspace up",
            24.,
            MaterialSymbol::KeyboardArrowUp,
            if can_move_up {
                ON_SURFACE_VARIANT
            } else {
                OUTLINE
            },
        )
        .on_press(move_selected_workspace(state, ui, -1));
        let move_down = icon_button_colored(
            "move-workspace-down",
            "Move workspace down",
            24.,
            MaterialSymbol::KeyboardArrowDown,
            if can_move_down {
                ON_SURFACE_VARIANT
            } else {
                OUTLINE
            },
        )
        .on_press(move_selected_workspace(state, ui, 1));
        let mut items = vec![
            medium(title, 14., ON_SURFACE),
            pad(4.),
            settings,
            move_up,
            move_down,
        ];
        if !current_ws.pinned {
            let close = icon_button(
                "close-workspace",
                "Close workspace",
                24.,
                MaterialSymbol::Close,
            )
            .on_press(request_close_workspace(state, ui));
            items.push(close);
        }
        items
    } else {
        vec![medium(title, 14., ON_SURFACE)]
    };
    if app.daemon_connected {
        let dot = group(
            "",
            Style::default()
                .width(Length::Px(6.))
                .height(Length::Px(6.))
                .radius(3.)
                .background(DONE),
            [],
        );
        let badge = View::new(
            Node::new(Role::Group, concat!(crate::names::daemon!(), " • live"))
                .id(concat!(crate::names::daemon!(), "-badge"))
                .styled(
                    Style::row()
                        .height(Length::Px(24.))
                        .radius(12.)
                        .gap(6.)
                        .align(Align::Center)
                        .background(SURFACE_HIGH),
                ),
        )
        .children([
            pad(8.),
            dot,
            mono(concat!(crate::names::daemon!(), " • live"), 11., DONE),
            pad(8.),
        ]);
        left_items.push(pad(6.));
        left_items.push(badge);
    }
    let left = inline(4., left_items);
    let mut right: Vec<V> = Vec::new();
    let failed_count = app.count(Status::Failed);
    if failed_count > 0 {
        let (art, color) = status_look(Status::Failed);
        let label = format!("{failed_count} failed");
        let style = Style::row()
            .height(Length::Px(32.))
            .radius(16.)
            .gap(6.)
            .align(Align::Center)
            .background(Color(147, 0, 10, 255));
        right.push(group(
            "",
            style,
            [
                pad(6.),
                icon("chip-failed", art, color),
                medium(&label, 12., ERROR),
                pad(6.),
            ],
        ));
    }
    right.extend(
        [
            (Status::Waiting, "waiting"),
            (Status::Running, "running"),
            (Status::Done, "done"),
        ]
        .map(|(status, word)| {
            let (art, color) = status_look(status);
            let label = format!("{} {word}", app.count(status));
            let style = Style::row()
                .height(Length::Px(32.))
                .radius(16.)
                .gap(6.)
                .align(Align::Center)
                .background(SURFACE_HIGH);
            group(
                "",
                style,
                [
                    pad(6.),
                    icon(&format!("chip-{word}"), art, color),
                    medium(&label, 12., ON_SURFACE),
                    pad(6.),
                ],
            )
        }),
    );
    right.push(telemetry_view::sys_capsule(app, state, ui));
    right.push(telemetry_view::top_capsule(app, state, ui));
    bar(
        "Title bar",
        "title-bar",
        TOP_BAR_HEIGHT,
        16.,
        [left, spacer(), inline(8., right)],
    )
}

fn sidebar(app: &Rusterm, state: Shared, ui: &Ui) -> V {
    let input = View::new(
        crate::look::focusable(
            Role::TextInput,
            "Filter workspaces",
            type_style(13., ON_SURFACE, UI_FONT_FAMILY)
                .height(Length::Px(24.))
                .grow(1.),
        )
        .id("workspace-filter")
        .shrink_to_fit_width()
        .text(app.filter.as_str()),
    )
    .on_press(action(move || {
        state.0.with(|rusterm| rusterm.filter_focused.set(true));
    }))
    .on_input(move |text| {
        crate::change(state.1, move |rusterm| {
            rusterm.filter_focused.set(true);
            rusterm.filter.clone_from(&text);
        })
    })
    .text_input_placeholder("Filter workspaces", ON_SURFACE_VARIANT)
    .center_single_line_text();
    let search = Node::new(Role::Group, "").shrink_to_fit_width().styled(
        Style::row()
            .grow(1.)
            .height(Length::Px(36.))
            .radius(18.)
            .gap(8.)
            .align(Align::Center)
            .background(SURFACE_HIGH)
            .clip(true),
    );
    let search = View::new(search).children([
        pad(4.),
        symbol("filter-symbol", MaterialSymbol::Search, ON_SURFACE_VARIANT),
        input,
        pad(4.),
    ]);

    let sort_btn = icon_button_colored(
        "workspace-sort",
        "Sort workspaces",
        32.,
        MaterialSymbol::Sort,
        if app.workspace_sort != SortOrder::Manual {
            PRIMARY
        } else {
            ON_SURFACE_VARIANT
        },
    )
    .on_press(toggle_workspace_sort_menu(state));

    let top = group(
        "",
        Style::row().gap(6.).align(Align::Center),
        [search, sort_btn, new_workspace_button(state, ui)],
    );

    let visible = app.visible();
    let rows: Vec<V> = if visible.is_empty() {
        vec![text("No workspace matches.", 12., ON_SURFACE_VARIANT)]
    } else {
        let mut pinned_rows = Vec::new();
        let mut unpinned_rows = Vec::new();
        for index in visible {
            let selected = index == app.selected;
            let row = workspace_row(
                app.profile.compact,
                index,
                &app.workspaces[index],
                selected,
                state,
                ui,
            );
            if app.workspaces[index].pinned {
                pinned_rows.push(row);
            } else {
                unpinned_rows.push(row);
            }
        }
        let mut out = Vec::with_capacity(pinned_rows.len() + unpinned_rows.len() + 1);
        let has_both = !pinned_rows.is_empty() && !unpinned_rows.is_empty();
        out.extend(pinned_rows);
        if has_both {
            out.push(pinned_workspaces_divider());
        }
        out.extend(unpinned_rows);
        out
    };
    // The scroll viewport, never its contents, participates in window layout.
    let list = View::new(
        Node::new(Role::Group, "Workspace list")
            .id("workspace-list")
            .shrink_to_fit_height()
            .styled(Style::column().height(Length::Px(0.)).grow(1.).clip(true)),
    )
    .children([group(
        "",
        Style::column().gap(if app.profile.compact { 2. } else { 4. }),
        rows,
    )])
    .vertical_touch_scroll()
    .accessibility_scroll_pages();
    let settings_bg = if app.app_settings_open {
        SECONDARY_CONTAINER
    } else {
        Color(0, 0, 0, 0)
    };
    let settings_fg = if app.app_settings_open {
        ON_SECONDARY_CONTAINER
    } else {
        ON_SURFACE_VARIANT
    };
    let settings_btn = control(
        "app-settings-button",
        "App settings",
        Style::row()
            .height(Length::Px(36.))
            .radius(10.)
            .gap(8.)
            .align(Align::Center)
            .background(settings_bg)
            .foreground(settings_fg)
            .state_layer(ON_SURFACE),
        [
            pad(10.),
            symbol("app-settings-icon", MaterialSymbol::Settings, settings_fg),
            medium("Settings", 12., settings_fg),
            spacer(),
            mono("⌘,", 11., ON_SURFACE_VARIANT),
            pad(10.),
        ],
    )
    .on_press(open_app_settings(state, ui));
    let pipelines = control(
        "hive-button",
        "Pipelines",
        Style::row()
            .height(Length::Px(36.))
            .radius(10.)
            .gap(8.)
            .align(Align::Center)
            .foreground(ON_SURFACE_VARIANT)
            .state_layer(ON_SURFACE),
        [
            pad(10.),
            symbol("hive-icon", MaterialSymbol::CallSplit, ON_SURFACE_VARIANT),
            medium("Pipelines", 12., ON_SURFACE_VARIANT),
            spacer(),
            pad(10.),
        ],
    )
    .on_press(crate::hive_view::open(state, false));
    let mut rows = vec![
        gap(4.),
        crate::profile_view::switcher(app, state, ui),
        gap(6.),
        top,
        gap(8.),
        list,
    ];
    if crate::hive::enabled() {
        rows.push(pipelines);
    }
    rows.extend([settings_btn, gap(8.)]);
    // Without the shrink, one row that is too wide would widen all of them.
    let column = Node::new(Role::Group, "")
        .shrink_to_fit_width()
        .styled(Style::column().grow(1.).clip(true));
    let column = View::new(column).children(rows);
    View::new(
        Node::new(Role::Navigation, "Workspaces")
            .id("sidebar")
            .styled(Style::row().width(Length::Px(SIDEBAR_WIDTH)).clip(true)),
    )
    .children([pad(12.), column, pad(12.)])
}

fn pinned_workspaces_divider() -> V {
    let line = View::new(
        Node::new(Role::Group, "")
            .id("pinned-workspaces-divider")
            .styled(
                Style::default()
                    .grow(1.)
                    .height(Length::Px(1.))
                    .background(Color(255, 255, 255, 36)),
            ),
    );
    group(
        "",
        Style::row().height(Length::Px(9.)).align(Align::Center),
        [pad(8.), line, pad(8.)],
    )
}

/// The states that a workspace row counts, in its order.
const STATES: [Status; 4] = [
    Status::Failed,
    Status::Waiting,
    Status::Running,
    Status::Done,
];

fn workspace_row(
    compact: bool,
    index: usize,
    workspace: &Workspace,
    selected: bool,
    state: Shared,
    ui: &Ui,
) -> V {
    let (name_color, count_color) = if selected {
        (ON_SECONDARY_CONTAINER, ON_SECONDARY_CONTAINER)
    } else {
        (ON_SURFACE, ON_SURFACE_VARIANT)
    };
    let sessions = workspace.sessions.len();
    // What the row has beside the names: the space at its ends and the gaps,
    // then the numbers, which are always complete. A digit is less than 7px.
    let digits = |count: usize| 7. * count.to_string().len() as f32;
    let counts = STATES
        .map(|status| workspace.count(status))
        .into_iter()
        .filter(|count| *count > 0);
    let taken = counts
        .map(|count| 16. + digits(count))
        .reduce(|sum, one| sum + 8. + one)
        .unwrap_or(20.);
    let mut room = SIDEBAR_CONTENT - 2. * 8. - 3. * 8. - taken;
    if compact {
        room -= digits(sessions) + 6.;
    }
    let pin = workspace.pinned.then(|| {
        let color = if selected {
            ON_SECONDARY_CONTAINER
        } else {
            PRIMARY
        };
        let id = format!("workspace-{index}-pin");
        symbol(&id, MaterialSymbol::Bookmark, color)
    });
    let name_room = room - if pin.is_some() { 16. + 4. } else { 0. };
    let name = medium(
        &inspector::fitted(&workspace.name, name_room, 13.),
        13.,
        name_color,
    );
    let title_row = match pin {
        Some(pin) => inline(4., [pin, name]),
        None => name,
    };
    let (label, style, lines) = if compact {
        let style = Style::row().align(Align::Center);
        (workspace.name.as_str(), style, vec![title_row])
    } else {
        let count = inspector::fitted(&sessions_label(sessions), room, 11.);
        let lines = vec![title_row, text(&count, 11., count_color)];
        ("", Style::column().justify(Align::Center), lines)
    };
    let names = View::new(
        Node::new(Role::Group, label)
            .shrink_to_fit_width()
            .styled(style.grow(1.).clip(true)),
    )
    .children(lines);
    let counters: Vec<V> = STATES
        .into_iter()
        .filter_map(|status| {
            let count = workspace.count(status);
            let (art, color) = status_look(status);
            let id = format!("workspace-{index}-{}", status.label());
            (count > 0).then(|| {
                inline(
                    0.,
                    [
                        icon(&id, art, color),
                        medium(&count.to_string(), 11., color),
                    ],
                )
            })
        })
        .collect();
    let summary = if counters.is_empty() {
        text("idle", 11., OUTLINE)
    } else {
        inline(8., counters)
    };
    let summary = if compact {
        inline(6., [mono(&sessions.to_string(), 11., count_color), summary])
    } else {
        summary
    };
    let mut style = Style::row()
        .height(Length::Px(if compact { 32. } else { 50. }))
        .radius(25.)
        .gap(8.)
        .align(Align::Center)
        .state_layer(ON_SURFACE);
    if selected {
        style = style.background(SECONDARY_CONTAINER);
    }
    let set_state = state.1;
    control(
        &format!("workspace-{index}"),
        &workspace.name,
        style,
        [pad(8.), names, summary, pad(8.)],
    )
    .on_press(select(state.1, ui, move |rusterm| {
        rusterm.select_workspace(index)
    }))
    .on_context_menu(move |pt| open_workspace_menu(set_state, index, (pt.x, pt.y)))
}

/// Popover menu for choosing the sidebar workspace sort order (`#workspace-sort-menu`).
fn workspace_sort_menu(app: &Rusterm, state: Shared, ui: &Ui) -> Option<V> {
    if !app.workspace_sort_menu {
        return None;
    }
    let ids: Vec<(SortOrder, String)> = SortOrder::ALL
        .into_iter()
        .map(|order| (order, format!("workspace-sort-{}", order.as_str())))
        .collect();
    let entries = ids.iter().map(|(order, id)| {
        DesktopMenuItem::new(
            id.as_str(),
            order.label(),
            set_workspace_sort_action(state, ui, *order),
        )
        .checked(app.workspace_sort == *order)
        .into_entry()
    });
    let left = (SIDEBAR_WIDTH - WORKSPACE_SORT_MENU_WIDTH - 12.).max(MARGIN);
    let anchor_y = TOP_BAR_HEIGHT + 82.;
    let options = MenuAtOptions::new("workspace-sort-menu", "Sort workspaces", (left, anchor_y))
        .with_viewport(app.window.0, app.window.1)
        .with_preferred_width(WORKSPACE_SORT_MENU_WIDTH);
    let menu = context_menu(
        dialog_theme(),
        options,
        entries,
        close_workspace_sort_menu(state, ui),
    );
    Some(menu.modal_initial_focus(format!("workspace-sort-{}", app.workspace_sort.as_str())))
}

/// Right-click context menu for a workspace row (`#workspace-menu`).
fn workspace_context_menu(app: &Rusterm, state: Shared, ui: &Ui) -> Option<V> {
    let menu_state = app.workspace_menu?;
    let workspace = app.workspaces.get(menu_state.index)?;
    let index = menu_state.index;

    let pin_label = if workspace.pinned {
        "Unpin workspace"
    } else {
        "Pin workspace"
    };
    let can_move_up = app.can_move_workspace(index, -1);
    let can_move_down = app.can_move_workspace(index, 1);

    let mut entries = vec![
        DesktopMenuItem::new(
            "workspace-menu-pin",
            pin_label,
            toggle_pin_workspace(state, ui, index),
        )
        .leading_symbol(MaterialSymbol::Bookmark)
        .checked(workspace.pinned)
        .into_entry(),
        DesktopMenuItem::new(
            "workspace-menu-settings",
            "Workspace settings",
            open_workspace_settings_for(state, ui, Some(index)),
        )
        .leading_symbol(MaterialSymbol::Edit)
        .into_entry(),
        DesktopMenuItem::new(
            "workspace-menu-move-up",
            "Move up",
            move_workspace_at(state, ui, index, -1),
        )
        .leading_symbol(MaterialSymbol::KeyboardArrowUp)
        .disabled(!can_move_up)
        .into_entry(),
        DesktopMenuItem::new(
            "workspace-menu-move-down",
            "Move down",
            move_workspace_at(state, ui, index, 1),
        )
        .leading_symbol(MaterialSymbol::KeyboardArrowDown)
        .disabled(!can_move_down)
        .into_entry(),
    ];
    if !workspace.pinned {
        entries.push(menu_separator("workspace-menu-sep"));
        entries.push(
            DesktopMenuItem::new(
                "workspace-menu-close",
                "Close workspace",
                request_close_workspace_at(state, ui, Some(index)),
            )
            .leading_symbol(MaterialSymbol::Close)
            .into_entry(),
        );
    }

    let options = MenuAtOptions::new("workspace-menu", "Workspace actions", menu_state.position)
        .with_viewport(app.window.0, app.window.1)
        .with_preferred_width(WORKSPACE_MENU_WIDTH);
    Some(context_menu(
        dialog_theme(),
        options,
        entries,
        close_workspace_menu(state, ui),
    ))
}

fn main_area(app: &Rusterm, state: Shared, ui: &Ui) -> V {
    let mut children = Vec::new();
    crate::two_tabs::forget_dismissals(app);
    match app.current() {
        Some(workspace) => {
            children.push(tab_bar(app, workspace, state, ui));
            children.extend(crate::dialog::update_notice(app, state, ui));
            children.extend(crate::dialog::restart_error(app, state));
            match workspace.current() {
                Some(session) => {
                    let mut body = vec![context_row(app, session, state, ui)];
                    if app.telemetry_open {
                        body.push(telemetry_view::panel(app, state, ui));
                        body.push(gap(4.));
                    } else {
                        if app.search_open {
                            body.extend(terminal_search_bar(app, state, ui));
                        }
                        body.extend(terminal_area(workspace.selected, session, state, ui));
                    }
                    if app.inspector_shown() && !app.inspector_overlay() {
                        children.push(beside_inspector(app, session, body, state, ui));
                    } else {
                        children.extend(body);
                    }
                }
                None => children.push(text(
                    "This workspace has no session.",
                    13.,
                    ON_SURFACE_VARIANT,
                )),
            }
        }
        None => children.push(crate::profile_view::empty(app, state, ui)),
    }
    children.push(shortcut_bar(app, ui));
    // A child keeps its natural width unless it is told to shrink. Without
    // this, many tabs would widen the terminal beyond the window.
    let column = Node::new(Role::Group, "")
        .styled(Style::column().grow(1.).clip(true))
        .shrink_to_fit_width()
        .shrink_to_fit_height();
    let main = Node::new(Role::Group, "Sessions")
        .id("main")
        .styled(Style::row().grow(1.).clip(true))
        .shrink_to_fit_width()
        .shrink_to_fit_height();
    View::new(main).children([View::new(column).children(children), pad(MARGIN)])
}

/// Temporary narrow Inspector mounted at the `#window` layer so it can use
/// the full viewport width (`min(320, viewport - 24)`) without being clipped
/// by `#main` to the right of the sidebar, while staying below dialogs/menus.
fn overlay_inspector_layer(app: &Rusterm, state: Shared, ui: &Ui) -> Option<V> {
    if !app.inspector_overlay() {
        return None;
    }
    let session = app.current()?.current()?;
    let overlay_w = inspector::panel_width(app.window.0, false);
    // `tab_index(-1)` keeps the overlay out of Tab order while making its
    // background intercept hits so clicks cannot pass through to `#sidebar`
    // or tabs behind it. Inner controls still hit first as descendants.
    let panel = Node::new(Role::Group, "")
        .id("inspector-overlay-background")
        .tab_index(-1)
        .styled(
            Style::column()
                .absolute(Insets {
                    left: Length::Auto,
                    right: Length::Px(MARGIN),
                    top: Length::Px(TOP_BAR_HEIGHT + TAB_BAR_HEIGHT),
                    bottom: Length::Px(32. + 4.),
                })
                .width(Length::Px(overlay_w)),
        )
        .shrink_to_fit_height();
    Some(View::new(panel).children([inspector::panel(app, session, state, ui)]))
}

/// The context row and the terminal with the Inspector at their right. Its
/// top is at the level of the context row.
fn beside_inspector(app: &Rusterm, session: &Session, body: Vec<V>, state: Shared, ui: &Ui) -> V {
    let column = Node::new(Role::Group, "")
        .styled(Style::column().grow(1.).clip(true))
        .shrink_to_fit_width();
    let panel = Node::new(Role::Group, "")
        .styled(Style::column().width(Length::Px(inspector::WIDTH)))
        .shrink_to_fit_height();
    let panel = View::new(panel).children([inspector::panel(app, session, state, ui), gap(4.)]);
    let row = Node::new(Role::Group, "")
        .styled(Style::row().grow(1.).clip(true))
        .shrink_to_fit_height();
    View::new(row).children([
        View::new(column).children(body),
        pad(inspector::SPACE),
        panel,
    ])
}

/// A block above the terminal pane or the pane itself, 8px from the sides.
fn inset(style: Style, child: V) -> V {
    group("", style, [pad(8.), child, pad(8.)])
}

/// Compact terminal search bar (`⌘F`) shown above the terminal pane.
fn terminal_search_bar(app: &Rusterm, state: Shared, ui: &Ui) -> [V; 2] {
    let input_ui = ui.clone();
    let key_ui = ui.clone();
    let press_ui = ui.clone();
    let input = View::new(
        crate::look::focusable(
            Role::TextInput,
            "Find in terminal",
            type_style(13., ON_SURFACE, UI_FONT_FAMILY)
                .height(Length::Px(24.))
                .grow(1.),
        )
        .id("terminal-search-input")
        .text(app.search_query.as_str()),
    )
    .on_press(action(move || {
        if let Some(sessions) = &press_ui {
            sessions.start_has_keyboard.set(false);
        }
    }))
    .on_input(move |text| {
        let ui = input_ui.clone();
        action(move || update_search_query(state, &ui, text.clone()))
    })
    .on_key(move |press| match (&press.key, press.modifiers) {
        (Key::Enter, modifiers) if modifiers == Modifiers::default() => {
            Some(step_search(state, &key_ui, true))
        }
        (Key::Enter, modifiers)
            if modifiers
                == Modifiers {
                    shift: true,
                    ..Modifiers::default()
                } =>
        {
            Some(step_search(state, &key_ui, false))
        }
        (Key::Escape, modifiers) if modifiers == Modifiers::default() => {
            if state.0.with(Rusterm::has_active_section_drag) {
                Some(action(move || state.1.update(Rusterm::cancel_section_drag)))
            } else {
                Some(close_search(state, &key_ui))
            }
        }
        _ => None,
    })
    .text_input_placeholder("Find in terminal", ON_SURFACE_VARIANT)
    .center_single_line_text();

    let count_text = format!("{} / {}", app.search_match.0, app.search_match.1);
    let count = View::new(
        Node::new(Role::Text, &count_text)
            .id("terminal-search-count")
            .text(&count_text)
            .styled(type_style(12., ON_SURFACE_VARIANT, FONT_FAMILY)),
    );
    let prev = icon_button(
        "terminal-search-prev",
        "Previous match",
        28.,
        MaterialSymbol::KeyboardArrowUp,
    )
    .on_press(step_search(state, ui, false));
    let next = icon_button(
        "terminal-search-next",
        "Next match",
        28.,
        MaterialSymbol::KeyboardArrowDown,
    )
    .on_press(step_search(state, ui, true));
    let close = icon_button(
        "terminal-search-close",
        "Close search",
        28.,
        MaterialSymbol::Close,
    )
    .on_press(close_search(state, ui));

    let style = Style::row()
        .grow(1.)
        .height(Length::Px(36.))
        .radius(12.)
        .gap(6.)
        .align(Align::Center)
        .background(SURFACE_HIGH);
    let bar_node = View::new(
        Node::new(Role::Group, "Find in terminal")
            .id("terminal-search-bar")
            .styled(style),
    )
    .children([
        pad(4.),
        symbol(
            "terminal-search-symbol",
            MaterialSymbol::Search,
            ON_SURFACE_VARIANT,
        ),
        input,
        count,
        prev,
        next,
        close,
        pad(2.),
    ]);
    [inset(Style::row(), bar_node), gap(6.)]
}

/// The terminal of a session, with what has to be said about its shell.
fn terminal_area(index: usize, session: &Session, state: Shared, ui: &Ui) -> Vec<V> {
    let pane = |child: V| {
        let style = Style::row().grow(1.).clip(true);
        [inset(style, child), gap(4.)]
    };
    if session.starting.is_some() {
        return pane(starting(session, state, ui)).into();
    }
    match tab_of(session, ui) {
        Some(Tab::Running { live, fallback }) => {
            let mut parts = Vec::new();
            let id = session.live;
            if let (Some(shell), Some(id), false) = (fallback, id, session.fallback_dismissed) {
                let message = format!(
                    "rush was not found in the app, at ~/.local/bin/rush or on PATH. This tab uses {}.",
                    shell.display()
                );
                let banner = BannerView::new("shell-fallback", &message)
                    .severity(BannerSeverity::Warning)
                    .symbol(MaterialSymbol::Warning)
                    .dismiss_label("Dismiss notice")
                    .on_dismiss(select(state.1, ui, move |rusterm| {
                        if let Some(session) = rusterm.live_session(id) {
                            session.fallback_dismissed = true;
                        }
                    }))
                    .build(dialog_theme());
                parts.extend(banner_inset(banner));
            }
            if let (Some(exit), Some(id), false) = (session.exit, id, session.exit_dismissed) {
                let (severity, sym, message) = match exit {
                    ExitStatus::Code(0) => (
                        BannerSeverity::Info,
                        MaterialSymbol::Info,
                        "The shell ended.".to_owned(),
                    ),
                    ExitStatus::Code(code) => (
                        BannerSeverity::Error,
                        MaterialSymbol::Error,
                        format!("The shell ended with code {code}."),
                    ),
                    ExitStatus::Signal(signal) => (
                        BannerSeverity::Error,
                        MaterialSymbol::Error,
                        format!("The shell ended by signal {signal}."),
                    ),
                };
                let banner = BannerView::new("shell-exit", &message)
                    .severity(severity)
                    .symbol(sym)
                    .action("start-again", "Start again", start_again(state, ui, id))
                    .dismiss_label("Dismiss notice")
                    .on_dismiss(select(state.1, ui, move |rusterm| {
                        if let Some(session) = rusterm.live_session(id) {
                            session.exit_dismissed = true;
                        }
                    }))
                    .build(dialog_theme());
                parts.extend(banner_inset(banner));
            }
            if session.shown_status() == Status::Failed && session.exit.is_none() {
                let banner = BannerView::new(
                    "agent-error",
                    "Agent reported error via OSC 7501 · Included in ⌘J attention cycle",
                )
                .severity(BannerSeverity::Error)
                .symbol(MaterialSymbol::Error)
                .build(dialog_theme());
                parts.extend(banner_inset(banner));
            }
            if let Some(strip) = auto_nudge_strip(session, state, ui) {
                parts.extend(strip);
            }
            let notice = state.0.with(|rusterm| {
                crate::resume_notice::view(rusterm, session, state, ui)
                    .or_else(|| crate::two_tabs::view(rusterm, session, state, ui))
            });
            parts.extend(notice.into_iter().flatten());
            let body = Live::view_with_escape(
                &live,
                session.tty_parent.is_none(),
                move || {
                    state.0.with(|rusterm| rusterm.filter_focused.set(false));
                },
                move || {
                    state
                        .0
                        .with(Rusterm::has_active_section_drag)
                        .then(|| action(move || state.1.update(Rusterm::cancel_section_drag)))
                },
            );
            parts.extend(pane(body));
            if let Some(sessions) = ui.as_ref().filter(|_| live.has_start_field()) {
                parts.push(crate::typed_ahead::field_view(sessions, &session.tab_id));
            }
            parts
        }
        Some(Tab::Failed(error)) => pane(failed(index, session.live, &error, state, ui)).into(),
        None => {
            let mut parts = Vec::new();
            if let Some(strip) = auto_nudge_strip(session, state, ui) {
                parts.extend(strip);
            }
            parts.extend(pane(placeholder(session)));
            parts
        }
    }
}

/// Wraps a full-width MD3 `BannerView` inside Rusterm's 8px horizontal inset
/// above the terminal pane so `width: 100%` never overflows the side margins.
pub(crate) fn banner_inset(banner: V) -> [V; 2] {
    let wrap = View::new(
        Node::new(Role::Group, "")
            .styled(Style::column().grow(1.))
            .shrink_to_fit_width(),
    )
    .children([banner]);
    [inset(Style::row(), wrap), gap(8.)]
}

/// MD3 Compact inline auto-nudge banner (Stitch Screen `8aa7466daae548b5a076f6df17113f1a`):
/// displays `Auto-nudged → AskUserQuestion (1.5s) · anti-loop 1/1` with `MaterialSymbol::Bolt`
/// and dismiss `×` (`#auto-nudge-dismiss`) inside `#auto-nudge-strip`.
fn auto_nudge_strip(session: &Session, state: Shared, ui: &Ui) -> Option<[V; 2]> {
    let notice = session.auto_nudge_notice.as_ref()?;
    let shown = crate::judge_view::notice(notice, state, ui);
    let name = shown.0.clone();
    let banner = match shown.3 {
        Some(_) => crate::judge_view::wrapped(shown, dismiss_auto_nudge_notice(state)),
        None => plain_notice(shown, state),
    };
    let strip = View::new(
        Node::new(Role::Group, &name)
            .id("auto-nudge-strip")
            .styled(Style::column().grow(1.))
            .shrink_to_fit_width(),
    )
    .children([banner]);
    Some([inset(Style::row(), strip), gap(8.)])
}

fn plain_notice((message, severity, symbol, _): crate::judge_view::Strip, state: Shared) -> V {
    BannerView::new("auto-nudge", &message)
        .severity(severity)
        .symbol(symbol)
        .dismiss_label("Dismiss auto-nudge notice")
        .on_dismiss(dismiss_auto_nudge_notice(state))
        .build(dialog_theme())
}

/// The look of the terminal pane where there is no terminal.
fn pane_style() -> Style {
    Style::column()
        .grow(1.)
        .radius(16.)
        .clip(true)
        .background(SURFACE_LOWEST)
}

/// Stands where the shell did not start, with the reason.
fn failed(
    index: usize,
    id: Option<crate::live::SessionId>,
    error: &str,
    state: Shared,
    ui: &Ui,
) -> V {
    let mut again = text_button(
        "try-again",
        "Try again",
        SECONDARY_CONTAINER,
        ON_SECONDARY_CONTAINER,
    );
    if let Some(id) = id {
        again = again.on_press(start_again(state, ui, id));
    }
    let close = text_button(
        "failed-close",
        "Close tab",
        Color::TRANSPARENT,
        ON_SURFACE_VARIANT,
    )
    .on_press(close_tab(state, ui, Some(index)));
    let block = group(
        "",
        Style::column().width(Length::Px(480.)).gap(8.),
        [
            symbol("failed-symbol", MaterialSymbol::Error, ERROR),
            medium("The shell did not start", 14., ON_SURFACE),
            text(error, 13., ON_SURFACE_VARIANT),
            gap(8.),
            inline(8., [again, close]),
        ],
    );
    let middle = group("", Style::row().justify(Align::Center), [block]);
    View::new(
        Node::new(Role::Group, "Terminal")
            .id("terminal")
            .styled(pane_style().justify(Align::Center)),
    )
    .children([middle])
}

/// Stands in the terminal area until the first screen of a tab that starts.
fn starting(session: &Session, state: Shared, ui: &Ui) -> V {
    let mut lines = vec![text("Starting this tab…", 14., ON_SURFACE)];
    // With one of each, which is resumed is known only once the files of both
    // were looked at.
    let waits_for_agy = session.waiting_agy().is_some();
    let checked = session.starting.is_some_and(|start| start.checked);
    let agy = session.asked_agy() || waits_for_agy && !session.has_claude_conversation();
    let claude = session.claude_session_id.is_some() && (!waits_for_agy || checked);
    let what = match () {
        () if agy => Some("Its saved agy conversation is resumed."),
        () if claude => Some("Its saved Claude conversation is resumed."),
        () => None,
    };
    lines.extend(what.map(|what| text(what, 12., ON_SURFACE_VARIANT)));
    let middle = Style::column().gap(4.).align(Align::Center);
    let pane = pane_style().align(Align::Center).justify(Align::Center);
    let mut children = vec![group("", middle, lines)];
    // A tab that resumes a conversation takes no keys.
    if let Some(sessions) = ui.as_ref().filter(|_| !session.has_conversation()) {
        let of = Rc::clone(sessions);
        let press = action(move || {
            state.0.with(|rusterm| rusterm.filter_focused.set(false));
            of.focus(None);
        });
        children.extend(crate::typed_ahead::keys_view(
            sessions,
            &session.tab_id,
            press,
        ));
    }
    View::new(
        Node::new(Role::Group, "Terminal")
            .id("terminal")
            .styled(pane),
    )
    .children(children)
}

/// Stands where a sample session has no terminal.
fn placeholder(session: &Session) -> V {
    let command = format!("{} in {}", session.program.label(), session.folder);
    View::new(
        Node::new(Role::Group, "Terminal")
            .id("terminal")
            .styled(pane_style().padding(16.).gap(4.)),
    )
    .children([
        mono(&command, 13., ON_SURFACE),
        mono(
            "The terminal view is not implemented yet.",
            13.,
            ON_SURFACE_VARIANT,
        ),
    ])
}

fn tab_bar(app: &Rusterm, workspace: &Workspace, state: Shared, ui: &Ui) -> V {
    let count = workspace.sessions.len();
    let pinned_count = workspace.pinned_count();
    let unpinned_count = count.saturating_sub(pinned_count);
    let mut children = vec![pad(2.)];
    if pinned_count > 0 {
        children.push(pinned_tab_strip(app, workspace, pinned_count, state, ui));
        if unpinned_count > 0 {
            children.push(pinned_divider());
        }
    }
    if unpinned_count > 0 || pinned_count == 0 {
        children.push(tab_strip(app, workspace, pinned_count, state, ui));
    }
    if count > 0 {
        children.push(count_button(count, workspace.tab_sort, state));
    }
    let mut add = icon_button("new-session", "New tab", NEW_TAB_SIZE, MaterialSymbol::Add)
        .on_press(open_tab(state, ui));
    if !app.profile.native() {
        add = add.on_context_menu(move |_| {
            crate::profile_view::open(state, crate::profile_view::Page::Tab)
        });
    }
    children.push(add);
    children.push(
        icon_button(
            "quick-open-tab",
            "Quick open tab",
            QUICK_TAB_SIZE,
            MaterialSymbol::ArrowDropDown,
        )
        .on_press(open_quick_tab_picker(state, ui)),
    );
    group(
        "",
        Style::row()
            .height(Length::Px(TAB_BAR_HEIGHT))
            .gap(GAP)
            .align(Align::Center),
        children,
    )
}

/// Pinned tabs fixed to the left of `#tabs`, outside the horizontal scroll container.
fn pinned_tab_strip(
    app: &Rusterm,
    workspace: &Workspace,
    pinned_count: usize,
    state: Shared,
    ui: &Ui,
) -> V {
    let tabs = workspace
        .sessions
        .iter()
        .enumerate()
        .take(pinned_count)
        .map(|(index, session)| {
            let selected = index == workspace.selected;
            tab(app, index, session, selected, state, ui)
        });
    let node = Node::new(Role::TabList, "Pinned sessions")
        .id("pinned-tabs")
        .styled(
            Style::row()
                .height(Length::Px(TAB_HEIGHT))
                .gap(GAP)
                .align(Align::Center),
        );
    View::new(node).children(tabs)
}

/// Subtle vertical divider between `#pinned-tabs` and `#tabs`.
fn pinned_divider() -> V {
    View::new(
        Node::new(Role::Group, "").id("pinned-tabs-divider").styled(
            Style::default()
                .width(Length::Px(1.))
                .height(Length::Px(20.))
                .background(Color(255, 255, 255, 36)),
        ),
    )
}

/// The unpinned tabs, scrolled horizontally by Surface with native edge fades.
fn tab_strip(
    app: &Rusterm,
    workspace: &Workspace,
    pinned_count: usize,
    state: Shared,
    ui: &Ui,
) -> V {
    let tabs = workspace
        .sessions
        .iter()
        .enumerate()
        .skip(pinned_count)
        .map(|(index, session)| {
            let selected = index == workspace.selected;
            tab(app, index, session, selected, state, ui)
        });
    let row = Style::row().height(Length::Px(TAB_HEIGHT)).gap(GAP);
    let (left, right) = app.strip_fade;
    let mut node = Node::new(Role::TabList, "Sessions")
        .id("tabs")
        .shrink_to_fit_width()
        .styled(
            Style::row()
                .height(Length::Px(TAB_BAR_HEIGHT))
                .align(Align::Center)
                .clip(true),
        );
    if left || right {
        node = node.edge_fade(EdgeFade::horizontal(
            if left { FADE } else { 0. },
            if right { FADE } else { 0. },
        ));
    }
    let strip_ctl = app.strip_ctl.clone();
    View::new(node)
        .children([group("", row, tabs)])
        .on_scroll_input(move |input| {
            let delta = input.delta;
            let strip_ctl = strip_ctl.clone();
            Some(action(move || {
                strip_ctl.wheel(delta);
            }))
        })
}

/// Stays at the end of the strip, and opens the list of all tabs.
fn count_button(count: usize, tab_sort: SortOrder, (_, set_state): Shared) -> V {
    let sorted = tab_sort != SortOrder::Manual;
    let width = if sorted {
        COUNT_SORTED_WIDTH
    } else {
        COUNT_WIDTH
    };
    let style = Style::row()
        .width(Length::Px(width))
        .height(Length::Px(NEW_TAB_SIZE))
        .radius(16.)
        .gap(2.)
        .align(Align::Center)
        .justify(Align::Center)
        .background(SURFACE_HIGH)
        .state_layer(ON_SURFACE);
    let mut parts = Vec::with_capacity(3);
    if sorted {
        parts.push(symbol("tab-count-sort", MaterialSymbol::Sort, PRIMARY));
    }
    parts.push(medium(&count.to_string(), 12., ON_SURFACE));
    parts.push(symbol(
        "tab-count-symbol",
        MaterialSymbol::ExpandMore,
        ON_SURFACE_VARIANT,
    ));
    control("tab-count", &format!("All tabs, {count}"), style, parts).on_press(action(move || {
        set_state.update(|rusterm| {
            rusterm.tab_menu = None;
            rusterm.workspace_menu = None;
            rusterm.workspace_sort_menu = false;
            rusterm.tab_list = true;
        })
    }))
}

/// Compact MD3 segmented sort order switcher rendered at the top of `#tab-list`.
fn tab_list_sort_header(active: SortOrder, width: f32, state: Shared) -> V {
    let ids: Vec<(SortOrder, String)> = SortOrder::ALL
        .into_iter()
        .map(|order| (order, format!("tab-sort-{}", order.as_str())))
        .collect();
    let selected_id = format!("tab-sort-{}", active.as_str());
    let choices = ids.iter().map(|(order, id)| {
        SegmentedChoice::new(
            id.as_str(),
            order.short_label(),
            set_current_tab_sort(state, *order),
        )
    });
    let bar = SegmentedControl::new("tab-sort-bar", "Tab sort")
        .width(width)
        .density(Density::Dense)
        .text_scale(0.8)
        .show_selected_icon(false)
        .single_line_labels(true)
        .choices(choices)
        .single(dialog_theme(), &selected_id)
        .unwrap_or_else(|| group("", Style::row(), []));
    let divider = group(
        "",
        Style::default()
            .height(Length::Px(1.))
            .background(Color(255, 255, 255, 24)),
        [],
    );
    group("", Style::column().gap(4.), [bar, divider])
}

/// Compact footer action row rendered at the bottom of `#tab-list` when at
/// least one recently closed tab is available to reopen.
fn tab_list_reopen_footer(state: Shared, ui: &Ui) -> V {
    let divider = group(
        "",
        Style::default()
            .height(Length::Px(1.))
            .background(Color(255, 255, 255, 24)),
        [],
    );
    let row_style = Style::row()
        .height(Length::Px(32.))
        .radius(8.)
        .gap(6.)
        .align(Align::Center)
        .state_layer(ON_SURFACE);
    let node = crate::look::focusable(Role::MenuItem, "Reopen closed tab  ⌘⇧T", row_style)
        .id("reopen-closed-tab");
    let row = View::new(node)
        .children([
            pad(4.),
            symbol(
                "reopen-closed-tab-icon",
                MaterialSymbol::History,
                ON_SURFACE_VARIANT,
            ),
            medium("Reopen closed tab", 12.5, ON_SURFACE),
            spacer(),
            mono("⌘⇧T", 11., ON_SURFACE_VARIANT),
            pad(4.),
        ])
        .cursor(CursorStyle::Pointer)
        .on_press(reopen_closed_tab(state, ui));
    group(
        "",
        Style::column()
            .height(Length::Px(TAB_LIST_REOPEN_FOOTER_HEIGHT))
            .gap(4.),
        [divider, row],
    )
}

/// All tabs of the workspace, placed viewport-safely via `MenuAnchor` and
/// `place_menu` below `#tab-count`. It is over the window, so no key reaches
/// the terminal while it is open.
fn tab_list(app: &Rusterm, state: Shared, ui: &Ui) -> Option<V> {
    let workspace = app.current().filter(|_| app.tab_list)?;
    let trigger_w = if workspace.tab_sort != SortOrder::Manual {
        COUNT_SORTED_WIDTH
    } else {
        COUNT_WIDTH
    };
    let trigger_x =
        (app.window.0 - MARGIN - QUICK_TAB_SIZE - GAP - NEW_TAB_SIZE - GAP - trigger_w).max(MARGIN);
    let trigger_y = TOP_BAR_HEIGHT + (TAB_BAR_HEIGHT - NEW_TAB_SIZE) / 2.;
    let trigger = Rect::new(trigger_x, trigger_y, trigger_w, NEW_TAB_SIZE);
    let viewport = Rect::new(0., 0., app.window.0, app.window.1);
    let all = TAB_ROW_HEIGHT * workspace.sessions.len().max(1) as f32;
    let has_closed = !app.closed_tabs.is_empty();
    let footer_height = if has_closed {
        TAB_LIST_REOPEN_FOOTER_HEIGHT
    } else {
        0.
    };
    let menu_padding = menu_compact_padding();
    let sort_header_height = tab_list_sort_header_height();
    let desired_height = 2. * menu_padding + sort_header_height + all + footer_height;
    let bounds = MenuAnchor::from_rect(trigger, viewport)
        .and_then(|anchor| {
            place_menu(
                anchor,
                (TAB_LIST_WIDTH, desired_height),
                LayoutDirection::LeftToRight,
            )
        })
        .map_or_else(
            || {
                let top = TOP_BAR_HEIGHT + TAB_BAR_HEIGHT;
                let left =
                    (app.window.0 - (MARGIN + NEW_TAB_SIZE + GAP) - TAB_LIST_WIDTH).max(MARGIN);
                Rect::new(
                    left,
                    top,
                    TAB_LIST_WIDTH,
                    (app.window.1 - top - MARGIN).max(120.),
                )
            },
            |layout| layout.bounds,
        );
    let inner_width = (bounds.width - 2. * menu_padding).max(112.);
    let max_rows = (bounds.height - 2. * menu_padding - sort_header_height - footer_height)
        .max(TAB_ROW_HEIGHT);
    let height = all.min(max_rows).max(TAB_ROW_HEIGHT);
    let rows = workspace
        .sessions
        .iter()
        .enumerate()
        .map(|(index, session)| tab_row(index, session, index == workspace.selected, state, ui));
    let list = Node::new(Role::Group, "Tabs")
        .id("tab-list-rows")
        .styled(Style::column().height(Length::Px(height)).clip(true));
    let list = View::new(list)
        .children([group("", Style::column(), rows)])
        .vertical_touch_scroll()
        .accessibility_scroll_pages();
    let mut sections = vec![
        tab_list_sort_header(workspace.tab_sort, inner_width, state),
        list,
    ];
    if has_closed {
        sections.push(tab_list_reopen_footer(state, ui));
    }
    let content_height = sort_header_height + height + footer_height;
    // The menu of Surface reaches both sides with its content. The design has
    // a space there, as wide as the one above and below.
    let content = group(
        "",
        Style::column()
            .height(Length::Px(content_height))
            .padding_edges(Edges {
                left: menu_padding,
                right: menu_padding,
                ..Edges::ZERO
            }),
        sections,
    );
    let anchor_y = (bounds.y - 5.).max(0.);
    let options = MenuAtOptions::new("tab-list", "All tabs", (bounds.x, anchor_y))
        .with_viewport(app.window.0, app.window.1)
        .with_preferred_width(bounds.width);
    let menu = context_menu_custom(
        dialog_theme(),
        options,
        [content],
        close_tab_list(state, ui),
    );
    Some(menu.modal_initial_focus(format!("tab-row-{}", workspace.selected)))
}

fn tab_row(index: usize, session: &Session, selected: bool, state: Shared, ui: &Ui) -> V {
    let (art, color, _) = state_of(session, tab_of(session, ui).as_ref());
    let (agent_sym, agent_color) = agent_look(session.program);
    let mut style = Style::row()
        .height(Length::Px(TAB_ROW_HEIGHT))
        .radius(8.)
        .gap(6.)
        .align(Align::Center)
        .state_layer(ON_SURFACE);
    let ink = if selected {
        style = style.background(SECONDARY_CONTAINER);
        ON_SECONDARY_CONTAINER
    } else {
        name_ink(session, ON_SURFACE)
    };
    let sub_ink = if selected {
        ON_SECONDARY_CONTAINER
    } else {
        ON_SURFACE_VARIANT
    };
    let mut parts = vec![
        pad(2.),
        icon(&format!("tab-row-{index}-status"), art, color),
    ];
    if session.pinned {
        parts.push(symbol(
            &format!("tab-row-{index}-pin"),
            MaterialSymbol::Bookmark,
            PRIMARY,
        ));
    }
    parts.push(symbol(
        &format!("tab-row-{index}-agent"),
        agent_sym,
        agent_color,
    ));
    let has_session_name = session
        .session_name
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let body = if has_session_name {
        let sub_meta = match &session.branch {
            Some(branch) => format!("{} · {branch}", session.name()),
            None => session.name().to_owned(),
        };
        let col = Node::new(Role::Group, "")
            .styled(Style::column().grow(1.).justify(Align::Center).clip(true))
            .shrink_to_fit_width();
        View::new(col).children([
            medium(&title(session.display_name()), 12.5, ink),
            mono(&title_max(&sub_meta, 34), 10., sub_ink),
        ])
    } else {
        let name = Node::new(Role::Group, "")
            .styled(Style::row().grow(1.).clip(true))
            .shrink_to_fit_width();
        View::new(name).children([medium(&title(session.name()), 13., ink)])
    };
    let queued = state
        .0
        .with(|app| app.msg_queue.count_for_tab(&session.tab_id));
    parts.push(body);
    if let Some(pill) = crate::msg_queue_view::count_pill(&format!("tab-row-{index}-queue"), queued)
    {
        parts.push(pill);
    }
    parts.extend([text(session.program.label(), 11., OUTLINE), pad(2.)]);
    let label = format!("{}, {}", session.display_name(), session.program.label());
    let label = spoken(session, label);
    let id = format!("tab-row-{index}");
    // The row does not clip: a clip with an ID would take the wheel from the
    // list around it.
    let node = crate::look::focusable(Role::MenuItem, &label, style).id(id);
    View::new(node)
        .children(parts)
        .cursor(CursorStyle::Pointer)
        .on_press(select(state.1, ui, move |rusterm| {
            rusterm.select_session(index);
            rusterm.tab_list = false;
        }))
}

/// Right-click context menu for a tab (`Pin tab` / `Unpin tab`, `Move left` /
/// `Move right` within its pin zone, and `Close tab` for unpinned tabs).
fn tab_context_menu(app: &Rusterm, state: Shared, ui: &Ui) -> Option<V> {
    let menu_state = app.tab_menu?;
    let workspace = app.current()?;
    let session = workspace.sessions.get(menu_state.index)?;
    let index = menu_state.index;

    let pin_label = if session.pinned {
        "Unpin tab"
    } else {
        "Pin tab"
    };
    let can_move_left = workspace.can_move_session(index, -1);
    let can_move_right = workspace.can_move_session(index, 1);

    let is_console = workspace
        .console_tab_id
        .as_deref()
        .is_some_and(|id| id == session.tab_id);
    let console_label = if is_console {
        "Unset console"
    } else {
        "Set as console"
    };
    let mut entries = vec![
        DesktopMenuItem::new("tab-menu-pin", pin_label, toggle_pin_tab(state, ui, index))
            .leading_symbol(MaterialSymbol::Bookmark)
            .checked(session.pinned)
            .into_entry(),
        DesktopMenuItem::new(
            "tab-menu-move-left",
            "Move left",
            move_tab_at(state, ui, index, -1),
        )
        .leading_symbol(MaterialSymbol::ChevronLeft)
        .disabled(!can_move_left)
        .into_entry(),
        DesktopMenuItem::new(
            "tab-menu-move-right",
            "Move right",
            move_tab_at(state, ui, index, 1),
        )
        .leading_symbol(MaterialSymbol::ChevronRight)
        .disabled(!can_move_right)
        .into_entry(),
        DesktopMenuItem::new(
            "tab-menu-console",
            console_label,
            toggle_workspace_console(state, ui, index),
        )
        .leading_symbol(MaterialSymbol::Terminal)
        .checked(is_console)
        .disabled(!is_console && session.tty_parent.is_some())
        .into_entry(),
    ];
    if !session.pinned {
        entries.push(menu_separator("tab-menu-sep"));
        entries.push(
            DesktopMenuItem::new(
                "tab-menu-close",
                "Close tab",
                close_tab(state, ui, Some(index)),
            )
            .leading_symbol(MaterialSymbol::Close)
            .into_entry(),
        );
    }

    let options = MenuAtOptions::new("tab-context-menu", "Tab actions", menu_state.position)
        .with_viewport(app.window.0, app.window.1)
        .with_preferred_width(TAB_MENU_WIDTH);
    Some(context_menu(
        dialog_theme(),
        options,
        entries,
        close_tab_menu(state, ui),
    ))
}

/// A tab title as the compact Option C strip shows it: a long one must not
/// push the rest of the strip out of the window. The limit is in columns, as a
/// terminal counts them, and a character of many code points is kept whole.
fn title(name: &str) -> String {
    title_max(name, 22)
}

fn title_max(name: &str, max_cols: usize) -> String {
    let mut width = 0;
    for (start, grapheme) in name.grapheme_indices(true) {
        width += grapheme.width();
        if width > max_cols {
            return format!("{}…", &name[..start]);
        }
    }
    name.to_owned()
}

/// The name of a tab of the strip, or the field that edits it.
fn tab_name(
    app: &Rusterm,
    index: usize,
    selected: bool,
    shown: &str,
    session: &Session,
    state: Shared,
    ui: &Ui,
) -> V {
    if let Some(edit) = app.name_edit_in(false).filter(|_| selected) {
        return crate::name_edit::strip_field(edit, app.window.0, state, ui);
    }
    let name = Node::new(Role::Group, "")
        .id(format!("session-name-{index}"))
        .styled(Style::row().align(Align::Center));
    let name = View::new(name).children([medium(shown, 12.5, name_ink(session, ON_SURFACE))]);
    crate::name_edit::on_name_press(name, &app.presses)
}

fn tab(
    app: &Rusterm,
    index: usize,
    session: &Session,
    selected: bool,
    state: Shared,
    ui: &Ui,
) -> V {
    let (art, color, _) = state_of(session, tab_of(session, ui).as_ref());
    let (agent_sym, agent_color) = agent_look(session.program);
    let display = session.display_name();
    let mut parts = if session.pinned {
        let pin_color = if selected {
            PRIMARY
        } else {
            ON_SURFACE_VARIANT
        };
        vec![
            pad(6.),
            icon(&format!("session-{index}-status"), art, color),
            symbol(
                &format!("session-{index}-pin"),
                MaterialSymbol::Bookmark,
                pin_color,
            ),
            symbol(&format!("session-{index}-agent"), agent_sym, agent_color),
            tab_name(
                app,
                index,
                selected,
                &title_max(display, 14),
                session,
                state,
                ui,
            ),
        ]
    } else {
        vec![
            pad(8.),
            icon(&format!("session-{index}-status"), art, color),
            symbol(&format!("session-{index}-agent"), agent_sym, agent_color),
            tab_name(app, index, selected, &title(display), session, state, ui),
        ]
    };
    if session.shown_status() == Status::Failed {
        let badge = View::new(
            Node::new(Role::Group, "Failed")
                .id(format!("session-{index}-failed"))
                .styled(
                    Style::row()
                        .height(Length::Px(18.))
                        .radius(999.)
                        .align(Align::Center)
                        .background(Color(147, 0, 10, 255)),
                ),
        )
        .children([pad(6.), medium("Failed", 11., ERROR), pad(6.)]);
        parts.push(badge);
    }
    parts.extend(crate::context_view::chip(app, index, session));
    let queued = app.msg_queue.count_for_tab(&session.tab_id);
    if let Some(pill) = crate::msg_queue_view::count_pill(&format!("session-{index}-queue"), queued)
    {
        parts.push(pill);
    }
    let mut style = Style::row()
        .height(Length::Px(TAB_HEIGHT))
        .radius(8.)
        .gap(if session.pinned { 5. } else { 6. })
        .align(Align::Center)
        .justify(Align::Center)
        .state_layer(ON_SURFACE);
    if selected {
        style = style.background(SURFACE_HIGH);
        if !session.pinned {
            let close = icon_button(
                &format!("close-{index}"),
                "Close tab",
                20.,
                MaterialSymbol::Close,
            );
            let close = close.on_press(close_tab(state, ui, Some(index)));
            parts.push(crate::name_edit::on_close_press(close, &app.presses));
        }
    }
    parts.push(pad(if session.pinned { 6. } else { 8. }));
    if selected {
        let indicator_color = if session.shown_status() == Status::Failed {
            ERROR
        } else {
            PRIMARY
        };
        let indicator = Style::default()
            .absolute(Insets {
                left: Length::Px(12.),
                right: Length::Px(12.),
                top: Length::Auto,
                bottom: Length::Px(0.),
            })
            .height(Length::Px(3.))
            .radius(1.5)
            .background(indicator_color);
        parts.push(group("", indicator, []));
        if !session.pinned {
            parts.push(View::new(
                Node::new(Role::Group, "")
                    .id("selected-tab-bounds")
                    .styled(Style::default().absolute(Insets::all(0.))),
            ));
        }
    }
    let label = spoken(session, display.to_owned());
    let node =
        crate::look::focusable(Role::Tab, &label, style.clip(true)).id(format!("session-{index}"));
    let set_state = state.1;
    let tab = View::new(node).children(parts);
    crate::name_edit::on_tab_press(tab, &app.presses, state, ui, &session.tab_id)
        .on_press(select(state.1, ui, move |rusterm| {
            rusterm.select_session(index)
        }))
        .on_context_menu(move |pt| open_tab_menu(set_state, index, (pt.x, pt.y)))
        .cursor(CursorStyle::Pointer)
}

fn context_row(app: &Rusterm, session: &Session, state: Shared, ui: &Ui) -> V {
    // What the window, the sidebar, the margin and the docked panel leave.
    let panel = if app.inspector_shown() && !app.inspector_overlay() {
        inspector::WIDTH + inspector::SPACE
    } else {
        0.
    };
    let width = app.window.0 - SIDEBAR_WIDTH - MARGIN - panel;
    // A column of the two texts is 8px or less; the rest is for the button,
    // the sides and the branch chip.
    let columns = ((width - 24. - 40. - 24.) / 8.).max(16.) as usize;
    let branch = session
        .branch
        .as_deref()
        .map(|branch| (branch, inspector::one_line(branch, (columns / 3).min(30))));
    // A tab keeps its sign-in when the default of new tabs changes.
    let other = app.profile.configured && session.auth_source != app.profile.source;
    let profile = (!app.profile.native()).then(|| {
        format!(
            "{} · {}{}",
            crate::hive_view::short(&app.profile.name, 14),
            session.auth_source.label(),
            if other { " · not default" } else { "" }
        )
    });
    let taken = branch.as_ref().map_or(0, |(_, shown)| shown.width() + 1)
        + profile.as_ref().map_or(0, |label| label.width() + 1);
    let folder = inspector::path_end(&session.folder, columns.saturating_sub(taken));
    let mut parts = vec![View::new(
        Node::new(Role::Text, &session.folder)
            .text(folder.as_str())
            .styled(type_style(12., ON_SURFACE_VARIANT, FONT_FAMILY)),
    )];
    if let Some((branch, shown)) = branch {
        let style = Style::row()
            .height(Length::Px(24.))
            .radius(8.)
            .align(Align::Center)
            .background(SURFACE_HIGH);
        parts.push(pad(4.));
        parts.push(
            View::new(
                Node::new(Role::Group, branch)
                    .id("info-branch")
                    .styled(style),
            )
            .children([pad(10.), medium(&shown, 11., ON_SURFACE), pad(10.)]),
        );
    }
    if let Some(label) = profile {
        parts.push(pad(6.));
        parts.push(
            control(
                "info-profile",
                &label,
                Style::row()
                    .height(Length::Px(24.))
                    .radius(8.)
                    .align(Align::Center)
                    .background(if other {
                        WARNING_CONTAINER
                    } else {
                        SECONDARY_CONTAINER
                    }),
                [
                    pad(8.),
                    medium(
                        &label,
                        11.,
                        if other {
                            WAITING
                        } else {
                            ON_SECONDARY_CONTAINER
                        },
                    ),
                    pad(8.),
                ],
            )
            .on_press(crate::profile_view::open(
                state,
                crate::profile_view::Page::Settings,
            )),
        );
    }
    parts.push(spacer());
    parts.push(inspector::toggle_button(app, state, ui));
    let style = Style::row()
        .height(Length::Px(36.))
        .align(Align::Center)
        .clip(true);
    let row = Node::new(Role::Group, "Session")
        .id("info")
        .styled(style)
        .shrink_to_fit_width();
    View::new(row).children([pad(12.)].into_iter().chain(parts).chain([pad(12.)]))
}

/// Below this width the shortcut bar shows the short list.
const NARROW: f32 = 1000.;
/// From this width the shortcut bar has room for the keys of the profiles too,
/// and beside a hint for Escape from the second one.
const ROOM_FOR_PROFILES: f32 = 1180.;
const ROOM_WITH_ESCAPE: f32 = 1280.;

fn shortcut_bar(app: &Rusterm, ui: &Ui) -> V {
    let mut hint_pairs = vec![
        ("⌘T", "New tab"),
        ("⌘← →", "Switch tab"),
        ("⌘P", "Go to tab"),
        ("⌘1-9", "Workspace"),
        ("⌘J", "Next waiting"),
        ("⌘F", "Find"),
        ("⌘I", "Inspector"),
    ];
    let room = if app.telemetry_open || app.search_open {
        ROOM_WITH_ESCAPE
    } else {
        ROOM_FOR_PROFILES
    };
    if !app.asks.is_empty() {
        for hint in &mut hint_pairs {
            if hint.0 == "⌘J" {
                hint.1 = "Next waiting, and its question";
            }
        }
    }
    if app.profiles().len() > 1 && app.window.0 >= room {
        hint_pairs.insert(4, ("⌃⌘1-9", "Profile"));
    }
    // A narrow window has no room for all of them beside the size.
    if app.window.0 < NARROW {
        hint_pairs.retain(|(keys, _)| ["⌘T", "⌘P", "⌘J", "⌘I"].contains(keys));
    }
    if app.telemetry_open {
        hint_pairs.push(("Esc", "Terminal"));
    } else if app.search_open {
        hint_pairs.push(("Esc", "Close find"));
    }
    let hints: Vec<V> = hint_pairs
        .into_iter()
        .map(|(keys, action)| {
            let key = group(
                "",
                Style::row()
                    .height(Length::Px(18.))
                    .radius(4.)
                    .align(Align::Center)
                    .background(SURFACE_HIGH),
                [pad(6.), mono(keys, 11., ON_SURFACE), pad(6.)],
            );
            inline(6., [key, text(action, 11., ON_SURFACE_VARIANT)])
        })
        .collect();
    let size = app
        .shown_live()
        .and_then(|id| ui.as_ref()?.live(id))
        .map(|live| live.size());
    let mut parts = vec![inline(16., hints), spacer()];
    if let Some((columns, rows)) = size {
        parts.push(mono(
            &format!("{columns} × {rows}"),
            11.,
            ON_SURFACE_VARIANT,
        ));
    }
    bar("Shortcuts", "status-bar", 32., 12., parts)
}

#[cfg(test)]
mod tests {
    use super::title;

    #[test]
    fn a_long_tab_name_is_cut_by_its_width() {
        let short = "a".repeat(22);
        assert_eq!(title(&short), short);
        assert_eq!(title(&"a".repeat(23)), format!("{short}…"));
        // A Chinese character takes two columns.
        let chinese = "專".repeat(11);
        assert_eq!(title(&chinese), chinese);
        assert_eq!(title(&"專".repeat(12)), format!("{chinese}…"));
        assert_eq!(
            title(&format!("a{chinese}")),
            format!("a{}…", "專".repeat(10))
        );
        // A joined emoji is one character of two columns, and is not split.
        let family = "👨\u{200d}👩\u{200d}👧\u{200d}👦";
        let head = "a".repeat(20);
        assert_eq!(title(&format!("{head}{family}")), format!("{head}{family}"));
        assert_eq!(title(&format!("{head}a{family}")), format!("{head}a…"));
    }
}
