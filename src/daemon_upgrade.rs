//! The window of a new Rusterm while the rustermd of the previous version runs
//! the tabs. It reads only what every protocol has (`status` and `shutdown`)
//! and the saved file, and it changes neither until the user confirms.

use crate::names::{CLI, DAEMON};
use std::cell::{Cell, RefCell};
use std::io::{self, ErrorKind};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::{Duration, Instant};

use surface::{Align, Color, Insets, Length, Node, Role, Style};
use surface_app::{CursorStyle, ModalDismissal, Queue, Shortcut, View};
use surface_material::MaterialSymbol;
use weave_desktop::{action, Action, Setup, WeaveApp};
use weave_reactive::{signal, ReadSignal, WriteSignal};

use crate::daemon_client::{
    claim_reopen, release_reopen, still_ending_within, DaemonClient, CLIENT_IO_TIMEOUT,
    STOP_TIMEOUT,
};
use crate::look::*;
use crate::stop_check::{Check, Missing};
use crate::view::{group, inline, medium, pad, spacer, symbol, text, V};

const WIDTH: f32 = 600.;

/// What can be known about the tabs. `None` is a number that nothing gave.
#[derive(Clone)]
pub(crate) struct Counts {
    running: Option<usize>,
    saved: Option<Saved>,
}

impl Counts {
    /// Asks the old rustermd and reads the file, so not on the thread of a
    /// window that is there already.
    pub(crate) fn look(socket: &Path, file: Option<&Path>) -> Self {
        Self {
            running: running_tabs(socket),
            saved: file.and_then(saved_tabs),
        }
    }
}

/// The saved tabs of every profile.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Saved {
    pub resumable: usize,
    pub others: usize,
    /// How many of those that resume, resume `agy`.
    pub agy: usize,
    /// The tabs whose `agy` conversation will not come back.
    pub agy_lost: Vec<String>,
}

/// The line that counts the tabs which resume.
pub(crate) fn saved_line(saved: &Saved) -> String {
    let (n, agy) = (saved.resumable, saved.agy);
    let one = n == 1;
    // A window with no `agy` reads as before.
    if agy == 0 {
        return match one {
            true => "1 tab has a saved Claude session ID and resumes its conversation.".to_owned(),
            false => {
                format!("{n} tabs have a saved Claude session ID and resume their conversation.")
            }
        };
    }
    let (tabs, resume) = match one {
        true => ("1 tab has".to_owned(), "resumes"),
        false => (format!("{n} tabs have"), "resume"),
    };
    let claude = match n.saturating_sub(agy) {
        0 => String::new(),
        claude => format!("{claude} Claude, "),
    };
    format!("{tabs} a saved conversation and {resume} it: {claude}{agy} agy.")
}

#[derive(Clone)]
struct Upgrade {
    confirm: bool,
    stopping: bool,
    error: Option<String>,
    /// The look for the Claude sessions that the confirmation shows.
    check: Check,
    /// The answer on screen when the user confirmed.
    then: Option<Check>,
    seq: u64,
    /// Why the ids could not be written, once the user has to be told.
    unsaved: Option<String>,
    /// The saved tabs as the last look left them.
    saved: Option<Saved>,
}

type Shared = (ReadSignal<Upgrade>, WriteSignal<Upgrade>);

/// What the other threads of this window report.
enum Told {
    Looked(u64, Result<Vec<String>, String>, Option<Saved>),
    Stopped(Result<(), String>),
}
type Close = Rc<RefCell<Option<Box<dyn Fn()>>>>;

fn running_tabs(socket: &Path) -> Option<usize> {
    let status = DaemonClient::connect_any_version(socket)
        .and_then(|client| client.status())
        .ok()?;
    Some(status.sessions.len())
}

pub(crate) fn saved_tabs(file: &Path) -> Option<Saved> {
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
    let desks = std::iter::once(&saved).chain(saved["inactive"].as_array().into_iter().flatten());
    let places = crate::resume_guard::Places::current();
    let mut guards = std::collections::HashMap::new();
    let mut counts = Saved::default();
    // One conversation is resumed in one tab only.
    let mut counted = std::collections::HashSet::new();
    for desk in desks {
        let profile = desk["profile"]["id"]
            .as_str()
            .unwrap_or(crate::profiles::DEFAULT);
        let workspaces = desk["workspaces"].as_array().into_iter().flatten();
        for tab in workspaces.flat_map(|w| w["tabs"].as_array().into_iter().flatten()) {
            let claude = ["claude_session_id", "waiting_claude_session_id"];
            let claude: Vec<_> = claude.iter().filter_map(|key| tab[*key].as_str()).collect();
            let agy = &tab["other_agent"];
            let agy = agy["session_id"]
                .as_str()
                .filter(|_| agy["kind"] == crate::other_agent::AGY)
                .filter(|id| crate::other_agent::is_agy_id(id));
            let takes_agy = agy.is_some_and(|agy| {
                let claude: Vec<_> = claude
                    .iter()
                    .copied()
                    .filter(|id| crate::claude_session::is_valid_session_id(id))
                    .collect();
                let of = (&places, profile);
                crate::resume_once::agy_used_last(agy, &claude, of, None, &mut guards)
            });
            let again = takes_agy && !agy.is_some_and(|agy| counted.insert(agy.to_owned()));
            counts.agy += usize::from(takes_agy && !again);
            match claude.is_empty() && agy.is_none() || again {
                true => counts.others += 1,
                false => counts.resumable += 1,
            }
        }
    }
    Some(counts)
}

