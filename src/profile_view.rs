//! Profile switcher and local credential setup. This view never receives
//! an API key string. A login PTY is never inserted into a workspace.
use super::*;
use crate::agent_catalog::AgentKind;
use crate::agent_signin::{
    check_agent, login_options, CancelOnDrop, CheckOutcome, SignInEnv, SignInState,
};
use crate::auth::Job;
use crate::hive_view::{button, short};
use crate::inspector::{fitted, width_of};
use crate::look::*;
use crate::names::CLI;
use crate::view::{group, inline, medium, mono, pad, spacer, text, V};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use surface::{Align, Color, Corners, Insets, Length, Node, Role, Style};
use surface_app::{CursorStyle, ModalDismissal, Roving, View};
use surface_material::{MaterialSymbol, OutlinedTextFieldOptions, VectorIcon};
use weave_desktop::Sender;
use weave_surface::desktop::{context_menu_custom, MenuAtOptions};

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Page {
    #[default]
    Closed,
    Menu,
    New,
    Settings,
    Rename,
    Copy,
    Delete,
    Tab,
    SignOut,
    RemoveKey,
}
#[derive(Default)]
pub(crate) struct Panel {
    pub page: Page,
    name: String,
    filter: String,
    from: usize,
    selected: Vec<usize>,
    note: String,
    error: bool,
    /// Shared Mac-wide sign-in state for `agy` (0) and `codex` (1).
    shared_signin: [Option<CheckOutcome>; 2],
    shared_gen: [u64; 2],
    shared_in_flight: [Option<u64>; 2],
    shared_cancel: [Option<CancelOnDrop>; 2],
    /// Process identity of a cancelled shared sign-in that may still be exiting.
    shared_wait_exit: [Option<(u32, u64, u64)>; 2],
    /// Which agents were already checked during this opening of settings.
    fresh_claude: HashSet<String>,
    fresh_shared: [bool; 2],
    /// Sign-in search folders and timeout (overridable in tests).
    pub sign_in_env: SignInEnv,
    pub tx: Option<Sender<Reply>>,
    pub login: Option<SessionId>,
    /// `(profile_id, agent)` of the active sign-in terminal.
    pub login_agent: Option<(String, AgentKind)>,
    /// The profile whose removal waits for `rustermd`, and the number of the
    /// question. It is gone when the user leaves the page.
    removing: Option<(String, u64)>,
}

pub(crate) enum Reply {
    Check {
        profile_id: Option<String>,
        agent: AgentKind,
        generation: u64,
        manual: bool,
        outcome: CheckOutcome,
    },
    Credential {
        profile_id: String,
        method: AuthSource,
        generation: Option<u64>,
        removed: bool,
        result: Result<&'static str, String>,
    },
}

const fn shared_index(agent: AgentKind) -> usize {
    match agent {
        AgentKind::Agy => 0,
        AgentKind::Codex => 1,
        AgentKind::Claude => unreachable!(),
    }
}

const fn agent_display(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Claude => "Claude Code",
        AgentKind::Agy => "agy",
        AgentKind::Codex => "Codex",
    }
}

const MISMATCH_NOTE: &str =
    "Claude authentication differs from this tab. Check managed settings and credentials.";

fn cancel_claude_check(p: &mut ProfileState) {
    p.claude_pending_check = false;
    if p.claude_mutating {
        return;
    }
    p.claude_cancel = None;
    p.claude_gen = p.claude_gen.wrapping_add(1);
    p.claude_in_flight = None;
}

fn cancel_shared_check(p: &mut Panel, idx: usize) {
    p.shared_cancel[idx] = None;
    p.shared_gen[idx] = p.shared_gen[idx].wrapping_add(1);
    p.shared_in_flight[idx] = None;
}

pub(crate) fn cancel_all_checks(h: &mut Rusterm) {
    for p in &mut h.profiles {
        cancel_claude_check(p);
    }
    for idx in 0..2 {
        cancel_shared_check(&mut h.panel, idx);
    }
}

fn go(h: &mut Rusterm, page: Page) {
    h.panel.page = page;
    h.panel.removing = None;
    h.panel.note.clear();
    h.panel.error = false;
    match page {
        Page::Closed => {
            if h.panel.login.is_none() {
                h.panel.fresh_claude.clear();
                h.panel.fresh_shared = [false; 2];
                cancel_all_checks(h);
            }
        }
        Page::New => h.panel.name.clear(),
        Page::Rename => h.panel.name = h.profiles[h.profile_index].profile.name.clone(),
        Page::Copy => {
            h.panel.from = usize::from(h.profile_index == 0);
            h.panel.selected.clear();
            h.panel.filter.clear();
        }
        Page::Settings => {
            start_checks_on_open(h);
        }
        _ => {}
    }
}
pub(crate) fn open(state: Shared, page: Page) -> Action {
    action(move || state.1.update(|h| go(h, page)))
}
fn close(state: Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        state.1.update(|h| go(h, Page::Closed));
        if let Some(s) = &ui {
            s.focus(state.0.with(Rusterm::shown_live))
        }
    })
}
fn switch(state: Shared, ui: &Ui, index: usize) -> Action {
    let ui = ui.clone();
    action(move || {
        show(state.1, &ui, |h| {
            h.select_profile(index);
            go(h, Page::Closed)
        })
    })
}

/// Switches to the profile that `target` picks, for a key. It leaves the
/// window and the keyboard as they are when that is no other profile.
pub(crate) fn switch_by_key(
    state: Shared,
    ui: &Ui,
    target: impl Fn(&Rusterm) -> usize + 'static,
) -> Action {
    let ui = ui.clone();
    action(move || {
        let index = state.0.with(&target);
        if state
            .0
            .with(|h| index < h.profiles.len() && index != h.profile_index && !h.has_dialog_open())
        {
            show(state.1, &ui, |h| {
                h.select_profile(index);
                go(h, Page::Closed)
            });
        }
    })
}

/// The key that selects the profile at `index`: none after the ninth, and
/// none when there is no other profile to go to.
fn key_mark(index: usize, count: usize) -> Option<String> {
    (count > 1 && index < 9).then(|| format!("⌃⌘{}", index + 1))
}

/// The text of the switcher button, as wide as its room. `hidden` counts the
/// tabs of the other profiles that wait; it is always complete.
fn button_label(name: &str, hidden: usize) -> String {
    // The button without its icons and the space around them.
    const ROOM: f32 = view::SIDEBAR_CONTENT - 64.;
    let others = if hidden > 0 {
        format!(" · others: {hidden} waiting")
    } else {
        String::new()
    };
    let name = fitted(name, ROOM - width_of(&others, 13.), 13.);
    format!("{name}{others}")
}

/// The Claude folder of a custom profile, short enough for one line.
fn shown_path(id: &str) -> String {
    let count = id.chars().count();
    let id = if count > 12 {
        let head: String = id.chars().take(4).collect();
        let tail: String = id.chars().skip(count - 4).collect();
        format!("{head}…{tail}")
    } else {
        id.to_owned()
    };
    format!("~/.{CLI}/profiles/{id}/claude")
}

