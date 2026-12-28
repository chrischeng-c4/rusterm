//! The shell content of the Inspector that types into the shell (#75): Start
//! Claude with a session name, and Resume of a recent session.

use std::path::Path;
use std::time::SystemTime;

use std::cell::RefCell;
use std::rc::Rc;

use surface::{Align, Color, Edges, Length, Node, Role, Style};
use surface_app::{CursorStyle, Key, KeyPress, View};
use surface_material::MaterialSymbol;

use crate::inspector::{fitted, one_line, path_end};
use crate::look::UI_FONT_FAMILY;
use crate::look::{
    ON_SECONDARY_CONTAINER, ON_SURFACE, ON_SURFACE_VARIANT, OUTLINE, PRIMARY, SECONDARY_CONTAINER,
    SURFACE_HIGH, SURFACE_LOWEST, WAITING, WARNING_CONTAINER,
};
use crate::resume_notice::State;
use crate::sessions::{Sessions, Tab};
use crate::start_claude::{
    clean, open_elsewhere, propose, start_line, start_worker, Ask, Facts, Recent, Watch,
};
use crate::terminal::Prompt;
use crate::view::{group, inline, medium, mono, symbol, tab_of, text, type_style, V};
use crate::{Program, Rusterm, Session, Shared, Ui, Workspace};
use weave_desktop::{action, Setup};
use weave_reactive::{effect, ReadSignal, WriteSignal};

/// The text on the Start button.
const ON_PRIMARY: Color = Color::rgb(0x04, 0x12, 0x1a);

/// The width inside the card.
const CARD_INNER: f32 = 288. - 2. * 14.;

/// Why the button is off.
pub(crate) fn reason(prompt: Prompt) -> Option<&'static str> {
    Some(match prompt {
        Prompt::Ready => return None,
        Prompt::NoMark => "this shell does not mark the end of its prompt",
        Prompt::Busy => "a program is running in this tab",
        Prompt::Typed => "something is typed at the prompt; press Enter or Ctrl+C",
        Prompt::Unsure | Prompt::Refused => "the prompt is not ready",
        Prompt::Ended => "the shell has ended",
        Prompt::Unsupported => concat!(
            "the background session is from an older ",
            crate::names::app!()
        ),
    })
}

const BAD_NAME: &str = "a tab cannot have this name";
const BAD_NAME_NOTE: &str = "A tab cannot have this name.";

fn accessible(label: &str, off: Option<&str>) -> String {
    match off {
        None => label.to_owned(),
        Some(reason) => format!("{label} unavailable: {reason}"),
    }
}

/// Makes `button` type a line in the tab, unless it is off. `line` is asked at
/// the click and may answer that there is nothing to type any more.
fn typing(
    button: V,
    off: bool,
    line: impl Fn() -> Option<String> + 'static,
    session: &Session,
    app: &Rusterm,
    ui: &Ui,
) -> V {
    let parts = (ui.clone(), session.live, app.shell_panel.ask.clone());
    let (false, (Some(sessions), Some(id), Some(ask))) = (off, parts) else {
        return button;
    };
    button
        .cursor(CursorStyle::Pointer)
        .on_press(action(move || {
            let (Some(live), Some(line)) = (sessions.live(id), line()) else {
                return;
            };
            // The holder of the terminal checks the prompt again, and writes.
            let _ = ask.send(Ask::Type(live.transport().clone(), line));
            sessions.focus(Some(id));
        }))
}

/// Makes `button` resume `listed`. The guard is asked first, and a refusal
/// shows the notice in the tab.
fn resuming(button: V, off: bool, listed: &str, session: &Session, state: Shared, ui: &Ui) -> V {
    let (false, (Some(sessions), Some(id))) = (off, (ui.clone(), session.live)) else {
        return button;
    };
    let (tab, listed) = (session.tab_id.clone(), listed.to_owned());
    button
        .cursor(CursorStyle::Pointer)
        .on_press(action(move || {
            state
                .1
                .update(|rusterm| rusterm.resume_listed(&tab, &listed, &sessions));
            sessions.focus(Some(id));
        }))
}