/// The tabs of the old daemon whose `agy` conversation will not come back.
fn agy_lost(socket: &Path, file: &Path) -> Vec<String> {
    let status = DaemonClient::connect_any_version(socket).and_then(|client| client.status());
    let saved = std::fs::read(file).ok();
    let saved = saved.and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let (Ok(status), Some(saved)) = (status, saved) else {
        return Vec::new();
    };
    let data = crate::agy_scan::default_data_dir();
    // The system names open files by their real path.
    let data = data.map(|dir| std::fs::canonicalize(&dir).unwrap_or(dir));
    let look = |pid| {
        let mut seen = crate::agy_scan::Seen::default();
        if let Some(data) = &data {
            seen.see(pid, &crate::agy_scan::Mac, data);
        }
        seen
    };
    crate::claude_scan::agy_lost_saved(&status, &saved, &look)
}

/// Nothing listens at `socket`: it is gone, or a dead daemon left it.
fn gone(socket: &Path) -> bool {
    !socket.exists()
        || UnixStream::connect(socket).is_err_and(|err| err.kind() == ErrorKind::ConnectionRefused)
}

/// Stops the old daemon and waits until its socket is gone.
pub(crate) fn stop(socket: &Path) -> Result<(), String> {
    stop_within(socket, STOP_TIMEOUT)
}

/// What the window says while it waits for [`stop`].
pub(crate) const STOPPING: &str = concat!(
    "Stopping ",
    crate::names::daemon!(),
    "… This can take up to 30 seconds."
);