pub(crate) fn switcher(app: &Rusterm, state: Shared, ui: &Ui) -> V {
    let mut items = Vec::new();
    let hidden: usize = app
        .profiles
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != app.profile_index)
        .map(|(_, p)| p.waiting())
        .sum();
    let label = button_label(&app.profile.name, hidden);
    if app.profiles.len() == 2
        && app
            .profiles
            .iter()
            .all(|p| unicode_width::UnicodeWidthStr::width(p.profile.name.as_str()) <= 8)
    {
        let names: Vec<_> = app
            .profiles
            .iter()
            .enumerate()
            .map(|(i, p)| {
                if i != app.profile_index && hidden > 0 {
                    format!("{} · {hidden}", p.profile.name)
                } else {
                    p.profile.name.clone()
                }
            })
            .collect();
        // Drawn here: Surface's segmented control labels are in the terminal
        // font, which cuts "Default".
        let segment = |index: usize| {
            let selected = app.profile_index == index;
            let mut style = Style::row()
                .height(Length::Px(32.))
                .width(Length::Px(97.))
                .radius(16.)
                .align(Align::Center)
                .justify(Align::Center)
                .foreground(ON_SURFACE)
                .state_layer(ON_SURFACE);
            if selected {
                style = style.background(SECONDARY_CONTAINER);
            }
            let ink = if selected {
                ON_SECONDARY_CONTAINER
            } else {
                ON_SURFACE
            };
            View::new(
                crate::look::focusable(Role::Radio, &names[index], style)
                    .id(format!("profile-{index}"))
                    .checked(selected),
            )
            .children([medium(&names[index], 13., ink)])
            .cursor(CursorStyle::Pointer)
            .on_press(switch(state, ui, index))
        };
        items.push(
            View::new(
                Node::new(Role::RadioGroup, "Profiles")
                    .id("profile-switch")
                    .styled(
                        Style::row()
                            .width(Length::Px(196.))
                            .radius(16.)
                            .border(1., OUTLINE),
                    ),
            )
            .children([segment(0), segment(1)])
            // Left and Right move; Enter selects.
            .roving_first(Roving::horizontal(false)),
        );
    }
    if items.is_empty() {
        items.push(
            view::control(
                "profile-menu-button",
                "Profiles",
                Style::row()
                    .height(Length::Px(32.))
                    .radius(16.)
                    .grow(1.)
                    .align(Align::Center)
                    .background(SURFACE_HIGH)
                    .state_layer(ON_SURFACE),
                [
                    pad(12.),
                    view::icon("profile-icon", briefcase(), ON_SURFACE_VARIANT),
                    pad(10.),
                    medium(&label, 13., ON_SURFACE),
                    spacer(),
                    view::symbol(
                        "profile-arrow",
                        MaterialSymbol::ExpandMore,
                        ON_SURFACE_VARIANT,
                    ),
                    pad(10.),
                ],
            )
            .on_press(open(state, Page::Menu)),
        );
    } else {
        items.push(
            view::icon_button(
                "profile-menu-button",
                "Profiles",
                32.,
                MaterialSymbol::MoreVert,
            )
            .on_press(open(state, Page::Menu)),
        );
    }
    group(
        "",
        Style::row()
            .height(Length::Px(36.))
            .align(Align::Center)
            .gap(8.),
        items,
    )
}

/// A row of the switcher menu, in the UI font. A row without `art` keeps its
/// room, so that the labels are in one line. `mark` is the key of the row.
fn menu_row(
    id: &str,
    label: &str,
    art: Option<(MaterialSymbol, Color)>,
    mark: Option<&str>,
    press: Action,
) -> V {
    let lead = match art {
        Some((art, color)) => view::symbol(&format!("{id}-symbol"), art, color),
        None => pad(18.),
    };
    let mut children = vec![
        pad(12.),
        group(
            "",
            Style::row().width(Length::Px(18.)).align(Align::Center),
            [lead],
        ),
        pad(12.),
        medium(label, 13., ON_SURFACE),
        spacer(),
    ];
    if let Some(mark) = mark {
        children.push(mono(mark, 11., ON_SURFACE_VARIANT));
    }
    children.push(pad(12.));
    view::control(
        id,
        label,
        Style::row()
            .height(Length::Px(36.))
            .radius(8.)
            .align(Align::Center)
            // The colour of the focus outline, as on the other buttons.
            .foreground(ON_SURFACE)
            .state_layer(ON_SURFACE),
        children,
    )
    .on_press(press)
}

fn menu(app: &Rusterm, state: Shared, ui: &Ui) -> V {
    let mut rows: Vec<V> = app
        .profiles
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let waiting = match p.waiting() {
                0 => String::new(),
                count => format!(" · {count}"),
            };
            // The name gives way to the number and the key beside it.
            let room = 18_usize.saturating_sub(waiting.chars().count());
            let label = short(&p.profile.name, room) + &waiting;
            menu_row(
                &format!("profile-pick-{i}"),
                &label,
                (i == app.profile_index).then_some((MaterialSymbol::Check, PRIMARY)),
                key_mark(i, app.profiles.len()).as_deref(),
                switch(state, ui, i),
            )
        })
        .collect();
    rows.push(group(
        "",
        Style::default().height(Length::Px(1.)).background(OUTLINE),
        [],
    ));
    rows.push(menu_row(
        "profile-add",
        "Add profile…",
        Some((MaterialSymbol::Add, ON_SURFACE_VARIANT)),
        None,
        open(state, Page::New),
    ));
    rows.push(menu_row(
        "profile-manage",
        "Manage profiles…",
        Some((MaterialSymbol::Settings, ON_SURFACE_VARIANT)),
        None,
        open(state, Page::Settings),
    ));
    let opts = MenuAtOptions::new("profile-menu", "Profiles", (12., 88.))
        .with_viewport(app.window.0, app.window.1)
        .with_preferred_width(240.);
    context_menu_custom(dialog::theme(), opts, rows, close(state, ui))
        .modal_initial_focus(format!("profile-pick-{}", app.profile_index))
}

