//! Profile switcher and local credential setup. This view never receives
//! an API key string. A login PTY is never inserted into a workspace.
use super::*;
use crate::auth::Job;
use crate::hive_view::{button, short};
use crate::inspector::{fitted, width_of};
use crate::look::*;
use crate::names::CLI;
use crate::view::{group, inline, medium, mono, pad, spacer, text, V};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use surface::{Align, Color, Insets, Length, Node, Role, Style};
use surface_app::{CursorStyle, ModalDismissal, Roving, View};
use surface_material::{MaterialSymbol, OutlinedTextFieldOptions, VectorIcon};
use weave_desktop::Sender;
use weave_surface::desktop::{
    context_menu_custom, MenuAtOptions, SegmentedChoice, SegmentedControl,
};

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
    /// The profile and the sign-in that a running check is about.
    busy: Option<(String, AuthSource)>,
    pub tx: Option<Sender<Reply>>,
    pub login: Option<SessionId>,
    /// The profile whose removal waits for `rustermd`, and the number of the
    /// question. It is gone when the user leaves the page.
    removing: Option<(String, u64)>,
}
pub(crate) struct Reply(String, AuthSource, bool, Result<&'static str, String>);

fn go(h: &mut Rusterm, page: Page) {
    let p = &mut h.panel;
    p.page = page;
    p.removing = None;
    p.note.clear();
    p.error = false;
    match page {
        Page::New => p.name.clear(),
        Page::Rename => p.name = h.profiles[h.profile_index].profile.name.clone(),
        Page::Copy => {
            p.from = usize::from(h.profile_index == 0);
            p.selected.clear();
            p.filter.clear();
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
fn pill(id: &str, label: &str, style: Style, ink: Color) -> V {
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
        .id(id),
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
    )
}
/// The button of a step that removes something.
fn red(id: &str, label: &str, press: Action) -> V {
    let style = Style::row().background(ERROR).state_layer(SURFACE_LOWEST);
    pill(id, label, style, SURFACE_LOWEST)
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
fn auth_job(h: &mut Rusterm, method: AuthSource, job: Job) {
    let Some(tx) = h.panel.tx.clone() else {
        fail(h, "Unavailable in sample mode.");
        return;
    };
    if h.panel.busy.is_some() {
        return;
    }
    let mut binding = h.profile.binding();
    if !h.profile.native() {
        binding.auth_source = method
    }
    let removed = matches!(job, Job::Logout | Job::Remove);
    h.panel.busy = Some((binding.profile_id.clone(), method));
    h.panel.note = "Checking Claude Code…".into();
    h.panel.error = false;
    std::thread::spawn(move || {
        let result = job.execute(&binding);
        tx.send(Reply(binding.profile_id, method, removed, result));
    });
}
pub(crate) fn receive(h: &mut Rusterm, reply: Reply) {
    let Reply(id, method, removed, result) = reply;
    h.panel.busy = None;
    let Some(p) = h.profiles.iter_mut().find(|p| p.profile.id == id) else {
        return;
    };
    if result.is_ok() {
        match method {
            AuthSource::OAuth => p.oauth_verified = Some(!removed),
            AuthSource::ApiKey => p.key_verified = Some(!removed),
            AuthSource::Native => {}
        }
    } else if !removed && method == AuthSource::OAuth {
        p.oauth_verified = Some(false);
    }
    if result.is_ok() && !p.profile.native() && !removed && !p.profile.configured {
        p.profile.source = method;
        p.profile.configured = true;
    }
    if h.profile.id == id {
        match result {
            Err(e) => fail(h, e),
            Ok(note) => {
                h.panel.note = note.to_owned();
                h.panel.error = false;
            }
        }
    }
}
fn login(state: Shared, ui: &Ui) -> Action {
    let ui = ui.clone();
    action(move || {
        let Some(s) = &ui else { return };
        let b = state.0.with(|h| h.profile.binding());
        match b
            .login_options()
            .and_then(|o| s.open_tty(o, SessionId::MAX))
        {
            Ok(t) => {
                state.1.update(|h| {
                    go(h, Page::Closed);
                    h.panel.login = t.live;
                });
                s.show(t.live);
                s.focus(t.live);
            }
            Err(e) => state.1.update(|h| fail(h, e)),
        }
    })
}
pub(crate) fn finish_login(state: Shared, s: &Sessions, success: bool) {
    let id = state.0.with(|h| h.panel.login);
    if let Some(id) = id {
        s.hard_close(id);
    }
    state.1.update(|h| {
        h.panel.login = None;
        go(h, Page::Settings);
        if success {
            auth_job(h, AuthSource::OAuth, Job::Check)
        } else {
            fail(
                h,
                "Sign-in cancelled or failed. Your other profiles are unchanged.",
            )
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

fn settings(h: &Rusterm, s: Shared, ui: &Ui) -> Vec<V> {
    let mut rows = vec![inline(
        8.,
        [
            medium(&short(&h.profile.name, 22), 16., PRIMARY),
            spacer(),
            button(
                "profile-new",
                "Add profile…",
                ON_SURFACE,
                open(s, Page::New),
            ),
            button(
                "profile-dense",
                if h.profile.compact {
                    "✓ Compact"
                } else {
                    "Compact"
                },
                ON_SURFACE,
                action(move || s.1.update(|h| h.profile.compact = !h.profile.compact)),
            ),
        ],
    )];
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
    } else if h.profiles.len() > 1 {
        rows.push(button(
            "profile-copy",
            "Copy workspaces…",
            ON_SURFACE,
            open(s, Page::Copy),
        ));
    }
    rows.push(mono("CLAUDE CODE", 11., ON_SURFACE_VARIANT));
    if h.profile.native() {
        rows.push(text(
            "Default uses your existing ~/.claude settings and login.",
            12.,
            ON_SURFACE_VARIANT,
        ));
    }
    if !h.profile.native() {
        rows.push(text(
            "For enterprise sign-in, choose OAuth and follow Claude Code in your browser.",
            12.,
            ON_SURFACE_VARIANT,
        ));
    }
    // While a check runs the rows stay, and their buttons do nothing.
    let running = h
        .panel
        .busy
        .as_ref()
        .filter(|(id, _)| *id == h.profile.id)
        .map(|(_, method)| *method);
    let idle = h.panel.busy.is_none();
    let setup = h.profile.configured || h.profile.native();
    let status = |method, verified| {
        let (words, color) = sign_in_status(method, verified, setup, running == Some(method));
        inline(10., [dot(color), medium(words, 13., ON_SURFACE)])
    };
    let act = |id: &str, label: &str, tint, on: bool, press: Action| {
        if on {
            button(id, label, tint, press)
        } else {
            disabled(id, label)
        }
    };
    let signed_out = h.oauth_verified == Some(false) || (h.oauth_verified.is_none() && !setup);
    rows.push(inline(
        6.,
        [
            status(AuthSource::OAuth, h.oauth_verified),
            spacer(),
            act("profile-login", "Sign in", PRIMARY, idle, login(s, ui)),
            act(
                "profile-check",
                "Check login",
                ON_SURFACE,
                idle,
                action(move || s.1.update(|h| auth_job(h, AuthSource::OAuth, Job::Check))),
            ),
            act(
                "profile-logout",
                "Sign out",
                ON_SURFACE,
                idle && !signed_out,
                open(s, Page::SignOut),
            ),
        ],
    ));
    if !h.profile.native() {
        let no_key = h.key_verified == Some(false) || (h.key_verified.is_none() && !setup);
        rows.push(inline(
            6.,
            [
                status(AuthSource::ApiKey, h.key_verified),
                spacer(),
                act(
                    "profile-key",
                    "Add or replace…",
                    ON_SURFACE,
                    idle,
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
                    idle && !no_key,
                    open(s, Page::RemoveKey),
                ),
            ],
        ));
    }
    if !h.profile.native() {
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
        if let Some(segments) =
            SegmentedControl::new("profile-source", "Default Claude authentication")
                .width(206.)
                .single_line_labels(true)
                .choices([
                    SegmentedChoice::new("use-oauth", "OAuth", pick(AuthSource::OAuth)),
                    SegmentedChoice::new("use-key", "API Key", pick(AuthSource::ApiKey)),
                ])
                .single(
                    dialog::theme(),
                    if h.profile.source == AuthSource::ApiKey {
                        "use-key"
                    } else {
                        "use-oauth"
                    },
                )
        {
            rows.push(inline(8., [medium(label, 12., color), spacer(), segments]));
        }
        if h.current().is_some() {
            rows.push(inline(
                6.,
                [
                    text(
                        "Both methods share Claude history.",
                        12.,
                        ON_SURFACE_VARIANT,
                    ),
                    spacer(),
                    button("profile-tab", "New tab with…", PRIMARY, open(s, Page::Tab)),
                ],
            ));
        } else {
            rows.push(text(
                "Both methods share Claude history within this profile.",
                12.,
                ON_SURFACE_VARIANT,
            ));
        }
    }
    rows.push(mono("FEATURE FLAGS", 11., ON_SURFACE_VARIANT));
    rows.push(dialog::feature_flag_row_3(
        "profile-auto-nudge",
        "Auto-Ask Nudge",
        if h.features.auto_nudge {
            "Inherits App Settings (On)"
        } else {
            "Inherits App Settings (Off)"
        },
        h.profile.features.auto_nudge,
        move |flag| action(move || s.1.update(|h| h.profile.features.auto_nudge = flag)),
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
                || h.panel.busy.is_some()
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
            let removed = h.profiles.remove(index);
            if !h.pending_mail_deactivations.contains(&removed.profile.id) {
                h.pending_mail_deactivations
                    .push(removed.profile.id.clone());
            }
            if let Some(s) = &ui {
                s.enqueue_mail_deactivation_flush(removed.profile.id);
            }
            go(h, Page::Closed)
        })
    })
}

pub(crate) type DeactFlushReply = (u64, String, Result<(), String>);

const DEACT_FLUSH_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Default)]
pub(crate) struct DeactFlushTracker {
    queued: Vec<String>,
    pending: std::collections::HashMap<String, u64>,
    retry_on_next_save: Vec<String>,
}

impl DeactFlushTracker {
    pub(crate) fn enqueue(&mut self, profile_id: String) {
        self.retry_on_next_save.retain(|id| id != &profile_id);
        if !self.queued.contains(&profile_id) {
            self.queued.push(profile_id);
        }
    }

    pub(crate) fn take_queued(&mut self) -> Vec<String> {
        let mut out = std::mem::take(&mut self.queued);
        for pid in std::mem::take(&mut self.retry_on_next_save) {
            if !out.contains(&pid) {
                out.push(pid);
            }
        }
        out
    }

    pub(crate) fn record_pending(&mut self, profile_id: String, seq: u64) {
        self.pending.insert(profile_id, seq);
    }

    pub(crate) fn take_pending(&mut self, seq: u64, profile_id: &str) -> bool {
        if self.pending.get(profile_id) == Some(&seq) {
            self.pending.remove(profile_id);
            true
        } else {
            false
        }
    }

    pub(crate) fn mark_retry(&mut self, profile_id: String) {
        if !self.queued.contains(&profile_id) && !self.retry_on_next_save.contains(&profile_id) {
            self.retry_on_next_save.push(profile_id);
        }
    }
}

#[cfg(test)]
type DeactFlushObserver = std::sync::mpsc::SyncSender<DeactFlushReply>;

#[cfg(test)]
thread_local! {
    static DEACT_FLUSH_OBSERVER: std::cell::RefCell<Option<DeactFlushObserver>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) fn dispatch_save_if_changed(
    sessions: &Sessions,
    saver: &crate::store::Saver,
    next: Option<crate::store::Saved>,
    deact_tx: &Sender<DeactFlushReply>,
) {
    if let Some(next) = next {
        let queued_deact = sessions.take_queued_mail_deactivations();
        let flushable: Vec<String> = queued_deact
            .into_iter()
            .filter(|pid| next.pending_mail_deactivations.iter().any(|id| id == pid))
            .collect();
        if flushable.is_empty() {
            saver.save(next);
        } else {
            for pid in flushable {
                flush_deactivation(sessions, saver, pid, next.clone(), deact_tx.clone());
            }
        }
    }
}

pub(crate) fn handle_deactivation_flush_reply(
    (seq, profile_id, result): DeactFlushReply,
    still_pending: impl FnOnce(&str) -> bool,
    sessions: &Sessions,
) {
    if !sessions.take_mail_deactivation_pending(seq, &profile_id) {
        return;
    }
    if result.is_ok() {
        if still_pending(&profile_id) {
            sessions.deactivate_mail_profile(&profile_id);
        }
    } else if still_pending(&profile_id) {
        sessions.mark_mail_deactivation_retry(profile_id);
    }
}

pub(crate) fn flush_deactivation(
    sessions: &Sessions,
    saver: &crate::store::Saver,
    profile_id: String,
    saved: crate::store::Saved,
    answer: Sender<DeactFlushReply>,
) {
    static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
    sessions.record_mail_deactivation_pending(profile_id.clone(), seq);
    #[cfg(test)]
    let observer = DEACT_FLUSH_OBSERVER.with(|slot| slot.borrow().clone());
    let (done, result) = std::sync::mpsc::channel();
    saver.flush(saved, done);
    let retry_id = profile_id.clone();
    let spawned = std::thread::Builder::new()
        .name("mail-deact-flush-wait".into())
        .spawn(move || {
            use std::sync::mpsc::RecvTimeoutError;
            let outcome = result.recv_timeout(DEACT_FLUSH_WAIT).unwrap_or_else(|err| {
                Err(match err {
                    RecvTimeoutError::Timeout => "writing workspaces took too long",
                    RecvTimeoutError::Disconnected => "the workspace saver has ended",
                }
                .to_owned())
            });
            #[cfg(test)]
            if let Some(obs) = observer {
                let _ = obs.try_send((seq, profile_id.clone(), outcome.clone()));
            }
            answer.send((seq, profile_id, outcome));
        });
    if spawned.is_err() && sessions.take_mail_deactivation_pending(seq, &retry_id) {
        sessions.mark_mail_deactivation_retry(retry_id);
    }
}

#[cfg(test)]
mod saver_ack_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn remove_profile_must_not_deactivate_mail_before_saver_confirms() {
        const WORK_PROFILE_ID: &str = "prof-work-unflushed";
        const WORK_TAB_ID: &str = "00000000-0000-4000-8000-0000000000f1";

        let (_temp, store, hub, _peer_a, sync_done_rx, _guard) =
            crate::mailbox::rpc::tests::setup_begin_hub_fixture("saver-before-deact", None, None);
        store
            .register_route(
                WORK_PROFILE_ID,
                WORK_TAB_ID,
                "ws-work",
                "work-tab",
                Some(71),
            )
            .expect("register Work route");

        let work_profile = crate::profiles::Profile {
            id: WORK_PROFILE_ID.into(),
            name: "Work".into(),
            ..Default::default()
        };
        let default_profile = crate::profiles::Profile::default();
        let mut rusterm = Rusterm::new(vec![]);
        rusterm.profiles = vec![
            crate::profiles::ProfileState {
                profile: default_profile,
                ..Default::default()
            },
            crate::profiles::ProfileState {
                profile: work_profile,
                ..Default::default()
            },
        ];
        rusterm.select_profile(1);

        let work_still_active = std::rc::Rc::new(std::cell::Cell::new(None));
        let observed = std::rc::Rc::clone(&work_still_active);
        let removed_count = std::rc::Rc::new(std::cell::Cell::new(None));
        let observed_count = std::rc::Rc::clone(&removed_count);
        let has_pending = std::rc::Rc::new(std::cell::Cell::new(false));
        let observed_pending = std::rc::Rc::clone(&has_pending);
        let hub_for_app = Arc::clone(&hub);
        let store_for_check = Arc::clone(&store);
        let sync_rx = std::rc::Rc::new(std::cell::RefCell::new(Some(sync_done_rx)));
        let rusterm_slot = std::cell::RefCell::new(Some(rusterm));

        let app = crate::WeaveApp::new(
            || {},
            move |cx| {
                let (woken, _inbox) = cx.channel();
                let (answered, _answers) = cx.channel();
                let (telemetry_tx, _telemetry_rx) = cx.channel();
                let (sys_tx, _sys_rx) = cx.channel();
                let sessions = Rc::new(Sessions::new_with_daemon(
                    || Err("no shell".to_owned()),
                    crate::Clipboard::memory(),
                    woken,
                    answered,
                    telemetry_tx,
                    sys_tx,
                    Arc::new(|_, _| {}),
                    None,
                ));
                sessions.set_mail_hub(Arc::clone(&hub_for_app));
                let rusterm = rusterm_slot.borrow_mut().take().expect("setup runs once");
                let state = crate::signal(rusterm);
                let remove_action = remove_when_idle(state, &Some(Rc::clone(&sessions)), true);
                remove_action();
                let (len, pending) = state.0.with(|h| {
                    (
                        h.profiles.len(),
                        h.pending_mail_deactivations
                            .iter()
                            .any(|id| id == WORK_PROFILE_ID),
                    )
                });
                observed_count.set(Some(len));
                observed_pending.set(pending);
                // Drain at most one sync cycle if removal prematurely deactivated mail.
                if let Some(rx) = sync_rx.borrow_mut().take() {
                    let _ = rx.recv_timeout(Duration::from_millis(500));
                }
                let caller_work = crate::mailbox::CallerIdentity {
                    channel: store_for_check.config().channel.clone(),
                    profile_id: WORK_PROFILE_ID.to_owned(),
                    tab_id: WORK_TAB_ID.to_owned(),
                    kind: crate::mailbox::CallerKind::Tab,
                };
                observed.set(Some(store_for_check.addresses(&caller_work).is_ok()));
                crate::view_of(cx, state, Some(sessions), None)
            },
        );
        let _rt = surface_app::Runtime::new(app).expect("build headless runtime");
        assert_eq!(
            removed_count.get(),
            Some(1),
            "remove_when_idle must actually remove Work (avoid early-reject false green)"
        );
        assert!(
            has_pending.get(),
            "Work must be recorded in pending_mail_deactivations after removal"
        );
        assert_eq!(
            work_still_active.get(),
            Some(true),
            "Work profile must NOT be deactivated in mailbox store before workspace Saver confirms persistence"
        );
    }

    struct DeactFlushObserverGuard(Option<DeactFlushObserver>);

    impl DeactFlushObserverGuard {
        fn install(observer: DeactFlushObserver) -> Self {
            let prev = DEACT_FLUSH_OBSERVER.with(|slot| slot.borrow_mut().replace(observer));
            Self(prev)
        }
    }

    impl Drop for DeactFlushObserverGuard {
        fn drop(&mut self) {
            let prev = self.0.take();
            DEACT_FLUSH_OBSERVER.with(|slot| {
                *slot.borrow_mut() = prev;
            });
        }
    }

    fn make_two_profile_rusterm(profile_id: &str, name: &str) -> Rusterm {
        let work_profile = crate::profiles::Profile {
            id: profile_id.into(),
            name: name.into(),
            ..Default::default()
        };
        let mut rusterm = Rusterm::new(vec![]);
        rusterm.profiles = vec![
            crate::profiles::ProfileState {
                profile: crate::profiles::Profile::default(),
                ..Default::default()
            },
            crate::profiles::ProfileState {
                profile: work_profile,
                ..Default::default()
            },
        ];
        rusterm.select_profile(1);
        rusterm
    }

    #[test]
    fn two_windows_same_thread_must_not_steal_queued_deactivation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;

        const WAIT_LIMIT: Duration = Duration::from_secs(5);
        const SHARED_PROFILE_ID: &str = "prof-shared-work";
        const TAB_A: &str = "00000000-0000-4000-8000-0000000000a1";
        const TAB_B: &str = "00000000-0000-4000-8000-0000000000b1";

        let (_temp_a, store_a, hub_a, _peer_a, sync_done_a, _guard_a) =
            crate::mailbox::rpc::tests::setup_begin_hub_fixture("saver-iso-win-a", None, None);
        let (_temp_b, store_b, hub_b, _peer_b, _sync_done_b, _guard_b) =
            crate::mailbox::rpc::tests::setup_begin_hub_fixture("saver-iso-win-b", None, None);

        store_a
            .register_route(SHARED_PROFILE_ID, TAB_A, "ws-a", "tab-a", Some(81))
            .expect("register Work route in root A");
        store_b
            .register_route(SHARED_PROFILE_ID, TAB_B, "ws-b", "tab-b", Some(82))
            .expect("register Work route in root B");

        let caller_a = crate::mailbox::CallerIdentity {
            channel: store_a.config().channel.clone(),
            profile_id: SHARED_PROFILE_ID.to_owned(),
            tab_id: TAB_A.to_owned(),
            kind: crate::mailbox::CallerKind::Tab,
        };
        let caller_b = crate::mailbox::CallerIdentity {
            channel: store_b.config().channel.clone(),
            profile_id: SHARED_PROFILE_ID.to_owned(),
            tab_id: TAB_B.to_owned(),
            kind: crate::mailbox::CallerKind::Tab,
        };

        let (obs_tx, obs_rx) = mpsc::sync_channel::<DeactFlushReply>(8);
        let _obs_guard = DeactFlushObserverGuard::install(obs_tx);

        let b_writes = Arc::new(AtomicUsize::new(0));
        let b_writes_w = Arc::clone(&b_writes);
        let (b_wrote_tx, b_wrote_rx) = mpsc::sync_channel::<Vec<String>>(4);
        let saver_b = crate::store::Saver::writing(
            Duration::from_millis(5),
            Duration::from_millis(20),
            None,
            move |saved| {
                b_writes_w.fetch_add(1, Ordering::SeqCst);
                let _ = b_wrote_tx.try_send(saved.pending_mail_deactivations.clone());
                Ok(())
            },
        )
        .expect("start saver B");

        let (a_wrote_tx, a_wrote_rx) = mpsc::sync_channel::<Vec<String>>(4);
        let saver_a = crate::store::Saver::writing(
            Duration::from_millis(5),
            Duration::from_millis(20),
            None,
            move |saved| {
                let _ = a_wrote_tx.try_send(saved.pending_mail_deactivations.clone());
                Ok(())
            },
        )
        .expect("start saver A");

        let rusterm_a_slot =
            std::cell::RefCell::new(Some(make_two_profile_rusterm(SHARED_PROFILE_ID, "Work A")));
        let rusterm_b_slot =
            std::cell::RefCell::new(Some(make_two_profile_rusterm(SHARED_PROFILE_ID, "Work B")));
        let hub_a_for_app = Arc::clone(&hub_a);
        let hub_b_for_app = Arc::clone(&hub_b);
        let store_a_check = Arc::clone(&store_a);
        let store_b_check = Arc::clone(&store_b);
        let sync_a_cell = std::rc::Rc::new(std::cell::RefCell::new(Some(sync_done_a)));
        let result_cell = std::rc::Rc::new(std::cell::RefCell::new(None));
        let result_out = std::rc::Rc::clone(&result_cell);

        let app = crate::WeaveApp::new(
            || {},
            move |cx| {
                let (woken_a, _) = cx.channel();
                let (answered_a, _) = cx.channel();
                let (tel_a, _) = cx.channel();
                let (sys_a, _) = cx.channel();
                let sessions_a = Rc::new(Sessions::new_with_daemon(
                    || Err("no shell".to_owned()),
                    crate::Clipboard::memory(),
                    woken_a,
                    answered_a,
                    tel_a,
                    sys_a,
                    Arc::new(|_, _| {}),
                    None,
                ));
                sessions_a.set_mail_hub(Arc::clone(&hub_a_for_app));

                let (woken_b, _) = cx.channel();
                let (answered_b, _) = cx.channel();
                let (tel_b, _) = cx.channel();
                let (sys_b, _) = cx.channel();
                let sessions_b = Rc::new(Sessions::new_with_daemon(
                    || Err("no shell".to_owned()),
                    crate::Clipboard::memory(),
                    woken_b,
                    answered_b,
                    tel_b,
                    sys_b,
                    Arc::new(|_, _| {}),
                    None,
                ));
                sessions_b.set_mail_hub(Arc::clone(&hub_b_for_app));

                let (deact_tx_a, _deact_rx_a) = cx.channel::<DeactFlushReply>();
                let (deact_tx_b, _deact_rx_b) = cx.channel::<DeactFlushReply>();

                let state_a = crate::signal(rusterm_a_slot.borrow_mut().take().expect("once"));
                let state_b = crate::signal(rusterm_b_slot.borrow_mut().take().expect("once"));
                let mut last_a = None;
                let mut last_b = None;

                // Step 1: Window A removes its profile and enqueues a deactivation flush.
                remove_when_idle(state_a, &Some(Rc::clone(&sessions_a)), true)();

                // Step 2: Before Window A saves, Window B has an unrelated change and runs
                // the real shared save dispatcher on the same UI thread.
                state_b.1.update(|h| h.inspector_open = !h.inspector_open);
                let next_b = state_b.0.with(|h| next_if_changed(&mut last_b, h));
                dispatch_save_if_changed(&sessions_b, &saver_b, next_b, &deact_tx_b);
                let b_saved_pending = b_wrote_rx
                    .recv_timeout(WAIT_LIMIT)
                    .expect("saver B must persist Window B change");
                let b_stole_flush = obs_rx.recv_timeout(Duration::from_millis(200)).ok();
                if let Some(reply_b) = b_stole_flush.clone() {
                    handle_deactivation_flush_reply(
                        reply_b,
                        |pid| {
                            state_b
                                .0
                                .with(|h| h.pending_mail_deactivations.iter().any(|id| id == pid))
                        },
                        &sessions_b,
                    );
                }

                // Step 3: Now Window A runs the real save dispatcher and handles its flush reply.
                let next_a = state_a.0.with(|h| next_if_changed(&mut last_a, h));
                dispatch_save_if_changed(&sessions_a, &saver_a, next_a, &deact_tx_a);
                let a_saved_pending = a_wrote_rx
                    .recv_timeout(WAIT_LIMIT)
                    .expect("saver A must persist Window A removal");
                let a_flush_reply = obs_rx.recv_timeout(Duration::from_millis(200)).ok();
                if let Some(reply_a) = a_flush_reply.clone() {
                    handle_deactivation_flush_reply(
                        reply_a,
                        |pid| {
                            state_a
                                .0
                                .with(|h| h.pending_mail_deactivations.iter().any(|id| id == pid))
                        },
                        &sessions_a,
                    );
                    if let Some(rx) = sync_a_cell.borrow_mut().take() {
                        let _ = rx.recv_timeout(WAIT_LIMIT);
                    }
                }

                *result_out.borrow_mut() = Some((
                    b_saved_pending,
                    b_stole_flush,
                    a_saved_pending,
                    a_flush_reply,
                    store_a_check.addresses(&caller_a).is_ok(),
                    store_b_check.addresses(&caller_b).is_ok(),
                    b_writes.load(Ordering::SeqCst),
                ));

                crate::view_of(cx, state_a, Some(sessions_a), None)
            },
        );
        let _rt = surface_app::Runtime::new(app).expect("build headless runtime");

        let (
            b_saved_pending,
            b_stole_flush,
            a_saved_pending,
            a_flush_reply,
            a_still_active,
            b_still_active,
            b_write_count,
        ) = result_cell
            .borrow_mut()
            .take()
            .expect("test must capture window A/B outcome");

        assert!(b_write_count >= 1, "window B must have executed a save");
        assert!(
            b_saved_pending.is_empty(),
            "window B saved snapshot must not carry window A's pending deactivation: {b_saved_pending:?}"
        );
        assert!(
            a_saved_pending.iter().any(|id| id == SHARED_PROFILE_ID),
            "window A saved snapshot must contain its own removed profile"
        );
        assert!(
            b_stole_flush.is_none(),
            "window B must NOT steal window A's queued deactivation flush: {b_stole_flush:?}"
        );
        assert!(
            a_flush_reply.is_some(),
            "window A must receive its own deactivation flush reply after saving"
        );
        assert!(
            b_still_active,
            "root B profile with the same id must stay active when window A removes its profile"
        );
        assert!(
            !a_still_active,
            "root A profile must be deactivated after window A's save succeeds"
        );
    }

    #[test]
    fn saver_flush_failure_then_next_save_success_deactivates_without_reopen() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;

        const WAIT_LIMIT: Duration = Duration::from_secs(5);
        const WORK_PROFILE_ID: &str = "prof-work-retry-saver";
        const WORK_TAB_ID: &str = "00000000-0000-4000-8000-0000000000c1";

        let (_temp, store, hub, _peer, sync_done_rx, _guard) =
            crate::mailbox::rpc::tests::setup_begin_hub_fixture(
                "saver-retry-no-reopen",
                None,
                None,
            );
        store
            .register_route(WORK_PROFILE_ID, WORK_TAB_ID, "ws-r", "work-r", Some(83))
            .expect("register Work route");
        let caller_work = crate::mailbox::CallerIdentity {
            channel: store.config().channel.clone(),
            profile_id: WORK_PROFILE_ID.to_owned(),
            tab_id: WORK_TAB_ID.to_owned(),
            kind: crate::mailbox::CallerKind::Tab,
        };

        let (obs_tx, obs_rx) = mpsc::sync_channel::<DeactFlushReply>(8);
        let _obs_guard = DeactFlushObserverGuard::install(obs_tx);

        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_w = Arc::clone(&attempts);
        let (ok_tx, ok_rx) = mpsc::sync_channel::<()>(2);
        let saver = crate::store::Saver::writing(
            Duration::from_millis(5),
            Duration::from_millis(20),
            None,
            move |_saved| {
                let n = attempts_w.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Err(std::io::Error::other("injected first save failure"))
                } else {
                    let _ = ok_tx.try_send(());
                    Ok(())
                }
            },
        )
        .expect("start controllable saver");

        let rusterm_slot =
            std::cell::RefCell::new(Some(make_two_profile_rusterm(WORK_PROFILE_ID, "Work")));
        let hub_for_app = Arc::clone(&hub);
        let store_check = Arc::clone(&store);
        let sync_cell = std::rc::Rc::new(std::cell::RefCell::new(Some(sync_done_rx)));
        let result_cell = std::rc::Rc::new(std::cell::RefCell::new(None));
        let result_out = std::rc::Rc::clone(&result_cell);

        let app = crate::WeaveApp::new(
            || {},
            move |cx| {
                let (woken, _) = cx.channel();
                let (answered, _) = cx.channel();
                let (tel, _) = cx.channel();
                let (sys, _) = cx.channel();
                let sessions = Rc::new(Sessions::new_with_daemon(
                    || Err("no shell".to_owned()),
                    crate::Clipboard::memory(),
                    woken,
                    answered,
                    tel,
                    sys,
                    Arc::new(|_, _| {}),
                    None,
                ));
                sessions.set_mail_hub(Arc::clone(&hub_for_app));
                let (deact_tx, _deact_rx) = cx.channel::<DeactFlushReply>();
                let state = crate::signal(rusterm_slot.borrow_mut().take().expect("once"));
                let mut last = None;

                // Attempt 1: removal flushes, Saver fails.
                remove_when_idle(state, &Some(Rc::clone(&sessions)), true)();
                let next1 = state.0.with(|h| next_if_changed(&mut last, h));
                dispatch_save_if_changed(&sessions, &saver, next1, &deact_tx);
                let reply1 = obs_rx
                    .recv_timeout(WAIT_LIMIT)
                    .expect("first flush must report failure");
                assert!(reply1.2.is_err(), "first flush must fail as injected");
                handle_deactivation_flush_reply(
                    reply1,
                    |pid| {
                        state
                            .0
                            .with(|h| h.pending_mail_deactivations.iter().any(|id| id == pid))
                    },
                    &sessions,
                );
                let active_after_fail = store_check.addresses(&caller_work).is_ok();

                // Attempt 2: next unrelated change persists successfully without reopening.
                state.1.update(|h| h.inspector_open = !h.inspector_open);
                let next2 = state.0.with(|h| next_if_changed(&mut last, h));
                dispatch_save_if_changed(&sessions, &saver, next2, &deact_tx);
                ok_rx
                    .recv_timeout(WAIT_LIMIT)
                    .expect("second save must succeed");
                if let Ok(reply2) = obs_rx.recv_timeout(Duration::from_millis(200)) {
                    handle_deactivation_flush_reply(
                        reply2,
                        |pid| {
                            state
                                .0
                                .with(|h| h.pending_mail_deactivations.iter().any(|id| id == pid))
                        },
                        &sessions,
                    );
                    if let Some(rx) = sync_cell.borrow_mut().take() {
                        let _ = rx.recv_timeout(WAIT_LIMIT);
                    }
                }
                let active_after_retry = store_check.addresses(&caller_work).is_ok();

                *result_out.borrow_mut() = Some((
                    active_after_fail,
                    active_after_retry,
                    attempts.load(Ordering::SeqCst),
                ));
                crate::view_of(cx, state, Some(sessions), None)
            },
        );
        let _rt = surface_app::Runtime::new(app).expect("build headless runtime");

        let (active_after_fail, active_after_retry, total_attempts) = result_cell
            .borrow_mut()
            .take()
            .expect("test must capture retry outcome");
        assert!(total_attempts >= 2, "saver must have attempted twice");
        assert!(
            active_after_fail,
            "profile must stay active after the first flush failure"
        );
        assert!(
            !active_after_retry,
            "after a subsequent save succeeds without reopening, the pending deactivation must be completed"
        );
    }

    #[test]
    fn stale_ack_must_not_clear_newer_pending_or_cross_roots() {
        use std::sync::mpsc;

        const WAIT_LIMIT: Duration = Duration::from_secs(5);
        const SAME_ID: &str = "prof-same-id-across-roots";

        let (obs_tx, obs_rx) = mpsc::sync_channel::<DeactFlushReply>(8);
        let _obs_guard = DeactFlushObserverGuard::install(obs_tx);

        let saver = crate::store::Saver::writing(
            Duration::from_millis(5),
            Duration::from_millis(20),
            None,
            |_saved| Ok(()),
        )
        .expect("start ok saver");
        let mut last = None;
        let saved =
            next_if_changed(&mut last, &Rusterm::new(vec![])).expect("initial saved snapshot");

        let seqs = std::rc::Rc::new(std::cell::RefCell::new(None));
        let seqs_out = std::rc::Rc::clone(&seqs);

        let app = crate::WeaveApp::new(
            || {},
            move |cx| {
                let (woken_a, _) = cx.channel();
                let (answered_a, _) = cx.channel();
                let (tel_a, _) = cx.channel();
                let (sys_a, _) = cx.channel();
                let sessions_a = Sessions::new_with_daemon(
                    || Err("no shell".to_owned()),
                    crate::Clipboard::memory(),
                    woken_a,
                    answered_a,
                    tel_a,
                    sys_a,
                    Arc::new(|_, _| {}),
                    None,
                );
                let (woken_b, _) = cx.channel();
                let (answered_b, _) = cx.channel();
                let (tel_b, _) = cx.channel();
                let (sys_b, _) = cx.channel();
                let sessions_b = Sessions::new_with_daemon(
                    || Err("no shell".to_owned()),
                    crate::Clipboard::memory(),
                    woken_b,
                    answered_b,
                    tel_b,
                    sys_b,
                    Arc::new(|_, _| {}),
                    None,
                );
                let (deact_tx_a, _) = cx.channel::<DeactFlushReply>();
                let (deact_tx_b, _) = cx.channel::<DeactFlushReply>();

                // Single-root stale ACK control: seq1 superseded by seq2.
                flush_deactivation(
                    &sessions_a,
                    &saver,
                    "prof-stale-single".to_owned(),
                    saved.clone(),
                    deact_tx_a.clone(),
                );
                let (seq1, id1, res1) = obs_rx
                    .recv_timeout(WAIT_LIMIT)
                    .expect("single stale flush 1");
                assert!(res1.is_ok() && id1 == "prof-stale-single");

                flush_deactivation(
                    &sessions_a,
                    &saver,
                    "prof-stale-single".to_owned(),
                    saved.clone(),
                    deact_tx_a.clone(),
                );
                let (seq2, id2, res2) = obs_rx
                    .recv_timeout(WAIT_LIMIT)
                    .expect("single stale flush 2");
                assert!(res2.is_ok() && id2 == "prof-stale-single" && seq2 != seq1);

                let stale_ignored =
                    !sessions_a.take_mail_deactivation_pending(seq1, "prof-stale-single");
                let fresh_accepted =
                    sessions_a.take_mail_deactivation_pending(seq2, "prof-stale-single");

                // Cross-root same profile id: flushing B must NOT overwrite A's pending seq.
                flush_deactivation(
                    &sessions_a,
                    &saver,
                    SAME_ID.to_owned(),
                    saved.clone(),
                    deact_tx_a,
                );
                let (seq_a, id_a, res_a) =
                    obs_rx.recv_timeout(WAIT_LIMIT).expect("root A flush reply");
                assert!(res_a.is_ok() && id_a == SAME_ID);

                flush_deactivation(
                    &sessions_b,
                    &saver,
                    SAME_ID.to_owned(),
                    saved.clone(),
                    deact_tx_b,
                );
                let (seq_b, id_b, res_b) =
                    obs_rx.recv_timeout(WAIT_LIMIT).expect("root B flush reply");
                assert!(res_b.is_ok() && id_b == SAME_ID && seq_b != seq_a);

                let root_a_preserved = sessions_a.take_mail_deactivation_pending(seq_a, SAME_ID);
                let root_b_preserved = sessions_b.take_mail_deactivation_pending(seq_b, SAME_ID);

                *seqs_out.borrow_mut() = Some((
                    stale_ignored,
                    fresh_accepted,
                    root_a_preserved,
                    root_b_preserved,
                ));

                let state = crate::signal(Rusterm::new(vec![]));
                crate::view_of(cx, state, None, None)
            },
        );
        let _rt = surface_app::Runtime::new(app).expect("build headless runtime");

        let (stale_ignored, fresh_accepted, root_a_preserved, root_b_preserved) = seqs
            .borrow_mut()
            .take()
            .expect("test must capture ACK outcomes");
        assert!(
            stale_ignored,
            "stale seq must not consume newer pending entry"
        );
        assert!(fresh_accepted, "newer seq must still be accepted");
        assert!(
            root_a_preserved,
            "root B flushing the same profile_id must NOT overwrite or drop root A's pending seq"
        );
        assert!(
            root_b_preserved,
            "root B's own pending seq must be accepted"
        );
    }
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
            Page::Settings => 530.,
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
    let mut actions = vec![
        spacer(),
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
    .children([group("", Style::column().gap(10.).padding(4.), rows)])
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
    .children([
        medium(title, 19., ON_SURFACE),
        content,
        text(
            &h.panel.note,
            12.,
            if h.panel.error { ERROR } else { PRIMARY },
        ),
        inline(8., actions),
    ]);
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
    let title = format!("Claude Code sign-in · {}", app.profile.name);
    Some(
        View::new(
            Node::new(Role::Window, &title)
                .id("window")
                .styled(Style::column().padding(12.).gap(12.).background(SURFACE)),
        )
        .children([
            // Room for the traffic lights of the window.
            group("", Style::default().height(Length::Px(16.)), []),
            inline(
                10.,
                [
                    pad(4.),
                    medium(&title, 16., ON_SURFACE),
                    spacer(),
                    button("login-cancel", "Cancel", ON_SURFACE, cancel_login(s, ui)),
                ],
            ),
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
        let verified = |source| Reply(id.clone(), source, false, Ok("verified"));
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
            Reply(id.clone(), AuthSource::ApiKey, true, Ok("removed")),
        );
        assert_eq!(h.key_verified, Some(false));
        receive(&mut h, verified(AuthSource::OAuth));
        assert_eq!(h.profile.source, AuthSource::ApiKey);
        receive(
            &mut h,
            Reply(
                id.clone(),
                AuthSource::OAuth,
                false,
                Err("unavailable".into()),
            ),
        );
        assert!(h.panel.error);
        assert_eq!(h.oauth_verified, Some(false));
        receive(
            &mut h,
            Reply("unknown".into(), AuthSource::OAuth, false, Ok("wrong")),
        );
        assert_eq!(h.panel.note, "unavailable");
    }
}