fn stop_within(socket: &Path, limit: Duration) -> Result<(), String> {
    if gone(socket) {
        return Ok(());
    }
    let failed = |err: std::io::Error| format!("Could not stop {DAEMON}: {err}");
    // Counted from when the request to stop goes out.
    let mut deadline = Instant::now() + limit;
    let sent = DaemonClient::connect_any_version(socket)
        .and_then(|client| client.shutdown_noting(|| deadline = Instant::now() + limit));
    // A refusal is final. A lost or late answer is not: a daemon that is busy
    // stopping its tabs may give none.
    match sent {
        Err(err) if err.kind() == ErrorKind::Other || crate::peer::refused(&err) => {
            return Err(failed(err))
        }
        _ => {}
    }
    while socket.exists() {
        if Instant::now() >= deadline {
            return Err(concat!(
                "Could not stop ",
                crate::names::daemon!(),
                ": it is still running. Try again."
            )
            .to_owned());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

/// The app bundle that has the program `exe`.
pub(crate) fn bundle_of(exe: &Path) -> Option<&Path> {
    exe.ancestors()
        .find(|path| path.extension().is_some_and(|e| e == "app"))
}

/// Opens this version of Rusterm again, which starts its own rustermd.
///
/// `false` when it could not be started.
pub(crate) fn relaunch() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    // `open -n` keeps the identity of the app bundle.
    let started = match bundle_of(&exe) {
        Some(bundle) => Command::new("/usr/bin/open").arg("-n").arg(bundle).spawn(),
        None => Command::new(&exe).args(std::env::args_os().skip(1)).spawn(),
    };
    if let Err(err) = &started {
        eprintln!("{CLI}: could not reopen: {err}");
    }
    started.is_ok()
}

pub(crate) fn app(
    wake: impl Fn() + Send + Sync + 'static,
    socket: PathBuf,
    file: Option<PathBuf>,
    counts: Counts,
    relaunch: impl Fn() + 'static,
) -> WeaveApp {
    let check = std::sync::Arc::new(save_ids);
    app_with(wake, socket, file, counts, relaunch, check)
}

/// Saves the Claude ids of the tabs, and names those that have none.
type SaveIds =
    std::sync::Arc<dyn Fn(&Path, Option<&Path>) -> Result<Vec<String>, String> + Send + Sync>;

fn save_ids(socket: &Path, file: Option<&Path>) -> Result<Vec<String>, String> {
    let file = file.ok_or(concat!(crate::names::app!(), " cannot find its saved tabs"))?;
    crate::claude_scan::save_claude_ids(socket, file, crate::stop_check::MAX_WAIT)
}

fn app_with(
    wake: impl Fn() + Send + Sync + 'static,
    socket: PathBuf,
    file: Option<PathBuf>,
    counts: Counts,
    relaunch: impl Fn() + 'static,
    check: SaveIds,
) -> WeaveApp {
    WeaveApp::new(wake, move |cx| {
        cx.title(concat!(crate::names::app!(), " · Daemon update required"));
        let close: Close = Rc::default();
        let attached = Rc::clone(&close);
        cx.attach_queue(move |queue: Queue<Action>| {
            *attached.borrow_mut() = Some(Box::new(move || queue.close()));
        });
        let state: Shared = signal(Upgrade {
            confirm: false,
            stopping: false,
            error: None,
            check: Check::Clean,
            then: None,
            seq: 0,
            unsaved: None,
            saved: None,
        });
        let window = Rc::new(Cell::new((1280., 800.)));
        let sized = Rc::clone(&window);
        cx.viewport_changed(move |width, height| sized.replace((width, height)) != (width, height));
        let (told, results) = cx.channel::<Told>();
        let closing = Rc::clone(&close);
        let stopping = (socket.clone(), told.clone());
        let stop_now = move || {
            state.1.update(|s| {
                s.confirm = false;
                s.stopping = true;
                s.error = None;
            });
            let (socket, told) = stopping.clone();
            std::thread::spawn(move || {
                told.send(Told::Stopped(stop(&socket)));
            });
        };
        cx.receive(results, move |told| match told {
            Told::Stopped(Ok(())) => {
                relaunch();
                if let Some(close) = &*closing.borrow() {
                    close();
                }
            }
            Told::Stopped(Err(err)) => state.1.update(|s| {
                s.stopping = false;
                s.error = Some(err);
            }),
            Told::Looked(seq, found, saved) => {
                let asking = state
                    .0
                    .with(|s| s.confirm && s.seq == seq && s.check == Check::Checking);
                if !asking {
                    return;
                }
                // The look names the file when it cannot write it.
                let unwritten = found
                    .as_ref()
                    .err()
                    .filter(|err| err.starts_with("cannot use "))
                    .cloned();
                let told = state.0.with(|s| s.unsaved.is_some());
                let check = match found {
                    Ok(names) if names.is_empty() => Check::Clean,
                    Ok(names) => Check::Missing(Missing {
                        names,
                        // The file cannot say why a tab is listed, and
                        // a listed tab may have an id.
                        doubt: true,
                    }),
                    Err(err) => {
                        eprintln!("{CLI}: could not check the Claude sessions: {err}");
                        Check::Failed
                    }
                };
                let then = state.0.with(|s| s.then.clone());
                state
                    .1
                    .update(|s| (s.saved, s.unsaved) = (saved, unwritten.clone()));
                // Nothing stops before the user was told of ids not written.
                let go = unwritten.is_none() || told;
                if go && then.is_some_and(|then| check == Check::Clean || check == then) {
                    stop_now();
                } else {
                    state
                        .1
                        .update(|s| (s.check, s.then) = (check.clone(), None));
                }
            }
        });
        // Each look writes the ids it finds into the saved file.
        let look = move |confirmed: bool| {
            let seq = state.0.with(|s| s.seq) + 1;
            state.1.update(|s| {
                let shown = std::mem::replace(&mut s.check, Check::Checking);
                s.then = confirmed.then_some(shown);
                s.confirm = true;
                s.seq = seq;
            });
            let (socket, file) = (socket.clone(), file.clone());
            let (check, told) = (check.clone(), told.clone());
            std::thread::spawn(move || {
                let found = check(&socket, file.as_deref());
                let saved = file.as_deref().and_then(|file| {
                    let agy_lost = agy_lost(&socket, file);
                    saved_tabs(file).map(|saved| Saved { agy_lost, ..saved })
                });
                told.send(Told::Looked(seq, found, saved));
            });
        };
        let looking = look.clone();
        let open = action(move || {
            if !state.0.with(|s| s.stopping) {
                looking(false);
            }
        });
        let update = action(move || {
            if state.0.with(|s| !s.stopping && s.check != Check::Checking) {
                look(true);
            }
        });
        let close_window = action(move || {
            if let Some(close) = &*close.borrow() {
                close();
            }
        });
        move || {
            view(
                counts.clone(),
                state,
                window.get(),
                &close_window,
                &open,
                &update,
            )
        }
    })
}

fn tabs(count: usize) -> String {
    if count == 1 {
        "1 tab".to_owned()
    } else {
        format!("{count} tabs")
    }
}

fn line(dot: Color, words: &str) -> V {
    inline(
        10.,
        [
            group(
                "",
                Style::default()
                    .width(Length::Px(8.))
                    .height(Length::Px(8.))
                    .radius(4.)
                    .background(dot),
                [],
            ),
            text(words, 13., ON_SURFACE),
        ],
    )
}

fn pill(id: &str, label: &str, fill: Color, ink: Color, press: Action) -> V {
    View::new(
        crate::look::focusable(
            Role::Button,
            label,
            Style::row()
                .height(Length::Px(36.))
                .radius(18.)
                .align(Align::Center)
                .background(fill)
                .foreground(ink)
                .state_layer(ink),
        )
        .id(id),
    )
    .children([pad(18.), medium(label, 12., ink), pad(18.)])
    .cursor(CursorStyle::Pointer)
    .on_press(press)
}

/// A button that cannot be pressed now.
fn greyed(id: &str, label: &str) -> V {
    View::new(
        crate::look::focusable(
            Role::Button,
            label,
            Style::row()
                .height(Length::Px(36.))
                .radius(18.)
                .align(Align::Center)
                .background(SURFACE_HIGH),
        )
        .id(id),
    )
    .children([pad(18.), medium(label, 12., ON_SURFACE_VARIANT), pad(18.)])
}

/// The confirmation before rustermd is stopped, shared by this window and the
/// update notice of a running window.
pub(crate) fn stop_dialog(
    running: Option<usize>,
    saved: Option<Saved>,
    status: Option<(String, Color)>,
    size: (f32, f32),
    cancel: Action,
    update: Option<Action>,
) -> V {
    let (heading, confirm, first) = match running {
        Some(n) => (
            format!("Stop all {} and update?", tabs(n)),
            format!("Stop {} and update", tabs(n)),
            format!("All {} stop now.", tabs(n)),
        ),
        None => (
            "Stop all tabs and update?".to_owned(),
            "Stop all and update".to_owned(),
            "All terminal tabs stop now.".to_owned(),
        ),
    };
    let message =
        format!("{first} Unsaved work in running programs is lost. This cannot be undone.");
    let mut lines = vec![medium(&heading, 19., ON_SURFACE)];
    lines.push(text(&message, 13., ON_SURFACE_VARIANT));
    let agy_lost = saved.as_ref().map(|saved| saved.agy_lost.clone());
    match saved {
        Some(saved) => {
            lines.push(text(&saved_line(&saved), 13., ON_SURFACE_VARIANT));
            match saved.others {
                0 => {}
                1 => lines.push(text(
                    "1 tab has none and reopens as a plain shell.",
                    13.,
                    ON_SURFACE_VARIANT,
                )),
                n => lines.push(text(
                    &format!("{n} tabs have none and reopen as plain shells."),
                    13.,
                    ON_SURFACE_VARIANT,
                )),
            }
        }
        None => lines.push(text(
            concat!(
                crate::names::app!(),
                " could not read the saved tabs, so it cannot tell which ones resume."
            ),
            13.,
            ON_SURFACE_VARIANT,
        )),
    }
    if let Some((line, color)) = status {
        lines.push(medium(&line, 13., color));
    }
    if let Some(line) = agy_lost.and_then(|lost| crate::stop_check::agy_line_en(&lost)) {
        lines.push(medium(&line, 13., WAITING));
    }
    let cancel = || cancel.clone();
    lines.push(inline(
        8.,
        [
            spacer(),
            pill(
                "upgrade-dialog-cancel",
                "Cancel",
                SECONDARY_CONTAINER,
                ON_SECONDARY_CONTAINER,
                cancel(),
            ),
            match update {
                Some(update) => pill(
                    "upgrade-dialog-confirm",
                    &confirm,
                    ERROR,
                    SURFACE_LOWEST,
                    update,
                ),
                None => greyed("upgrade-dialog-confirm", &confirm),
            },
        ],
    ));
    let width = (size.0 - 24.).clamp(280., 480.);
    let panel = View::new(
        Node::new(Role::Dialog, "Stop and update")
            .id("upgrade-dialog")
            .styled(
                Style::column()
                    .padding(24.)
                    .gap(14.)
                    .width(Length::Px(width))
                    .radius(22.)
                    .background(DIALOG)
                    .absolute(Insets {
                        left: Length::Px((size.0 - width) / 2.),
                        top: Length::Px((size.1 - 260.).max(0.) / 2.),
                        right: Length::Auto,
                        bottom: Length::Auto,
                    }),
            ),
    )
    .children(lines);
    let backdrop = Node::new(Role::Group, "").id("upgrade-backdrop").styled(
        Style::default()
            .background(Color(0, 0, 0, 152))
            .absolute(Insets::all(0.)),
    );
    panel
        .modal_with_backdrop(backdrop, cancel())
        .modal_dismissal(ModalDismissal::Escape)
        .modal_initial_focus("upgrade-dialog-cancel")
}

fn view(
    counts: Counts,
    state: Shared,
    size: (f32, f32),
    close_window: &Action,
    open: &Action,
    update: &Action,
) -> V {
    let now = state.0.get();
    let (running, stopping) = match counts.running {
        Some(n) => (
            format!(
                "{} {} still running. Closing this window does not stop {}.",
                tabs(n),
                if n == 1 { "is" } else { "are" },
                if n == 1 { "it" } else { "them" }
            ),
            format!(
                "Updating stops all {}. Running commands and agent turns end.",
                tabs(n)
            ),
        ),
        None => (
            concat!(crate::names::app!(), " could not count your tabs. They are still running, and closing this window does not stop them.").to_owned(),
            "Updating stops all of them. Running commands and agent turns end.".to_owned(),
        ),
    };
    let mut body = vec![
        group(
            "",
            Style::row().height(Length::Px(56.)),
            [group(
                "",
                Style::row()
                    .width(Length::Px(56.))
                    .height(Length::Px(56.))
                    .radius(18.)
                    .align(Align::Center)
                    .justify(Align::Center)
                    .background(SECONDARY_CONTAINER),
                [symbol(
                    "upgrade-icon",
                    MaterialSymbol::Download,
                    ON_SECONDARY_CONTAINER,
                )],
            )],
        ),
        medium(
            concat!(
                crate::names::app!(),
                " needs a matching version of ",
                crate::names::daemon!()
            ),
            22.,
            ON_SURFACE,
        ),
        text(
            concat!(
                crate::names::app!(),
                " was updated, but the service that runs your tabs (",
                crate::names::daemon!(),
                ") is still the previous version."
            ),
            14.,
            ON_SURFACE_VARIANT,
        ),
        text(
            "This window cannot show your tabs until the service is updated.",
            14.,
            ON_SURFACE_VARIANT,
        ),
        group(
            "",
            Style::column()
                .gap(10.)
                .padding(16.)
                .radius(16.)
                .background(SURFACE_LOWEST),
            [line(DONE, &running), line(WAITING, &stopping)],
        ),
        if now.stopping {
            inline(10., [])
        } else {
            inline(
                10.,
                [
                    pill(
                        "upgrade-close",
                        "Close window",
                        SECONDARY_CONTAINER,
                        ON_SECONDARY_CONTAINER,
                        close_window.clone(),
                    ),
                    pill(
                        "upgrade-stop",
                        "Stop all and update…",
                        PRIMARY,
                        SURFACE_LOWEST,
                        open.clone(),
                    ),
                ],
            )
        },
        text(
            concat!(
                "Afterwards ",
                crate::names::app!(),
                " reopens your tabs. A tab with a saved Claude session ID runs claude --resume."
            ),
            12.,
            ON_SURFACE_VARIANT,
        ),
        text(
            "All other tabs reopen as plain shells in the same folder.",
            12.,
            ON_SURFACE_VARIANT,
        ),
    ];
    if now.stopping {
        body.push(text(STOPPING, 13., PRIMARY));
    }
    if let Some(error) = &now.error {
        body.push(text(error, 13., ERROR));
    }
    let mut children = vec![group(
        "",
        Style::column().width(Length::Px(WIDTH)).gap(14.),
        body,
    )];
    if now.confirm {
        children.push(stop_dialog(
            counts.running,
            now.saved.clone().or_else(|| counts.saved.clone()),
            match (&now.unsaved, crate::stop_check::line_en(&now.check)) {
                (Some(reason), _) => Some((crate::stop_check::unsaved_en(reason), WAITING)),
                (None, line) => line,
            },
            size,
            action(move || state.1.update(|s| s.confirm = false)),
            (now.check != Check::Checking).then(|| update.clone()),
        ));
    }
    View::new(
        Node::new(Role::Window, concat!(crate::names::app!(), " update"))
            .id("window")
            .styled(
                Style::column()
                    .background(SURFACE)
                    .align(Align::Center)
                    .justify(Align::Center),
            ),
    )
    .children(children)
}

/// The window while the previous rustermd, or a program of its tabs, is still
/// ending. It opens no tab; when they have ended it opens Rusterm again. After
/// `limit` it says what to do.
pub(crate) fn still_stopping(
    wake: impl Fn() + Send + Sync + 'static,
    socket: PathBuf,
    relaunch: impl Fn() -> bool + 'static,
    limit: Duration,
) -> WeaveApp {
    WeaveApp::new(wake, move |cx| {
        cx.title(crate::names::APP);
        let close: Close = Rc::default();
        let attached = Rc::clone(&close);
        cx.attach_queue(move |queue: Queue<Action>| {
            *attached.borrow_mut() = Some(Box::new(move || queue.close()));
        });
        let late = signal(false);
        let (told, results) = cx.channel::<Waited>();
        let watched = socket.clone();
        std::thread::spawn(move || {
            let mut deadline = Some(Instant::now() + limit);
            while still_ending_within(&watched, limit) {
                if deadline.is_some_and(|at| Instant::now() >= at) {
                    deadline = None;
                    told.send(Waited::Late);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            told.send(Waited::Gone);
        });
        let close_window = {
            let close = Rc::clone(&close);
            action(move || {
                if let Some(close) = &*close.borrow() {
                    close();
                }
            })
        };
        // The watching thread and "Check again" may both see the end, and so
        // may another waiting window.
        let opened = Cell::new(false);
        let claimed = socket.clone();
        let failed = late.1;
        let go_on = Rc::new(move || {
            if !opened.replace(true) {
                // Another window reopens it, or nothing could.
                if claim_reopen(&claimed) && !relaunch() {
                    // This one stays, so that it can be tried again.
                    release_reopen(&claimed);
                    opened.set(false);
                    failed.set(true);
                    return;
                }
                if let Some(close) = &*close.borrow() {
                    close();
                }
            }
        });
        let again = {
            let go_on = Rc::clone(&go_on);
            action(move || {
                if !still_ending_within(&socket, limit) {
                    go_on();
                }
            })
        };
        cx.receive(results, move |waited| match waited {
            Waited::Late => late.1.set(true),
            Waited::Gone => go_on(),
        });
        move || waiting_view(late.0.get(), &close_window, &again)
    })
}

/// What the watching thread of [`still_stopping`] reports.
enum Waited {
    Late,
    Gone,
}

fn waiting_view(late: bool, close_window: &Action, again: &Action) -> V {
    let mut buttons = vec![close_pill("stopping-close", close_window)];
    if late {
        buttons.push(pill(
            "stopping-again",
            "Check again",
            PRIMARY,
            SURFACE_LOWEST,
            again.clone(),
        ));
    }
    let below = if late {
        concat!(
            "If it stays like this, restart your Mac and open ",
            crate::names::app!(),
            " again."
        )
        .to_owned()
    } else {
        format!("This can take up to {} seconds.", STOP_TIMEOUT.as_secs())
    };
    waiting_page(
        "stopping-icon",
        "Your tabs are still ending",
        [
            concat!(
                crate::names::app!(),
                " was told to stop all tabs, and not all of their programs have ended yet."
            ),
            concat!(
                crate::names::app!(),
                " opens your tabs by itself when they have ended."
            ),
        ],
        buttons,
        &below,
    )
}

fn close_pill(id: &str, close_window: &Action) -> V {
    pill(
        id,
        "Close window",
        SECONDARY_CONTAINER,
        ON_SECONDARY_CONTAINER,
        close_window.clone(),
    )
}

/// A page that goes on by itself.
fn waiting_page(
    icon: &str,
    heading: &str,
    explanation: [&str; 2],
    buttons: Vec<V>,
    below: &str,
) -> V {
    let [first, second] = explanation.map(|words| text(words, 14., ON_SURFACE_VARIANT));
    let body = [
        group(
            "",
            Style::row().height(Length::Px(56.)),
            [group(
                "",
                Style::row()
                    .width(Length::Px(56.))
                    .height(Length::Px(56.))
                    .radius(20.)
                    .align(Align::Center)
                    .justify(Align::Center)
                    .background(SECONDARY_CONTAINER),
                [symbol(
                    icon,
                    MaterialSymbol::HourglassEmpty,
                    ON_SECONDARY_CONTAINER,
                )],
            )],
        ),
        medium(heading, 22., ON_SURFACE),
        first,
        second,
        inline(10., buttons),
        text(below, 12., ON_SURFACE_VARIANT),
    ];
    empty_window().children([group(
        "",
        Style::column().width(Length::Px(WIDTH)).gap(18.),
        body,
    )])
}

fn empty_window() -> V {
    View::new(
        Node::new(Role::Window, crate::names::APP)
            .id("window")
            .styled(
                Style::column()
                    .background(SURFACE)
                    .align(Align::Center)
                    .justify(Align::Center),
            ),
    )
}

/// The window while `rustermd` has not said yet which tabs there are: empty
/// for `quiet`, so that a normal start does not flicker, and then a page that
/// says so. `shortcuts` are the only keys that it takes.
pub(crate) fn no_answer_yet(
    wake: impl Fn() + Send + Sync + 'static,
    quiet: Duration,
    shortcuts: impl Fn() -> Vec<Shortcut<Action>> + 'static,
) -> WeaveApp {
    WeaveApp::new(wake, move |cx| {
        cx.title(crate::window_title(crate::instance_name()));
        let close: Close = Rc::default();
        let attached = Rc::clone(&close);
        cx.attach_queue(move |queue: Queue<Action>| {
            *attached.borrow_mut() = Some(Box::new(move || queue.close()));
        });
        cx.shortcuts(shortcuts);
        let late = signal(false);
        let (told, results) = cx.channel::<()>();
        let waits = std::thread::Builder::new().spawn(move || {
            std::thread::sleep(quiet);
            told.send(());
        });
        if waits.is_err() {
            late.1.set(true);
        }
        cx.receive(results, move |()| late.1.set(true));
        let close_window = action(move || {
            if let Some(close) = &*close.borrow() {
                close();
            }
        });
        move || {
            if !late.0.get() {
                return empty_window();
            }
            waiting_page(
                "waiting-icon",
                "Waiting for your tabs",
                [
                    concat!(
                        crate::names::daemon!(),
                        " runs your tabs in the background, and it has not answered yet."
                    ),
                    concat!(
                        crate::names::app!(),
                        " opens your tabs by itself when it answers. Until then nothing is \
                         started or stopped."
                    ),
                ],
                vec![close_pill("waiting-close", &close_window)],
                "This can take up to 40 seconds.",
            )
        }
    })
}

/// Why the window has no connection to rustermd.
#[derive(Clone, Copy)]
pub(crate) enum Unreachable {
    /// A rustermd listens but does not answer.
    Silent,
    /// The socket is not one of this user.
    Refused,
    /// The window that asked for a restart did not close.
    RestartFailed,
}

/// The error line for a rustermd that does not answer. A read that ran out of
/// time says so in the words of the system, which name neither.
pub(crate) fn silence(error: &io::Error) -> String {
    match error.kind() {
        ErrorKind::WouldBlock | ErrorKind::TimedOut => format!(
            "{DAEMON} did not answer within {} seconds.",
            CLIENT_IO_TIMEOUT.as_secs()
        ),
        _ => error.to_string(),
    }
}

impl Unreachable {
    fn heading(self) -> &'static str {
        match self {
            Self::RestartFailed => concat!(crate::names::app!(), " did not restart"),
            _ => concat!(
                crate::names::app!(),
                " cannot reach ",
                crate::names::daemon!()
            ),
        }
    }

    /// The title of the window.
    fn title(self) -> &'static str {
        match self {
            Self::Silent => concat!(
                crate::names::app!(),
                " · ",
                crate::names::daemon!(),
                " does not answer"
            ),
            Self::Refused => concat!(
                crate::names::app!(),
                " · cannot reach ",
                crate::names::daemon!()
            ),
            Self::RestartFailed => concat!(crate::names::app!(), " · restart did not finish"),
        }
    }

    /// The text between the heading and the error.
    fn explanation(self) -> &'static [&'static str] {
        match self {
            Self::Silent => &[
                concat!(
                    "The service that runs your tabs (",
                    crate::names::daemon!(),
                    ") is there but does not answer."
                ),
                "Nothing was started or stopped. Your tabs may still be running.",
            ],
            Self::Refused => &[
                concat!(
                    "Something else uses the address of the service that runs your tabs (",
                    crate::names::daemon!(),
                    "), \
                 so ",
                    crate::names::app!(),
                    " did not connect."
                ),
                "Nothing was started or stopped.",
            ],
            Self::RestartFailed => &[
                concat!(
                    "The previous ",
                    crate::names::app!(),
                    " window did not close, so this window did not open your tabs."
                ),
                "Nothing was started or stopped. Your tabs are still running.",
            ],
        }
    }
}

/// The window when Rusterm has no connection to a rustermd that may hold the
/// tabs. It starts no shell.
pub(crate) fn unreachable(
    wake: impl Fn() + Send + Sync + 'static,
    why: Unreachable,
    error: String,
    relaunch: impl Fn() + 'static,
) -> WeaveApp {
    WeaveApp::new(wake, move |cx| unreachable_page(cx, why, error, relaunch))
}

/// [`unreachable`], in a window that is already being set up.
pub(crate) fn unreachable_page(
    cx: &mut Setup,
    why: Unreachable,
    error: String,
    relaunch: impl Fn() + 'static,
) -> impl Fn() -> View<Action> {
    cx.title(why.title());
    let close: Close = Rc::default();
    let attached = Rc::clone(&close);
    cx.attach_queue(move |queue: Queue<Action>| {
        *attached.borrow_mut() = Some(Box::new(move || queue.close()));
    });
    let close_window = {
        let close = Rc::clone(&close);
        action(move || {
            if let Some(close) = &*close.borrow() {
                close();
            }
        })
    };
    let again = action(move || {
        relaunch();
        if let Some(close) = &*close.borrow() {
            close();
        }
    });
    move || {
        let body = [
            medium(why.heading(), 22., ON_SURFACE),
            text(why.explanation()[0], 14., ON_SURFACE_VARIANT),
            text(why.explanation()[1], 14., ON_SURFACE_VARIANT),
            text(&error, 13., ERROR),
            inline(
                10.,
                std::iter::once(pill(
                    "unreachable-close",
                    "Close window",
                    SECONDARY_CONTAINER,
                    ON_SECONDARY_CONTAINER,
                    close_window.clone(),
                ))
                // Opening again would skip the wait for the old window.
                .chain((!matches!(why, Unreachable::RestartFailed)).then(|| {
                    pill(
                        "unreachable-again",
                        "Try again",
                        PRIMARY,
                        SURFACE_LOWEST,
                        again.clone(),
                    )
                })),
            ),
        ];
        View::new(
            Node::new(Role::Window, crate::names::APP)
                .id("window")
                .styled(
                    Style::column()
                        .background(SURFACE)
                        .align(Align::Center)
                        .justify(Align::Center),
                ),
        )
        .children([group(
            "",
            Style::column().width(Length::Px(WIDTH)).gap(14.),
            body,
        )])
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    use weave_desktop::testing::Harness;

    use super::*;

    #[test]
    fn the_count_includes_waiting_tabs() {
        let file = std::env::temp_dir().join(format!("hg-count-{}.json", std::process::id()));
        let text = r#"{"workspaces":[{"tabs":[
            {"claude_session_id":"a"},{"waiting_claude_session_id":"b"},{}]}]}"#;
        std::fs::write(&file, text).unwrap();
        let counts = saved_tabs(&file).unwrap();
        assert_eq!((counts.resumable, counts.others), (2, 1));
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn try_again_opens_rusterm_again_once() {
        let opened = Rc::new(Cell::new(0));
        let seen = Rc::clone(&opened);
        let mut harness = Harness::open(900., 620., move |wake| {
            let relaunch = move || seen.set(seen.get() + 1);
            unreachable(
                move || wake.wake(),
                Unreachable::Silent,
                String::new(),
                relaunch,
            )
        });
        harness.draw();
        harness.runtime_mut().activate("unreachable-again").unwrap();
        harness.draw();
        assert_eq!(opened.get(), 1);
        assert!(harness.runtime_mut().take_close());
    }

    type Answers = Arc<Mutex<Vec<Result<Vec<String>, String>>>>;

    /// The screen over a rustermd that is not there, so a stop succeeds at once.
    /// Each look takes the next answer; the last one stays.
    fn screen(answers: Vec<Result<Vec<String>, String>>) -> (Harness, Rc<Cell<bool>>) {
        let reopened = Rc::new(Cell::new(false));
        let seen = Rc::clone(&reopened);
        let answers: Answers = Arc::new(Mutex::new(answers));
        let check: SaveIds = Arc::new(move |_, _| {
            let mut left = answers.lock().unwrap();
            if left.len() > 1 {
                left.remove(0)
            } else {
                left[0].clone()
            }
        });
        let socket = std::env::temp_dir().join("rusterm-no-such-rustermd.sock");
        let harness = Harness::open(1280., 800., move |wake| {
            let counts = Counts::look(&socket, None);
            app_with(
                move || wake.wake(),
                socket,
                None,
                counts,
                move || seen.set(true),
                check,
            )
        });
        (harness, reopened)
    }

    fn text_of(harness: &Harness) -> String {
        let dom = harness.runtime().dom();
        let mut stack = vec![dom.by_id("window").expect("window node")];
        let mut all = String::new();
        while let Some(node) = stack.pop() {
            all.push_str(dom.get(node).unwrap().name());
            all.push('\n');
            stack.extend(dom.children(node));
        }
        all
    }

    /// Draws until `done`, for what comes from another thread.
    fn until(harness: &mut Harness, mut done: impl FnMut(&Harness) -> bool) {
        for _ in 0..200 {
            harness.draw();
            if done(harness) {
                return;
            }
            harness.take_wake(Duration::from_millis(10));
        }
        panic!("never happened: {}", text_of(harness));
    }

    fn press(harness: &mut Harness, id: &str) {
        harness.draw();
        harness.runtime_mut().activate(id).expect(id);
        harness.draw();
    }

    #[test]
    fn a_look_that_finds_nothing_lets_the_confirmed_stop_go_on() {
        let (mut harness, reopened) = screen(vec![Ok(Vec::new())]);
        press(&mut harness, "upgrade-stop");
        until(&mut harness, |h| !text_of(h).contains("Checking Claude"));
        press(&mut harness, "upgrade-dialog-confirm");
        until(&mut harness, |_| reopened.get());
    }

    #[test]
    fn the_confirmation_names_what_cannot_be_resumed_and_looks_again() {
        let (mut harness, reopened) = screen(vec![
            Ok(vec!["a".to_owned()]),
            Ok(vec!["a".to_owned(), "b".to_owned()]),
        ]);
        press(&mut harness, "upgrade-stop");
        until(&mut harness, |h| {
            text_of(h).contains("may not be resumed automatically: a.")
        });
        press(&mut harness, "upgrade-dialog-confirm");
        // The answer changed: it is shown, and nothing stops.
        until(&mut harness, |h| {
            text_of(h).contains("may not be resumed automatically: a, b.")
        });
        assert!(!reopened.get());
        press(&mut harness, "upgrade-dialog-confirm");
        until(&mut harness, |_| reopened.get());
    }

    #[test]
    fn ids_that_could_not_be_written_are_said_before_anything_stops() {
        let (mut harness, reopened) = screen(vec![
            Ok(Vec::new()),
            Err("cannot use /x/workspaces.json: no space left".to_owned()),
        ]);
        press(&mut harness, "upgrade-stop");
        until(&mut harness, |h| !text_of(h).contains("Checking Claude"));
        press(&mut harness, "upgrade-dialog-confirm");
        until(&mut harness, |h| {
            text_of(h).contains("Rusterm could not save the tabs")
        });
        assert!(!reopened.get());
        press(&mut harness, "upgrade-dialog-confirm");
        until(&mut harness, |_| reopened.get());
    }

    #[test]
    fn a_look_that_fails_is_said_and_the_user_decides() {
        let (mut harness, reopened) = screen(vec![Err("no".to_owned())]);
        press(&mut harness, "upgrade-stop");
        until(&mut harness, |h| {
            text_of(h).contains("Rusterm could not check the Claude conversations.")
        });
        assert!(!reopened.get());
        press(&mut harness, "upgrade-dialog-confirm");
        until(&mut harness, |_| reopened.get());
    }
}