pub(crate) fn empty(app: &Rusterm, state: Shared, ui: &Ui) -> V {
    let mut buttons = vec![
        button(
            "empty-connect",
            "Claude Code settings",
            ON_SURFACE,
            open(state, Page::Settings),
        ),
        button("profile-workspace", "New workspace", PRIMARY, {
            let ui = ui.clone();
            action(move || {
                if let Some(s) = &ui {
                    crate::open_workspace_dialog(state, s)
                }
            })
        }),
    ];
    if app.profiles.len() > 1 {
        buttons.push(button(
            "empty-copy",
            "Copy workspaces…",
            ON_SURFACE,
            open(state, Page::Copy),
        ))
    }
    group(
        "",
        Style::column()
            .grow(1.)
            .align(Align::Center)
            .justify(Align::Center)
            .gap(12.),
        [
            medium(
                &format!("Welcome to {}", short(&app.profile.name, 32)),
                20.,
                ON_SURFACE,
            ),
            text(
                "Connect Claude Code, then add or copy workspaces.",
                13.,
                ON_SURFACE_VARIANT,
            ),
            inline(8., buttons),
        ],
    )
}
fn fail(h: &mut Rusterm, message: impl Into<String>) {
    h.panel.note = message.into();
    h.panel.error = true;
}
/// The words and the colour of the dot of one sign-in. `verified` is the last
/// check of this window. A profile that was never set up is not signed in.
fn sign_in_status(
    method: AuthSource,
    verified: Option<bool>,
    setup: bool,
    checking: bool,
) -> (&'static str, Color) {
    if method == AuthSource::ApiKey {
        return match (checking, verified) {
            (true, _) => ("API key · Checking…", PRIMARY),
            (_, Some(true)) => ("API key · Verified", DONE),
            _ => ("API key", ON_SURFACE_VARIANT),
        };
    }
    match (checking, verified.or((!setup).then_some(false))) {
        (true, _) => ("OAuth · Checking…", PRIMARY),
        (_, Some(true)) => ("OAuth · Signed in", DONE),
        (_, Some(false)) => ("OAuth · Not signed in", WAITING),
        _ => ("OAuth", ON_SURFACE_VARIANT),
    }
}
fn dot(color: Color) -> V {
    group(
        "",
        Style::default()
            .width(Length::Px(8.))
            .height(Length::Px(8.))
            .radius(4.)
            .background(color),
        [],
    )
}
fn pill(id: &str, label: &str, style: Style, ink: Color, enabled: bool) -> V {
    View::new(
        crate::look::focusable(
            Role::Button,
            label,
            style
                .height(Length::Px(30.))
                .radius(15.)
                .align(Align::Center)
                .foreground(ink),
        )
        .id(id)
        .disabled(!enabled),
    )
    .children([pad(11.), medium(label, 12., ink), pad(11.)])
}
/// A button that does nothing now.
fn disabled(id: &str, label: &str) -> V {
    pill(
        id,
        label,
        Style::row().border(1., OUTLINE),
        ON_SURFACE_VARIANT,
        false,
    )
}
/// The button of a step that removes something.
fn red(id: &str, label: &str, press: Action) -> V {
    let style = Style::row().background(ERROR).state_layer(SURFACE_LOWEST);
    pill(id, label, style, SURFACE_LOWEST, true)
        .cursor(CursorStyle::Pointer)
        .on_press(press)
}
/// A circle of 32 points around the middle of the 24 by 24 space.
fn circle(radius: f32) -> impl Iterator<Item = [f32; 2]> {
    (0..32).map(move |i| {
        let angle = i as f32 * std::f32::consts::TAU / 32.;
        [12. + radius * angle.cos(), 12. + radius * angle.sin()]
    })
}
/// The mark of a row that is not chosen.
fn ring() -> &'static VectorIcon {
    static ICON: OnceLock<VectorIcon> = OnceLock::new();
    ICON.get_or_init(|| VectorIcon::from_contours([circle(10.), circle(8.)]).expect("two circles"))
}
/// Material's "work" symbol, which Surface does not have.
fn briefcase() -> &'static VectorIcon {
    static ICON: OnceLock<VectorIcon> = OnceLock::new();
    ICON.get_or_init(|| {
        let rect = |l: f32, t: f32, r: f32, b: f32| [[l, t], [r, t], [r, b], [l, b]].to_vec();
        VectorIcon::from_contours([
            [
                [2., 6.],
                [8., 6.],
                [8., 4.],
                [10., 2.],
                [14., 2.],
                [16., 4.],
                [16., 6.],
                [22., 6.],
                [22., 21.],
                [2., 21.],
            ]
            .to_vec(),
            rect(4., 8., 20., 19.),
            rect(10., 4., 14., 6.),
        ])
        .expect("a briefcase")
    })
}
fn submit_name(state: Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut changed = false;
        let mut closed = Panels::default();
        state.1.update(|h| {
            let panels = Panels::open_in(h);
            let name = h.panel.name.clone();
            let creating = h.panel.page == Page::New;
            let result = if creating {
                h.add_profile(&name)
            } else {
                h.validate_name(&name, Some(h.profile_index)).map(|name| {
                    if !h.profile.native() {
                        h.profile.name = name;
                    }
                    h.profile_index
                })
            };
            match result {
                Err(e) => fail(h, e),
                Ok(i) => {
                    h.select_profile(i);
                    go(h, Page::Settings);
                    changed = creating;
                }
            }
            closed = panels.closed_in(h);
        });
        if let Some(s) = &ui {
            closed.end(s);
            if changed {
                s.show(None)
            }
        }
    })
}
fn name_form(app: &Rusterm, state: Shared, ui: &Ui) -> Vec<V> {
    let ui = ui.clone();
    let field = dialog::theme().outlined_text_field_with_submit(
        OutlinedTextFieldOptions::new("profile-name", "Profile name", &app.panel.name),
        move |v| action(move || state.1.update(|h| h.panel.name.clone_from(&v))),
        move || Some(submit_name(state, &ui)),
    );
    let mut rows: Vec<_> = field.into_iter().collect();
    rows.push(text(
        if app.panel.page == Page::New {
            "Start with an empty workspace list and a separate Claude Code login."
        } else {
            "Renaming keeps your settings, sign-in and history."
        },
        12.,
        ON_SURFACE_VARIANT,
    ));
    rows
}
fn copy_form(app: &Rusterm, state: Shared) -> Vec<V> {
    let from = app.panel.from;
    let Some(source) = app.profiles.get(from) else {
        return vec![];
    };
    let matching: Vec<_> = source
        .workspaces
        .iter()
        .enumerate()
        .filter(|(_, ws)| {
            ws.name
                .to_lowercase()
                .contains(&app.panel.filter.to_lowercase())
        })
        .map(|(i, _)| i)
        .collect();
    let mut rows = vec![inline(
        8.,
        [
            medium(
                &format!("From {}", short(&source.profile.name, 18)),
                13.,
                ON_SURFACE,
            ),
            spacer(),
            button(
                "copy-next",
                "Change source",
                ON_SURFACE,
                action(move || {
                    state.1.update(|h| {
                        let n = h.profiles.len();
                        if n > 1 {
                            let next = (h.panel.from + 1) % n;
                            h.panel.from = if next == h.profile_index {
                                (next + 1) % n
                            } else {
                                next
                            };
                            h.panel.selected.clear();
                        }
                    })
                }),
            ),
            button(
                "copy-all",
                "Select all",
                ON_SURFACE,
                action({
                    let matching = matching.clone();
                    move || state.1.update(|h| h.panel.selected.clone_from(&matching))
                }),
            ),
            button(
                "copy-none",
                "Clear",
                ON_SURFACE,
                action(move || state.1.update(|h| h.panel.selected.clear())),
            ),
        ],
    )];
    if let Some(field) = dialog::theme().outlined_text_field_with_submit(
        OutlinedTextFieldOptions::new("copy-filter", "Filter workspaces", &app.panel.filter),
        move |v| action(move || state.1.update(|h| h.panel.filter.clone_from(&v))),
        || None,
    ) {
        rows.push(field)
    }
    rows.push(text(
        "Copy settings only. Sessions and Claude history stay in the original profile.",
        12.,
        ON_SURFACE_VARIANT,
    ));
    for i in matching {
        let ws = &source.workspaces[i];
        let name = short(&ws.name, 50);
        let mark = if app.panel.selected.contains(&i) {
            view::symbol(
                &format!("copy-check-{i}"),
                MaterialSymbol::CheckCircle,
                PRIMARY,
            )
        } else {
            view::icon(&format!("copy-ring-{i}"), ring(), ON_SURFACE_VARIANT)
        };
        let toggle = action(move || {
            state.1.update(|h| {
                if h.panel.selected.contains(&i) {
                    h.panel.selected.retain(|x| *x != i)
                } else {
                    h.panel.selected.push(i)
                }
            })
        });
        let row = view::control(
            &format!("copy-item-{i}"),
            &name,
            Style::row()
                .height(Length::Px(32.))
                .radius(16.)
                .align(Align::Center)
                .background(SECONDARY_CONTAINER)
                .state_layer(ON_SURFACE),
            [
                pad(12.),
                mark,
                pad(8.),
                medium(&name, 12., ON_SURFACE),
                pad(14.),
            ],
        )
        .on_press(toggle);
        // In a row, so that the pill is as wide as its name.
        rows.push(inline(0., [row]));
    }
    rows
}
fn copy_selected(state: Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut first = false;
        state.1.update(|h| {
            let ids = std::mem::take(&mut h.panel.selected);
            first = h.workspaces.is_empty();
            let n = h.copy_workspaces(h.panel.from, &ids);
            go(h, Page::Settings);
            h.panel.note = format!(
                "Copied {n} workspaces · {} duplicates skipped",
                ids.len() - n
            );
        });
        if first {
            if let Some(s) = &ui {
                state.1.update(|h| h.start_shown(s))
            }
        }
    })
}
const WAIT_LOGIN_EXIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