/// The session names of the other open tabs, and whose tab has `name`.
fn others<'a>(app: &'a Rusterm, session: &Session) -> Vec<(&'a str, &'a Session)> {
    app.workspaces
        .iter()
        .flat_map(|workspace| &workspace.sessions)
        .filter(|other| other.tab_id != session.tab_id)
        .filter_map(|other| Some((other.session_name.as_deref()?, other)))
        .collect()
}

fn folder_name(session: &Session) -> String {
    session
        .path
        .as_deref()
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn heading(title: &str) -> V {
    medium(title, 11., ON_SURFACE_VARIANT)
}

fn name_field(app: &Rusterm, session: &Session, shown: &str, state: Shared) -> V {
    let chord = app.shell_panel.chord_in_field.clone();
    let tab = session.tab_id.clone();
    let field = View::new(
        crate::look::focusable(
            Role::TextInput,
            "Session name",
            type_style(12., ON_SURFACE, UI_FONT_FAMILY)
                .height(Length::Px(24.))
                .grow(1.),
        )
        .id("inspector-session-name")
        .text(shown),
    )
    .on_key(move |press: &KeyPress| {
        // The press goes on to the field. Only the shortcut steps aside.
        if press.modifiers.meta && (matches!(&press.key, Key::Character(c) if c == "c" || c == "v"))
        {
            chord.set(true);
        }
        None
    })
    .on_input(move |typed| {
        let tab = tab.clone();
        crate::change(state.1, move |rusterm| {
            rusterm.shell_panel.names.insert(tab.clone(), clean(&typed));
        })
    })
    .center_single_line_text();
    group(
        "",
        Style::row()
            .height(Length::Px(36.))
            .radius(12.)
            .padding_edges(Edges {
                left: 12.,
                right: 12.,
                top: 0.,
                bottom: 0.,
            })
            .align(Align::Center)
            .background(SURFACE_LOWEST)
            .border(1., OUTLINE)
            .clip(true),
        [field],
    )
}

/// The lines that say where a number of the name comes from.
fn number_note(base: &str, app: &Rusterm, session: &Session) -> V {
    let holder = others(app, session)
        .into_iter()
        .find(|(name, _)| name.to_lowercase() == base.to_lowercase())
        .map(|(_, other)| {
            let folder = clean(&folder_name(other));
            let program = match other.program {
                Program::Claude => "Claude Code",
                Program::Codex => "Codex",
                Program::Agy => "agy",
                Program::Shell => "Shell",
            };
            format!(" ({folder}, {program})")
        })
        .unwrap_or_default();
    let words = format!(
        "{base} is used by another open tab{holder}. A number is added, so messages reach the \
         right session."
    );
    let body = View::new(
        Node::new(Role::Text, words.clone())
            .text(words.clone())
            .styled(
                // The card less the padding, the icon and the gap.
                type_style(11., WAITING, UI_FONT_FAMILY)
                    .width(Length::Px(CARD_INNER - 16. - 24. - 8.))
                    .wrap(true),
            ),
    );
    V::new(
        Node::new(Role::Group, words)
            .id("inspector-start-note")
            .styled(
                Style::row()
                    .gap(8.)
                    .padding(8.)
                    .radius(12.)
                    .background(WARNING_CONTAINER),
            ),
    )
    .children([
        symbol("inspector-note-icon", MaterialSymbol::Warning, WAITING),
        body,
    ])
}

fn start(app: &Rusterm, session: &Session, state: Shared, ui: &Ui) -> V {
    let facts = app.shell_panel.facts.get(&session.tab_id);
    let workspace = app
        .current()
        .map_or("", |workspace| workspace.name.as_str());
    let taken: Vec<&str> = others(app, session).into_iter().map(|(n, _)| n).collect();
    let proposal = propose(
        session
            .session_name
            .as_deref()
            .or(session.former_name.as_deref()),
        facts.and_then(|facts| facts.worktree.as_deref()),
        workspace,
        &folder_name(session),
        session.branch.as_deref(),
        &taken,
    );
    let edited = app.shell_panel.names.get(&session.tab_id);
    let name = edited.unwrap_or(&proposal.name);
    let auth = session.auth_source;
    let line = start_line(name).map(|line| auth.claude_line(&line));
    // Claude would take a name that the pane cannot have.
    let refused = edited
        .filter(|name| !name.trim().is_empty())
        .is_some_and(|name| crate::pane_name::checked(name).is_err());
    let off = match facts {
        _ if refused => Some(BAD_NAME),
        Some(facts) => reason(facts.prompt),
        None => reason(Prompt::Unsure),
    };

    let note = if refused {
        text(BAD_NAME_NOTE, 11., WAITING)
    } else if edited.is_none() && proposal.name != proposal.base {
        number_note(&proposal.base, app, session)
    } else {
        text(
            "Clear the name to start Claude without a name.",
            11.,
            ON_SURFACE_VARIANT,
        )
    };
    let (fill, color) = if off.is_none() {
        (PRIMARY, ON_PRIMARY)
    } else {
        (OUTLINE, ON_SURFACE_VARIANT)
    };
    let button = V::new(
        crate::look::focusable(
            Role::Button,
            accessible("Start Claude", off),
            Style::row()
                .height(Length::Px(40.))
                .radius(20.)
                .gap(8.)
                .align(Align::Center)
                .justify(Align::Center)
                .background(fill)
                .foreground(color)
                .state_layer(color),
        )
        .id("inspector-start-claude")
        .disabled(off.is_some()),
    )
    .children([
        symbol("inspector-start-icon", MaterialSymbol::PlayArrow, color),
        medium("Start Claude", 13., color),
    ]);
    let typed = line.clone();
    // A pane that Rusterm named keeps its name over another conversation, so
    // another name that is typed here has to reach the pane too.
    let renames = edited.and_then(|name| crate::pane_name::checked(name).ok());
    let tab = session.tab_id.clone();
    let named = session.is_named();
    let button = typing(
        button,
        off.is_some(),
        move || {
            if let (true, Some(_), Some(name)) = (named, &typed, &renames) {
                state.1.update(|rusterm| rusterm.rename_named(&tab, name));
            }
            typed.clone()
        },
        session,
        app,
        ui,
    );
    let command = line.unwrap_or_default();
    // A column of the 11px mono font. One column stays for the ellipsis.
    let columns = (CARD_INNER / 6.6) as usize - 1;
    let preview = V::new(
        Node::new(Role::Group, command.clone())
            .id("inspector-start-command")
            .styled(Style::row().clip(true)),
    )
    .children([mono(&one_line(&command, columns), 11., ON_SURFACE_VARIANT)]);
    let card = group(
        "",
        Style::column()
            .gap(10.)
            .padding(14.)
            .radius(16.)
            .background(SURFACE_HIGH),
        [
            text("Session name", 11., ON_SURFACE_VARIANT),
            name_field(app, session, name, state),
            note,
            button,
            preview,
        ],
    );
    group("", Style::column().gap(8.), [heading("START AGENT"), card])
}

/// How long ago a session was written to.
fn age(modified: SystemTime, now: SystemTime) -> String {
    let seconds = now.duration_since(modified).unwrap_or_default().as_secs();
    match seconds {
        0..=59 => "now".to_owned(),
        60..=3599 => format!("{} min ago", seconds / 60),
        3600..=86_399 => format!("{} h ago", seconds / 3600),
        _ => format!("{} d ago", seconds / 86_400),
    }
}

fn recent(app: &Rusterm, session: &Session, state: Shared, ui: &Ui) -> Option<V> {
    let facts = app.shell_panel.facts.get(&session.tab_id)?;
    if facts.recent.is_empty() {
        return None;
    }
    let off = reason(facts.prompt);
    let now = SystemTime::now();
    let title = if facts.recent.len() == 1 {
        "RECENT SESSION"
    } else {
        "RECENT SESSIONS"
    };
    let rows = facts.recent.iter().enumerate().map(|(index, entry)| {
        let Recent {
            id,
            title,
            modified,
        } = entry;
        let age = format!(" · {}", age(*modified, now));
        // Beside the button; the age is always there.
        let words = format!("{}{age}", path_end(&fitted(title, 140., 13.), 40));
        let color = if off.is_none() {
            ON_SECONDARY_CONTAINER
        } else {
            ON_SURFACE_VARIANT
        };
        let button = V::new(
            crate::look::focusable(
                Role::Button,
                accessible(&format!("Resume {title}"), off),
                Style::row()
                    .height(Length::Px(28.))
                    .radius(14.)
                    .padding_edges(Edges {
                        left: 12.,
                        right: 12.,
                        top: 0.,
                        bottom: 0.,
                    })
                    .shrink(0.)
                    .align(Align::Center)
                    .background(if off.is_none() {
                        SECONDARY_CONTAINER
                    } else {
                        SURFACE_HIGH
                    })
                    .foreground(color)
                    .state_layer(color),
            )
            .id(format!("inspector-resume-{index}"))
            .disabled(off.is_some()),
        )
        .children([medium("Resume", 12., color)]);
        let button = resuming(button, off.is_some(), id, session, state, ui);
        let label = group(
            "",
            Style::row().grow(1.).clip(true),
            [inline(0., [text(&words, 13., ON_SURFACE)])],
        );
        group(
            "",
            Style::row().gap(8.).align(Align::Center),
            [label, button],
        )
    });
    Some(group(
        "",
        Style::column().gap(8.),
        [heading(title)].into_iter().chain(rows),
    ))
}

/// The parts for `session`: none unless it is a shell tab with its shell.
pub(crate) fn parts(app: &Rusterm, session: &Session, state: Shared, ui: &Ui) -> Vec<V> {
    let fallback_or_running = matches!(tab_of(session, ui), Some(Tab::Running { .. }));
    if session.program != Program::Shell
        || session.exit.is_some()
        || session.tty_parent.is_some()
        || !fallback_or_running
    {
        return Vec::new();
    }
    let mut parts = vec![start(app, session, state, ui)];
    parts.extend(recent(app, session, state, ui));
    parts
}

/// Tells the thread which shell tab the panel shows, and takes what it finds.
pub(crate) fn watch(
    cx: &mut Setup,
    state: ReadSignal<Rusterm>,
    set_state: WriteSignal<Rusterm>,
    sessions: &Rc<Sessions>,
) {
    let (found, facts) = cx.channel::<(String, Facts)>();
    let projects = sessions.home().map(|home| home.join(".claude/projects"));
    let home = sessions.home().map(Path::to_path_buf);
    let ask = start_worker(projects, move |tab, facts| {
        found.send((tab, facts));
    });
    set_state.update(|rusterm| rusterm.shell_panel.ask = Some(ask.clone()));
    let sessions = Rc::clone(sessions);
    let watched = RefCell::new(None::<Watch>);
    effect(move || {
        let shown = state.with(|rusterm| {
            // "Resume" of the notice needs the prompt too.
            let noticed = || {
                rusterm
                    .current()
                    .and_then(Workspace::current)
                    .filter(|tab| {
                        rusterm
                            .notice(&tab.tab_id)
                            .is_some_and(|notice| notice.state == State::Free)
                    })
            };
            let session = rusterm
                .inspected()
                .or_else(noticed)
                .filter(|s| s.program == Program::Shell && s.exit.is_none())?;
            let open = open_elsewhere(rusterm, &session.tab_id);
            // `Default` uses the worker's folder.
            let binding = crate::profiles::Binding {
                profile_id: rusterm.profile.id.clone(),
                auth_source: session.auth_source,
            };
            Some((
                session.tab_id.clone(),
                session.path.clone(),
                session.live?,
                open,
                (!rusterm.profile.native()).then_some(binding),
            ))
        });
        let next = shown.and_then(|(tab_id, folder, live, open, binding)| {
            Some(Watch {
                projects: binding
                    .zip(home.as_deref())
                    .map(|(binding, home)| binding.config(home).join("projects")),
                tab_id,
                folder,
                open,
                transport: sessions.live(live)?.transport().clone(),
            })
        });
        if *watched.borrow() != next {
            watched.replace(next.clone());
            let _ = ask.send(Ask::Watch(next));
        }
    });
    cx.receive(facts, move |(tab, facts)| {
        crate::slow_record::came("start facts");
        set_state.update(|rusterm| {
            rusterm.shell_panel.facts.insert(tab, facts);
        });
    });
}