#[cfg(test)]
mod stop_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn a_window_that_cannot_reopen_stays_and_gives_up_its_claim() {
        use weave_desktop::testing::Harness;
        let socket = PathBuf::from(format!("/tmp/hg-again-{}.sock", std::process::id()));
        let claim = PathBuf::from(format!("{}.reopen", socket.display()));
        let _ = std::fs::remove_file(&claim);
        let tried = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (count, path) = (std::sync::Arc::clone(&tried), socket.clone());
        // Nothing is recorded: the window goes on at once.
        let mut window = Harness::open(1280., 800., move |wake| {
            still_stopping(
                move || wake.wake(),
                path,
                move || {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    false
                },
                Duration::from_secs(30),
            )
        });
        let tried = || tried.load(std::sync::atomic::Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(20);
        while tried() < 1 {
            assert!(Instant::now() < until, "it never tried");
            let _ = window.take_wake(Duration::from_millis(20));
            window.draw();
        }
        window.draw();
        assert!(!window.runtime_mut().take_close(), "nothing opens Rusterm");
        assert!(!claim.exists(), "no other window can take over");
        window.runtime_mut().activate("stopping-again").unwrap();
        window.draw();
        assert_eq!(tried(), 2);
    }

    /// The time of the look before the stop is not taken from the stop.
    #[test]
    fn the_time_limit_starts_with_the_request_to_stop() {
        let socket = PathBuf::from(format!("/tmp/hg-limit-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let path = socket.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let path = path.clone();
                std::thread::spawn(move || {
                    let reader = BufReader::new(stream.try_clone().unwrap());
                    for line in reader.lines().map_while(Result::ok) {
                        if line.contains("\"status\"") {
                            std::thread::sleep(Duration::from_secs(2));
                            let _ = writeln!(stream, r#"{{"kind":"error","message":"busy"}}"#);
                        } else {
                            let _ = writeln!(stream, r#"{{"kind":"shutdown_ack"}}"#);
                            std::thread::sleep(Duration::from_millis(2500));
                            let _ = std::fs::remove_file(&path);
                        }
                    }
                });
            }
        });
        assert_eq!(stop_within(&socket, Duration::from_secs(4)), Ok(()));
    }
}