fn start_checks_on_open(h: &mut Rusterm) {
    if h.panel.tx.is_none() {
        return;
    }
    let id = h.profile.id.clone();
    if !h.panel.fresh_claude.contains(&id) {
        h.panel.fresh_claude.insert(id.clone());
        start_check_for(h, id, AgentKind::Claude, false);
    }
    for agent in [AgentKind::Agy, AgentKind::Codex] {
        let idx = shared_index(agent);
        if !h.panel.fresh_shared[idx] {
            h.panel.fresh_shared[idx] = true;
            start_check_for(h, h.profile.id.clone(), agent, false);
        }
    }
}

fn start_check_for(h: &mut Rusterm, profile_id: String, agent: AgentKind, manual: bool) {
    start_check_after_login(h, profile_id, agent, manual, None);
}

fn start_check_after_login(
    h: &mut Rusterm,
    profile_id: String,
    agent: AgentKind,
    manual: bool,
    wait_for_exit: Option<(u32, u64, u64)>,
) {
    let Some(tx) = h.panel.tx.clone() else {
        if manual {
            fail(h, "Unavailable in sample mode.");
        }
        return;
    };
    let search_dirs = h.panel.sign_in_env.search_dirs.clone();
    let timeout = h.panel.sign_in_env.timeout;
    let (handle, cancel) = CancelOnDrop::new();
    let (reply_profile, generation, binding, wait_proc) = if agent == AgentKind::Claude {
        let Some(p) = h.profiles.iter_mut().find(|p| p.profile.id == profile_id) else {
            return;
        };
        if wait_for_exit.is_some() {
            p.claude_wait_exit = wait_for_exit;
        }
        // Keep a running sign-out undisturbed; queue a check to run once it ends.
        if p.claude_mutating {
            p.claude_pending_check = true;
            return;
        }
        let wait = p
            .claude_wait_exit
            .filter(|id| crate::agent_signin::is_same_process_alive(*id));
        p.claude_wait_exit = wait;
        cancel_claude_check(p);
        let gen = p.claude_gen;
        p.claude_in_flight = Some(gen);
        p.claude_cancel = Some(handle);
        let mut binding = p.profile.binding();
        if !p.profile.native() {
            binding.auth_source = AuthSource::OAuth;
        }
        (Some(profile_id), gen, binding, wait)
    } else {
        let idx = shared_index(agent);
        if wait_for_exit.is_some() {
            h.panel.shared_wait_exit[idx] = wait_for_exit;
        }
        let wait = h.panel.shared_wait_exit[idx]
            .filter(|id| crate::agent_signin::is_same_process_alive(*id));
        h.panel.shared_wait_exit[idx] = wait;
        cancel_shared_check(&mut h.panel, idx);
        let gen = h.panel.shared_gen[idx];
        h.panel.shared_in_flight[idx] = Some(gen);
        h.panel.shared_cancel[idx] = Some(handle);
        (None, gen, Binding::default(), wait)
    };
    if manual {
        h.panel.note = format!("Checking {}…", agent_display(agent));
        h.panel.error = false;
    } else if h.panel.note.is_empty() {
        h.panel.note = "Checking sign-in…".into();
        h.panel.error = false;
    }
    std::thread::spawn(move || {
        let outcome = if let Some(proc_id) = wait_proc {
            if crate::agent_signin::wait_for_process_exit(proc_id, WAIT_LOGIN_EXIT_LIMIT, &cancel) {
                check_agent(agent, &binding, &search_dirs, timeout, &cancel)
            } else {
                CheckOutcome::NOT_KNOWN
            }
        } else {
            check_agent(agent, &binding, &search_dirs, timeout, &cancel)
        };
        if cancel.load(Ordering::Acquire) {
            return;
        }
        tx.send(Reply::Check {
            profile_id: reply_profile,
            agent,
            generation,
            manual,
            outcome,
        });
    });
}

fn auth_job(h: &mut Rusterm, method: AuthSource, job: Job) {
    let Some(tx) = h.panel.tx.clone() else {
        fail(h, "Unavailable in sample mode.");
        return;
    };
    let profile_id = h.profile.id.clone();
    let mut binding = h.profile.binding();
    if !h.profile.native() {
        binding.auth_source = method;
    }
    let removed = matches!(job, Job::Logout | Job::Remove);
    let generation = if method == AuthSource::ApiKey {
        if h.key_in_flight.is_some() {
            return;
        }
        h.key_gen = h.key_gen.wrapping_add(1);
        h.key_in_flight = Some(h.key_gen);
        h.key_gen
    } else {
        if h.claude_mutating {
            return;
        }
        cancel_claude_check(&mut h.profiles[h.profile_index]);
        let p = &mut h.profiles[h.profile_index];
        p.claude_gen = p.claude_gen.wrapping_add(1);
        p.claude_in_flight = Some(p.claude_gen);
        p.claude_mutating = removed;
        p.claude_gen
    };
    h.panel.note = "Checking Claude Code…".into();
    h.panel.error = false;
    let search_dirs = h.panel.sign_in_env.search_dirs.clone();
    std::thread::spawn(move || {
        let result = if matches!(job, Job::Logout) {
            let bin = crate::agent_signin::find_agent_in(AgentKind::Claude, &search_dirs)
                .ok_or_else(|| "Install claude or add it to PATH.".to_owned());
            bin.and_then(|bin| {
                let home = std::env::var_os("HOME").ok_or("HOME unavailable")?;
                let mut cmd = std::process::Command::new(bin);
                binding.configure(&mut cmd)?;
                cmd.current_dir(home).args(["auth", "logout"]);
                let data = crate::hive::process::run(
                    &mut cmd,
                    &[],
                    std::time::Duration::from_secs(12),
                    &std::sync::atomic::AtomicBool::new(false),
                    |_, _| {},
                )?;
                if data.status.success() {
                    Ok("Signed out of Claude Code")
                } else {
                    Err("Claude could not sign out".into())
                }
            })
        } else {
            job.execute(&binding)
        };
        tx.send(Reply::Credential {
            profile_id,
            method,
            generation: Some(generation),
            removed,
            result,
        });
    });
}

fn any_checking(h: &Rusterm) -> bool {
    h.claude_in_flight.is_some()
        || h.key_in_flight.is_some()
        || h.panel.shared_in_flight.iter().any(Option::is_some)
}

pub(crate) fn receive(h: &mut Rusterm, reply: Reply) {
    match reply {
        Reply::Check {
            profile_id,
            agent,
            generation,
            manual,
            outcome,
        } => {
            let visible = if agent == AgentKind::Claude {
                let Some(id) = profile_id else { return };
                let Some(p) = h.profiles.iter_mut().find(|p| p.profile.id == id) else {
                    return;
                };
                if generation != p.claude_gen {
                    return;
                }
                p.claude_in_flight = None;
                p.claude_cancel = None;
                p.claude_signin = Some(outcome);
                p.oauth_verified = match outcome.state {
                    SignInState::SignedIn => Some(true),
                    SignInState::SignedOut => Some(false),
                    _ => None,
                };
                if outcome.state == SignInState::SignedIn
                    && !p.profile.native()
                    && !p.profile.configured
                {
                    p.profile.source = AuthSource::OAuth;
                    p.profile.configured = true;
                }
                h.profile.id == id
            } else {
                let idx = shared_index(agent);
                if generation != h.panel.shared_gen[idx] {
                    return;
                }
                h.panel.shared_in_flight[idx] = None;
                h.panel.shared_cancel[idx] = None;
                h.panel.shared_signin[idx] = Some(outcome);
                true
            };
            if visible {
                if outcome.is_mismatch() {
                    fail(h, MISMATCH_NOTE);
                } else if manual {
                    h.panel.note = format!(
                        "{}: {}",
                        agent_display(agent),
                        outcome.state.label().to_lowercase()
                    );
                    h.panel.error = false;
                } else if !any_checking(h) && !h.panel.error && h.panel.note.starts_with("Checking")
                {
                    h.panel.note.clear();
                }
            }
        }
        Reply::Credential {
            profile_id,
            method,
            generation,
            removed,
            result,
        } => {
            let Some(p) = h.profiles.iter_mut().find(|p| p.profile.id == profile_id) else {
                return;
            };
            let mut ended_signout_and_pending = false;
            if let Some(gen) = generation {
                if method == AuthSource::ApiKey {
                    if gen != p.key_gen {
                        return;
                    }
                    p.key_in_flight = None;
                } else {
                    if gen != p.claude_gen {
                        return;
                    }
                    p.claude_in_flight = None;
                    p.claude_cancel = None;
                    if std::mem::replace(&mut p.claude_mutating, false) {
                        // Ending sign-out gets its own generation so no older check can win.
                        p.claude_gen = p.claude_gen.wrapping_add(1);
                        ended_signout_and_pending = std::mem::take(&mut p.claude_pending_check);
                    }
                }
            }
            if result.is_ok() {
                match method {
                    AuthSource::OAuth => {
                        p.oauth_verified = Some(!removed);
                        p.claude_signin = Some(if removed {
                            CheckOutcome::SIGNED_OUT
                        } else {
                            CheckOutcome::SIGNED_IN
                        });
                    }
                    AuthSource::ApiKey => p.key_verified = Some(!removed),
                    AuthSource::Native => {}
                }
            } else if !removed && method == AuthSource::OAuth {
                p.oauth_verified = None;
                p.claude_signin = Some(CheckOutcome::NOT_KNOWN);
            }
            if result.is_ok() && !p.profile.native() && !removed && !p.profile.configured {
                p.profile.source = method;
                p.profile.configured = true;
            }
            if h.profile.id == profile_id {
                match result {
                    Err(e) => fail(h, e),
                    Ok(note) => {
                        h.panel.note = note.to_owned();
                        h.panel.error = false;
                    }
                }
            }
            if ended_signout_and_pending && h.panel.page == Page::Settings {
                start_check_for(h, profile_id, AgentKind::Claude, false);
            }
        }
    }
}

fn login(state: Shared, ui: &Ui, agent: AgentKind) -> Action {
    let ui = ui.clone();
    action(move || {
        let Some(s) = &ui else { return };
        let (already_open, binding, profile_id, dirs) = state.0.with(|h| {
            (
                h.panel.login.is_some(),
                h.profile.binding(),
                h.profile.id.clone(),
                h.panel.sign_in_env.search_dirs.clone(),
            )
        });
        if already_open {
            return;
        }
        match login_options(agent, &binding, &dirs).and_then(|o| s.open_tty(o, SessionId::MAX)) {
            Ok(t) => {
                state.1.update(|h| {
                    // Cancel and invalidate any check that started before this sign-in.
                    if agent == AgentKind::Claude {
                        if let Some(p) = h.profiles.iter_mut().find(|p| p.profile.id == profile_id)
                        {
                            cancel_claude_check(p);
                            p.claude_mutating = false;
                            p.claude_wait_exit = None;
                        }
                    } else {
                        let idx = shared_index(agent);
                        cancel_shared_check(&mut h.panel, idx);
                        h.panel.shared_wait_exit[idx] = None;
                    }
                    h.panel.login = t.live;
                    h.panel.login_agent = Some((profile_id, agent));
                    go(h, Page::Closed);
                });
                s.show(t.live);
                s.focus(t.live);
            }
            Err(e) => state.1.update(|h| fail(h, e)),
        }
    })
}

pub(crate) fn finish_login(state: Shared, s: &Sessions, _success: bool) {
    let id = state.0.with(|h| h.panel.login);
    let wait_for_exit = id.and_then(|id| {
        let live = s.live(id)?;
        if live.exit().is_some() {
            return None;
        }
        crate::agent_signin::process_identity(live.pid()?)
    });
    if let Some(id) = id {
        s.hard_close(id);
    }
    state.1.update(|h| {
        h.panel.login = None;
        let who = h.panel.login_agent.take();
        go(h, Page::Settings);
        // The follow-up check decides the state, never the exit code of login.
        // When cancelled, it waits off the UI thread for the login process to exit.
        if let Some((profile_id, agent)) = who {
            start_check_after_login(h, profile_id, agent, true, wait_for_exit);
        } else {
            let profile_id = h.profile.id.clone();
            start_check_after_login(h, profile_id, AgentKind::Claude, true, wait_for_exit);
        }
    });
    s.show(state.0.with(Rusterm::shown_live))
}
pub(crate) fn cancel_login(state: Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        if let Some(s) = &ui {
            finish_login(state, s, false)
        }
    })
}

fn section_head(kicker: &str, subtitle: &str) -> V {
    group(
        "",
        Style::row().align(Align::Center).gap(8.),
        [
            mono(kicker, 11., ON_SURFACE_VARIANT),
            text(subtitle, 11., ON_SURFACE_VARIANT),
        ],
    )
}

fn slim_segmented(
    id: &str,
    label: &str,
    width: f32,
    choices: Vec<(&str, &str, bool, Action)>,
) -> V {
    let count = choices.len();
    let items: Vec<V> = choices
        .into_iter()
        .enumerate()
        .map(|(i, (cid, text_label, selected, press))| {
            let corners = Corners {
                top_left: if i == 0 { 14. } else { 0. },
                bottom_left: if i == 0 { 14. } else { 0. },
                top_right: if i + 1 == count { 14. } else { 0. },
                bottom_right: if i + 1 == count { 14. } else { 0. },
            };
            let mut style = Style::row()
                .height(Length::Px(28.))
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
                format!("✓ {text_label}")
            } else {
                text_label.to_owned()
            };
            let ink = if selected {
                ON_SECONDARY_CONTAINER
            } else {
                ON_SURFACE
            };
            let btn = View::new(
                crate::look::focusable(Role::Radio, text_label, style)
                    .id(cid)
                    .checked(selected),
            )
            .children([medium(&shown, 12., ink)])
            .cursor(CursorStyle::Pointer)
            .on_press(press);
            if i > 0 {
                group(
                    "",
                    Style::row().grow(1.).align(Align::Center),
                    [
                        group(
                            "",
                            Style::default()
                                .width(Length::Px(1.))
                                .height(Length::Px(28.))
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
        Node::new(Role::RadioGroup, label).id(id).styled(
            Style::row()
                .width(Length::Px(width))
                .height(Length::Px(30.))
                .radius(15.)
                .border(1., OUTLINE),
        ),
    )
    .children(items)
    .roving_first(Roving::horizontal(false))
}

fn agent_outcome(h: &Rusterm, agent: AgentKind) -> CheckOutcome {
    match agent {
        AgentKind::Claude => {
            if h.claude_in_flight.is_some() {
                return CheckOutcome {
                    state: SignInState::Checking,
                    reason: None,
                };
            }
            let setup = h.profile.configured || h.profile.native();
            h.claude_signin.unwrap_or(if !setup {
                CheckOutcome::SIGNED_OUT
            } else {
                CheckOutcome::NOT_KNOWN
            })
        }
        AgentKind::Agy | AgentKind::Codex => {
            let idx = shared_index(agent);
            if h.panel.shared_in_flight[idx].is_some() {
                CheckOutcome {
                    state: SignInState::Checking,
                    reason: None,
                }
            } else {
                h.panel.shared_signin[idx].unwrap_or(CheckOutcome::NOT_KNOWN)
            }
        }
    }
}

fn state_dot_color(state: SignInState) -> Color {
    match state {
        SignInState::SignedIn => DONE,
        SignInState::SignedOut | SignInState::NotKnown => WAITING,
        SignInState::MissingCli => ERROR,
        SignInState::Checking => PRIMARY,
    }
}

fn agent_row(h: &Rusterm, s: Shared, ui: &Ui, agent: AgentKind, label: &str) -> V {
    let outcome = agent_outcome(h, agent);
    let state = outcome.state;
    let of_mac = agent != AgentKind::Claude;
    let busy = state == SignInState::Checking;
    let (login_id, check_id) = match agent {
        AgentKind::Claude => ("profile-login", "profile-check"),
        AgentKind::Agy => ("agy-login", "agy-check"),
        AgentKind::Codex => ("codex-login", "codex-check"),
    };
    let sub: Option<String> = match state {
        SignInState::MissingCli => Some(format!("Install {} or add it to PATH.", agent.as_str())),
        SignInState::NotKnown => Some(if outcome.is_mismatch() {
            "Authentication differs from this tab.".into()
        } else {
            "No clear answer. Check the network.".into()
        }),
        SignInState::SignedOut if of_mac && h.profiles.len() > 1 => {
            Some("Signs in for all profiles".into())
        }
        _ => None,
    };
    let mut left_children = vec![medium(
        &format!("{label} · {}", state.label()),
        13.,
        ON_SURFACE,
    )];
    if let Some(sub_text) = sub {
        left_children.push(text(&sub_text, 11., ON_SURFACE_VARIANT));
    }
    let left = inline(
        10.,
        [
            dot(state_dot_color(state)),
            group("", Style::column().gap(1.), left_children),
        ],
    );
    let sign_in_enabled =
        !busy && state != SignInState::MissingCli && !(of_mac && state == SignInState::SignedIn);
    let sign_in_tint = if state == SignInState::NotKnown {
        ON_SURFACE
    } else {
        PRIMARY
    };
    let mut controls = vec![
        if sign_in_enabled {
            button(login_id, "Sign in", sign_in_tint, login(s, ui, agent))
        } else {
            disabled(login_id, "Sign in")
        },
        if !busy {
            let pid = h.profile.id.clone();
            button(
                check_id,
                "Check login",
                ON_SURFACE,
                action(move || {
                    let pid = pid.clone();
                    s.1.update(move |h| start_check_for(h, pid, agent, true))
                }),
            )
        } else {
            disabled(check_id, "Check login")
        },
    ];
    if !of_mac {
        let can_sign_out = !busy && state == SignInState::SignedIn;
        controls.push(if can_sign_out {
            button(
                "profile-logout",
                "Sign out",
                ON_SURFACE,
                open(s, Page::SignOut),
            )
        } else {
            disabled("profile-logout", "Sign out")
        });
    }
    let mut row_items = vec![left, spacer()];
    row_items.extend(controls);
    inline(6., row_items)
}

fn settings(h: &Rusterm, s: Shared, ui: &Ui) -> Vec<V> {
    let mut name_items = vec![medium(&short(&h.profile.name, 22), 16., PRIMARY), spacer()];
    if h.profile.native() && h.profiles.len() > 1 {
        name_items.push(button(
            "profile-copy",
            "Copy workspaces…",
            ON_SURFACE,
            open(s, Page::Copy),
        ));
    }
    name_items.push(button(
        "profile-new",
        "Add profile…",
        ON_SURFACE,
        open(s, Page::New),
    ));
    name_items.push(button(
        "profile-dense",
        if h.profile.compact {
            "✓ Compact"
        } else {
            "Compact"
        },
        ON_SURFACE,
        action(move || s.1.update(|h| h.profile.compact = !h.profile.compact)),
    ));
    let mut rows = vec![inline(6., name_items)];
    if !h.profile.native() {
        rows.push(inline(
            6.,
            [
                button(
                    "profile-rename",
                    "Rename",
                    ON_SURFACE,
                    open(s, Page::Rename),
                ),
                button(
                    "profile-copy",
                    "Copy workspaces…",
                    ON_SURFACE,
                    open(s, Page::Copy),
                ),
                button(
                    "profile-remove",
                    "Remove profile",
                    ERROR,
                    open(s, Page::Delete),
                ),
            ],
        ));
    }
    let act = |id: &str, label: &str, tint, on: bool, press: Action| {
        if on {
            button(id, label, tint, press)
        } else {
            disabled(id, label)
        }
    };
    if h.profile.native() {
        rows.push(section_head(
            "SIGN-IN",
            if h.profiles.len() > 1 {
                "The accounts of this Mac. All profiles share agy and Codex."
            } else {
                "The accounts of this Mac"
            },
        ));
        rows.push(agent_row(h, s, ui, AgentKind::Claude, "Claude Code"));
        rows.push(agent_row(h, s, ui, AgentKind::Agy, "agy"));
        rows.push(agent_row(h, s, ui, AgentKind::Codex, "Codex"));
    } else {
        rows.push(section_head("CLAUDE CODE", "The account of this profile"));
        rows.push(agent_row(h, s, ui, AgentKind::Claude, "OAuth"));
        let setup = h.profile.configured || h.profile.native();
        let key_busy = h.key_in_flight.is_some();
        let (key_words, key_color) =
            sign_in_status(AuthSource::ApiKey, h.key_verified, setup, key_busy);
        let no_key = h.key_verified == Some(false) || (h.key_verified.is_none() && !setup);
        rows.push(inline(
            6.,
            [
                inline(10., [dot(key_color), medium(key_words, 13., ON_SURFACE)]),
                spacer(),
                act(
                    "profile-key",
                    "Add or replace…",
                    ON_SURFACE,
                    !key_busy,
                    action(move || {
                        if s.0.with(|h| h.panel.tx.is_some()) {
                            if let Some(key) = crate::auth::prompt_key() {
                                let job = Job::Save(key);
                                s.1.update(move |h| auth_job(h, AuthSource::ApiKey, job))
                            }
                        }
                    }),
                ),
                act(
                    "profile-key-remove",
                    "Remove key",
                    ON_SURFACE,
                    !key_busy && !no_key,
                    open(s, Page::RemoveKey),
                ),
            ],
        ));
        let pick = |method| {
            action(move || {
                s.1.update(|h| {
                    h.profile.source = method;
                    h.profile.configured = true;
                    h.panel.note = "Applies to new tabs only.".into();
                    h.panel.error = false;
                })
            })
        };
        let (label, color) = if !h.profile.configured
            || (h.profile.source == AuthSource::OAuth && h.oauth_verified == Some(false))
            || (h.profile.source == AuthSource::ApiKey && h.key_verified == Some(false))
        {
            ("New tabs · needs setup", WAITING)
        } else {
            ("New tabs", ON_SURFACE)
        };
        let segments = slim_segmented(
            "profile-source",
            "Default Claude authentication",
            190.,
            vec![
                (
                    "use-oauth",
                    "OAuth",
                    h.profile.source != AuthSource::ApiKey,
                    pick(AuthSource::OAuth),
                ),
                (
                    "use-key",
                    "API Key",
                    h.profile.source == AuthSource::ApiKey,
                    pick(AuthSource::ApiKey),
                ),
            ],
        );
        let mut new_tabs_row = vec![medium(label, 12., color), spacer(), segments];
        if h.current().is_some() {
            new_tabs_row.push(button(
                "profile-tab",
                "New tab with…",
                ON_SURFACE,
                open(s, Page::Tab),
            ));
        }
        rows.push(inline(6., new_tabs_row));
        rows.push(section_head(
            "AGY, CODEX",
            "The account of this Mac, shared by all profiles",
        ));
        rows.push(agent_row(h, s, ui, AgentKind::Agy, "agy"));
        rows.push(agent_row(h, s, ui, AgentKind::Codex, "Codex"));
    }
    rows.push(mono("FEATURE FLAGS", 11., ON_SURFACE_VARIANT));
    let auto_sub = match h.profile.features.auto_nudge {
        FeatureFlag::Inherit => {
            if h.features.auto_nudge {
                "Inherits App Settings (On)"
            } else {
                "Inherits App Settings (Off)"
            }
        }
        FeatureFlag::On => "On for this profile",
        FeatureFlag::Off => "Off for this profile",
    };
    let set_nudge = |flag| action(move || s.1.update(|h| h.profile.features.auto_nudge = flag));
    let nudge_segments = slim_segmented(
        "profile-auto-nudge-segments",
        "Auto-Ask Nudge",
        226.,
        vec![
            (
                "profile-auto-nudge-inherit",
                "Inherit",
                h.profile.features.auto_nudge == FeatureFlag::Inherit,
                set_nudge(FeatureFlag::Inherit),
            ),
            (
                "profile-auto-nudge-on",
                "On",
                h.profile.features.auto_nudge == FeatureFlag::On,
                set_nudge(FeatureFlag::On),
            ),
            (
                "profile-auto-nudge-off",
                "Off",
                h.profile.features.auto_nudge == FeatureFlag::Off,
                set_nudge(FeatureFlag::Off),
            ),
        ],
    );
    rows.push(inline(
        8.,
        [
            group(
                "",
                Style::column().gap(1.),
                [
                    medium("Auto-Ask Nudge", 13., ON_SURFACE),
                    text(auto_sub, 11., ON_SURFACE_VARIANT),
                ],
            ),
            spacer(),
            nudge_segments,
        ],
    ));
    rows
}
fn remove_profile(state: Shared, ui: &Ui) -> Action {
    remove_when_idle(state, ui, false)
}

/// The answer to the question whether the profile may be removed.
pub(crate) fn idle_answered(state: Shared, ui: &Ui, number: u64, idle: Result<(), String>) {
    let asked = state.0.with(|h| {
        let of = h.panel.removing.as_ref();
        of.is_some_and(|(id, n)| *n == number && *id == h.profile.id)
    });
    // The user has left the question, or removes another profile.
    if !asked {
        return;
    }
    state.1.update(|h| h.panel.removing = None);
    match idle {
        Ok(()) => remove_when_idle(state, ui, true)(),
        Err(error) => state.1.update(|h| fail(h, error)),
    }
}

/// `idle`: `rustermd` says that no agent of the profile works. Otherwise it is
/// asked. The tabs are looked at both times.
fn remove_when_idle(state: Shared, ui: &Ui, idle: bool) -> Action {
    let ui = ui.clone();
    action(move || {
        if state.0.with(|h| h.panel.removing.is_some()) {
            return;
        }
        let busy = state.0.with(|h| {
            h.profile.native()
                || h.claude_mutating
                || h.key_in_flight.is_some()
                || h.has_tabs_in_use()
                || h.closed_tabs
                    .iter()
                    .filter_map(|t| t.session.live)
                    .any(|id| ui.as_ref().is_some_and(|s| s.is_parked(id)))
        });
        if busy {
            state.1.update(|h| {
                fail(
                    h,
                    "Close active workspaces and wait for parked sessions to finish first.",
                )
            });
            return;
        }
        if let Some(s) = ui.as_ref().filter(|_| !idle) {
            static NUMBER: AtomicU64 = AtomicU64::new(0);
            let number = NUMBER.fetch_add(1, Ordering::Relaxed);
            let id = state.0.with(|h| h.profile.id.clone());
            state
                .1
                .update(|h| h.panel.removing = Some((id.clone(), number)));
            return s.check_profile_idle(&id, number);
        }
        show(state.1, &ui, |h| {
            let index = h.profile_index;
            if index == 0 {
                return;
            }
            if let Some(s) = &ui {
                for id in h
                    .workspaces
                    .iter()
                    .flat_map(|w| &w.sessions)
                    .filter_map(|t| t.live)
                {
                    s.hard_close(id);
                }
            }
            h.select_profile(0);
            h.profiles.remove(index);
            go(h, Page::Closed)
        })
    })
}
pub(crate) fn dialog_view(h: &Rusterm, s: Shared, ui: &Ui) -> Option<V> {
    let page = h.panel.page;
    let dismiss = || close(s, ui);
    let back = || open(s, Page::Settings);
    let confirm = |name: &str, press| button("profile-confirm", name, PRIMARY, press);
    let (title, rows, primary) = match page {
        Page::Closed => return None,
        Page::Menu => return Some(menu(h, s, ui)),
        Page::New => (
            "New profile",
            name_form(h, s, ui),
            Some(confirm("Create profile", submit_name(s, ui))),
        ),
        Page::Rename => (
            "Rename profile",
            name_form(h, s, ui),
            Some(confirm("Save", submit_name(s, ui))),
        ),
        Page::Settings => ("Profile settings", settings(h, s, ui), None),
        Page::Copy => (
            "Copy workspaces",
            copy_form(h, s),
            Some(confirm(
                &format!("Copy ({})", h.panel.selected.len()),
                copy_selected(s, ui),
            )),
        ),
        Page::Delete => {
            let path = shown_path(&h.profile.id);
            let warning = "Removes this workspace list. Claude files, history and Keychain credentials are retained.";
            (
                "Remove profile?",
                vec![
                    text(warning, 13., ON_SURFACE),
                    mono(&path, 11., ON_SURFACE_VARIANT),
                ],
                Some(red("profile-confirm", "Remove", remove_profile(s, ui))),
            )
        }
        Page::SignOut | Page::RemoveKey => {
            let oauth = page == Page::SignOut;
            let warning = if oauth {
                "Sign out of Claude Code for this profile? This also affects terminals using the same Claude directory."
            } else {
                "Remove this API key from Keychain? Cached sessions may stay active. Anthropic will not revoke the key."
            };
            let disconnect = action(move || {
                s.1.update(|h| {
                    go(h, Page::Settings);
                    if oauth {
                        auth_job(h, AuthSource::OAuth, Job::Logout)
                    } else {
                        auth_job(h, AuthSource::ApiKey, Job::Remove)
                    }
                })
            });
            (
                "Disconnect credentials?",
                vec![text(warning, 13., ON_SURFACE)],
                Some(confirm(
                    if oauth { "Sign out" } else { "Remove key" },
                    disconnect,
                )),
            )
        }
        Page::Tab => {
            let choose = |source| {
                let launch = crate::open_tab_as(s, ui, Some(source));
                action(move || {
                    s.1.update(|h| go(h, Page::Closed));
                    launch();
                })
            };
            let choices = inline(
                8.,
                [
                    button("tab-oauth", "OAuth", ON_SURFACE, choose(AuthSource::OAuth)),
                    button("tab-key", "API Key", ON_SURFACE, choose(AuthSource::ApiKey)),
                ],
            );
            (
                "New tab",
                vec![
                    text(
                        "Choose how Claude Code authenticates in this tab.",
                        13.,
                        ON_SURFACE_VARIANT,
                    ),
                    choices,
                ],
                None,
            )
        }
    };
    let width = (h.window.0 - 24.).clamp(280., 528.);
    let height = (h.window.1 - 28.).clamp(
        196.,
        match page {
            Page::Settings => 570.,
            Page::Copy => 490.,
            _ => 258.,
        },
    );
    let close_action = || {
        if matches!(
            page,
            Page::Rename | Page::Delete | Page::Copy | Page::SignOut | Page::RemoveKey
        ) {
            back()
        } else {
            dismiss()
        }
    };
    let note_view = View::new(
        Node::new(Role::Group, "")
            .styled(
                Style::row()
                    .grow(1.)
                    .height(Length::Px(30.))
                    .align(Align::Center)
                    .clip(true),
            )
            .shrink_to_fit_width(),
    )
    .children([text(
        &h.panel.note,
        12.,
        if h.panel.error { ERROR } else { PRIMARY },
    )]);
    let mut actions = vec![
        note_view,
        button(
            "profile-close",
            if primary.is_some() { "Cancel" } else { "Close" },
            ON_SURFACE,
            close_action(),
        ),
    ];
    actions.extend(primary);
    let content = View::new(
        Node::new(Role::Group, "Profile options")
            .id("profile-content")
            .styled(Style::column().height(Length::Px(0.)).grow(1.).clip(true))
            .shrink_to_fit_height(),
    )
    .children([group("", Style::column().gap(6.).padding(4.), rows)])
    .vertical_touch_scroll()
    .accessibility_scroll_pages();
    let panel = View::new(
        Node::new(Role::Dialog, title).id("profile-dialog").styled(
            Style::column()
                .padding(18.)
                .gap(9.)
                .width(Length::Px(width))
                .height(Length::Px(height))
                .radius(22.)
                .background(DIALOG)
                .absolute(Insets {
                    left: Length::Px((h.window.0 - width) / 2.),
                    top: Length::Px((h.window.1 - height) / 2.),
                    right: Length::Auto,
                    bottom: Length::Auto,
                }),
        ),
    )
    .children([medium(title, 19., ON_SURFACE), content, inline(8., actions)]);
    let bg = Node::new(Role::Group, "").id("profile-backdrop").styled(
        Style::default()
            .background(Color(0, 0, 0, 152))
            .absolute(Insets::all(0.)),
    );
    Some(
        panel
            .modal_with_backdrop(bg, close_action())
            .modal_dismissal(ModalDismissal::Escape)
            .modal_initial_focus(if matches!(page, Page::New | Page::Rename) {
                "profile-name"
            } else {
                "profile-close"
            }),
    )
}
pub(crate) fn login_view(app: &Rusterm, s: Shared, ui: &Ui) -> Option<V> {
    let live = ui.as_ref()?.live(app.panel.login?)?;
    let agent = app
        .panel
        .login_agent
        .as_ref()
        .map(|(_, a)| *a)
        .unwrap_or(AgentKind::Claude);
    let of_mac = agent != AgentKind::Claude;
    let title = if of_mac {
        format!("{} sign-in · this Mac", agent_display(agent))
    } else {
        format!("Claude Code sign-in · {}", app.profile.name)
    };
    let mut header = vec![pad(4.), medium(&title, 16., ON_SURFACE)];
    if of_mac && app.profiles.len() > 1 {
        header.push(text("For all profiles", 11., ON_SURFACE_VARIANT));
    }
    header.push(spacer());
    header.push(button(
        "login-cancel",
        "Cancel",
        ON_SURFACE,
        cancel_login(s, ui),
    ));
    Some(
        View::new(
            Node::new(Role::Window, &title)
                .id("window")
                .styled(Style::column().padding(12.).gap(12.).background(SURFACE)),
        )
        .children([
            // Room for the traffic lights of the window.
            group("", Style::default().height(Length::Px(16.)), []),
            inline(10., header),
            crate::live::Live::view(&live, false, || {}),
        ]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_profile_id_is_shortened_in_the_path() {
        assert_eq!(
            super::shown_path("3f9a1111222233334444555566c21e99"),
            "~/.rusterm/profiles/3f9a…1e99/claude"
        );
        assert_eq!(super::shown_path("work"), "~/.rusterm/profiles/work/claude");
    }

    #[test]
    fn the_count_on_the_switcher_says_whose_it_is() {
        assert_eq!(super::button_label("Work", 0), "Work");
        assert_eq!(super::button_label("Work", 1), "Work · others: 1 waiting");
        for hidden in [0, 1, 99] {
            let label = super::button_label(&"W".repeat(40), hidden);
            assert!(crate::inspector::width_of(&label, 13.) <= 176., "{label}");
            assert!(label.starts_with('W') && label.contains('…'), "{label}");
            let whole = hidden == 0 || label.ends_with(&format!("{hidden} waiting"));
            assert!(whole, "{label}");
        }
    }

    #[test]
    fn the_status_of_each_sign_in() {
        use AuthSource::{ApiKey, OAuth};
        let say =
            |verified, setup, checking, method| sign_in_status(method, verified, setup, checking).0;
        assert_eq!(say(Some(true), true, false, OAuth), "OAuth · Signed in");
        assert_eq!(
            say(Some(false), true, false, OAuth),
            "OAuth · Not signed in"
        );
        assert_eq!(say(None, false, false, OAuth), "OAuth · Not signed in");
        assert_eq!(say(None, true, false, OAuth), "OAuth");
        assert_eq!(say(Some(true), true, true, OAuth), "OAuth · Checking…");
        assert_eq!(say(Some(true), true, false, ApiKey), "API key · Verified");
        assert_eq!(say(Some(false), true, false, ApiKey), "API key");
        assert_eq!(say(None, true, true, ApiKey), "API key · Checking…");
    }

    #[test]
    fn the_preview_names_where_a_worktree_goes() {
        use crate::discover::WorktreeLayout::{Alongside, Grouped};
        let root = std::env::temp_dir().join(format!("hg-preview-{}", std::process::id()));
        let repo = root.join("checkout-platform/main");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let main = crate::discover::main_checkout(&repo).unwrap();
        assert_eq!(
            crate::dialog::worktree_preview(&main, Grouped).as_deref(),
            Some("checkout-platform/main-wt/<name>")
        );
        assert_eq!(
            crate::dialog::worktree_preview(&main, Alongside).as_deref(),
            Some("checkout-platform/<name>")
        );
        assert!(crate::discover::main_checkout(&root).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn credential_replies_stay_with_their_profile_and_never_change_existing_billing() {
        let mut h = Rusterm::default();
        let work = h.add_profile("Work").unwrap();
        let id = h.profiles[work].profile.id.clone();
        let cred = |profile_id: String, method, removed, result| Reply::Credential {
            profile_id,
            method,
            generation: None,
            removed,
            result,
        };
        let verified = |source| cred(id.clone(), source, false, Ok("verified"));
        receive(&mut h, verified(AuthSource::ApiKey));
        assert!(h.profile.native());
        assert!(h.panel.note.is_empty());
        h.select_profile(work);
        assert_eq!(h.profile.source, AuthSource::ApiKey);
        assert_eq!(h.key_verified, Some(true));
        receive(&mut h, verified(AuthSource::OAuth));
        assert_eq!(h.oauth_verified, Some(true));
        assert_eq!(h.profile.source, AuthSource::ApiKey);
        receive(
            &mut h,
            cred(id.clone(), AuthSource::ApiKey, true, Ok("removed")),
        );
        assert_eq!(h.key_verified, Some(false));
        receive(&mut h, verified(AuthSource::OAuth));
        assert_eq!(h.profile.source, AuthSource::ApiKey);
        receive(
            &mut h,
            cred(
                id.clone(),
                AuthSource::OAuth,
                false,
                Err("unavailable".into()),
            ),
        );
        assert!(h.panel.error);
        assert_eq!(h.oauth_verified, None);
        receive(
            &mut h,
            cred("unknown".into(), AuthSource::OAuth, false, Ok("wrong")),
        );
        assert_eq!(h.panel.note, "unavailable");
    }
}
