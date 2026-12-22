//! The Tab Inspector (`docs/inspector.md`): the panel at the right of the
//! terminal, the clock of its status line, and the background count of the
//! changed files.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use surface::{Align, Color, Edges, Length, Node, Role, Style};
use surface_app::View;
use surface_material::MaterialSymbol;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::context_usage::Shown;
use crate::look::{
    DIALOG, DONE, ERROR, ERROR_CONTAINER, ON_SECONDARY_CONTAINER, ON_SURFACE, ON_SURFACE_VARIANT,
    PRIMARY, RUNNING, SECONDARY_CONTAINER, SURFACE, SURFACE_HIGH, WAITING, WARNING_CONTAINER,
};
use crate::process_page;
use crate::sessions::Tab;
use crate::terminal::{BlockKind, ExitStatus};
use crate::view::{
    agent_look, group, icon, icon_button, inline, medium, mono, spacer, status_look, symbol,
    tab_of, text, V,
};
use crate::worktree_diff::{inspect, DiffBase};
use crate::{
    close_inspector, open_tab_settings, toggle_inspector, AutoNudgeSource, Program, Rusterm,
    Session, Shared, Status, Ui,
};

/// The width of the panel.
pub(crate) const WIDTH: f32 = 320.;
/// The space inside the panel around its parts.
const PADDING: f32 = 16.;
/// The width of the parts.
const CONTENT: f32 = WIDTH - 2. * PADDING;
/// Between the icon, the title and the close button.
const HEADER_GAP: f32 = 10.;
/// The space between the terminal and the panel.
pub(crate) const SPACE: f32 = 8.;
/// The panel hides when the terminal would get fewer columns than this.
const MIN_COLUMNS: f32 = 60.;
/// The sidebar, the margin of the window, the inset of the terminal pane and
/// the padding inside it.
const BESIDE: f32 = 264. + 8. + 16. + 32.;
/// A cell of the terminal font is this share of the font size wide.
const CELL: f32 = 0.6;

/// Whether a window of `width` has room for the panel at this font size.
pub(crate) fn fits(width: f32, font_size: f32) -> bool {
    width - BESIDE - SPACE - WIDTH >= MIN_COLUMNS * font_size * CELL - 0.001
}

/// How long ago `since` was, in words.
pub(crate) fn elapsed(since: Instant, now: Instant) -> String {
    let seconds = now.saturating_duration_since(since).as_secs();
    match seconds {
        0..=59 => "now".to_owned(),
        60..=3599 => format!("{} min", seconds / 60),
        3600..=86_399 => format!("{} h", seconds / 3600),
        _ => format!("{} d", seconds / 86_400),
    }
}

/// When [`elapsed`] says something else than at `now`.
pub(crate) fn next_change(since: Instant, now: Instant) -> Instant {
    let seconds = now.saturating_duration_since(since).as_secs();
    let step = match seconds {
        0..=3599 => 60,
        3600..=86_399 => 3600,
        _ => 86_400,
    };
    since + Duration::from_secs((seconds / step + 1) * step)
}

/// Whether a character of a report can be shown in a line. A character that
/// turns the direction of the text is not.
fn printable(c: &char) -> bool {
    !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// `text` as one line of at most `columns` columns.
pub(crate) fn one_line(text: &str, columns: usize) -> String {
    let flat: String = text
        .chars()
        .filter(printable)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let line = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut width = 0;
    for (start, grapheme) in line.grapheme_indices(true) {
        width += grapheme.width();
        if width > columns {
            return format!("{}…", &line[..start]);
        }
    }
    line
}

/// A little more than the width of `grapheme` in the UI font, in parts of
/// the font size. Surface cannot measure or elide a text while a view is
/// built.
fn advance(grapheme: &str) -> f32 {
    match grapheme.chars().next().unwrap_or(' ') {
        ' ' => 0.27,
        'i' | 'l' | 'I' | '.' | ',' | ':' | ';' | '\'' | '|' | '!' => 0.31,
        'f' | 'j' | 'r' | 't' | '(' | ')' | '[' | ']' | '{' | '}' | '-' | '/' | '"' => 0.42,
        'm' | 'w' => 0.88,
        'M' | 'W' => 1.0,
        '@' => 1.1,
        '%' => 1.0,
        '0'..='9' => 0.6,
        'A'..='Z' => 0.72,
        'a'..='z' => 0.56,
        c if c.is_ascii() => 0.66,
        c if u32::from(c) >= 0x1f000 => 1.35,
        _ if grapheme.width() > 1 => 1.02,
        _ => 0.92,
    }
}

/// `text` as one line that is at most `width` pixels wide at `size`.
pub(crate) fn fitted(text: &str, width: f32, size: f32) -> String {
    let line = one_line(text, WHOLE);
    let room = width / size;
    let mut used = 0.;
    // Where to cut, so that the ellipsis still fits.
    let mut cut = 0;
    for (start, grapheme) in line.grapheme_indices(true) {
        used += advance(grapheme);
        if used > room {
            return format!("{}…", line[..cut].trim_end());
        }
        if used <= room - 1. {
            cut = start + grapheme.len();
        }
    }
    line
}

/// The end of `path` in at most `columns` columns: the last part of a path
/// says the most.
pub(crate) fn path_end(path: &str, columns: usize) -> String {
    if path.width() <= columns {
        return path.to_owned();
    }
    let mut width = 1;
    let mut start = path.len();
    for (at, grapheme) in path.grapheme_indices(true).rev() {
        width += grapheme.width();
        if width > columns {
            break;
        }
        start = at;
    }
    format!("…{}", &path[start..])
}

/// Calls back once at the time that was last asked for. It is how the words
/// of the elapsed time advance while the terminal says nothing.
pub(crate) struct Ticker {
    ask: mpsc::Sender<Option<Instant>>,
}

impl Ticker {
    pub(crate) fn start(tick: impl Fn() + Send + 'static) -> Self {
        let (ask, asked) = mpsc::channel::<Option<Instant>>();
        // Without the thread the time only advances with the next redraw.
        let _ = thread::Builder::new()
            .name("inspector clock".to_owned())
            .spawn(move || {
                let mut due: Option<Instant> = None;
                loop {
                    let next = match due {
                        None => asked.recv().map_err(|_| RecvTimeoutError::Disconnected),
                        Some(at) => {
                            asked.recv_timeout(at.saturating_duration_since(Instant::now()))
                        }
                    };
                    match next {
                        Ok(at) => due = at,
                        Err(RecvTimeoutError::Timeout) => {
                            due = None;
                            tick();
                        }
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            });
        Self { ask }
    }

    pub(crate) fn at(&self, due: Option<Instant>) {
        let _ = self.ask.send(due);
    }
}

/// The changed files and lines of a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Changes {
    pub files: usize,
    pub additions: usize,
    pub deletions: usize,
}

/// How old the count of the shown folder may get.
const REFRESH: Duration = Duration::from_secs(10);

fn count(folder: &std::path::Path) -> Option<Changes> {
    let diff = inspect(folder, DiffBase::Head).ok()?;
    (!diff.files.is_empty()).then_some(Changes {
        files: diff.files.len(),
        additions: diff.total_additions,
        deletions: diff.total_deletions,
    })
}

/// Counts the changes of the folder that is asked for, on its own thread. It
/// runs git only for that folder, and at most once in [`REFRESH`].
pub(crate) struct ChangesWorker {
    ask: mpsc::Sender<Option<PathBuf>>,
}

impl ChangesWorker {
    /// `found` is called when the count of a folder is another than before.
    pub(crate) fn start(found: impl Fn(PathBuf, Option<Changes>) + Send + 'static) -> Self {
        let (ask, asked) = mpsc::channel::<Option<PathBuf>>();
        let _ = thread::Builder::new()
            .name("inspector changes".to_owned())
            .spawn(move || {
                let mut counted: HashMap<PathBuf, (Instant, Option<Changes>)> = HashMap::new();
                let mut wanted: Option<PathBuf> = None;
                loop {
                    let Some(folder) = &wanted else {
                        match asked.recv() {
                            Ok(next) => wanted = next,
                            Err(_) => return,
                        }
                        continue;
                    };
                    let left = counted.get(folder).map_or(Duration::ZERO, |(at, _)| {
                        REFRESH.saturating_sub(at.elapsed())
                    });
                    match asked.recv_timeout(left) {
                        Ok(next) => wanted = next,
                        Err(RecvTimeoutError::Disconnected) => return,
                        Err(RecvTimeoutError::Timeout) => {
                            let changes = count(folder);
                            let before = counted.get(folder).and_then(|(_, before)| *before);
                            counted.insert(folder.clone(), (Instant::now(), changes));
                            if changes != before {
                                found(folder.clone(), changes);
                            }
                        }
                    }
                }
            });
        Self { ask }
    }

    pub(crate) fn want(&self, folder: Option<PathBuf>) {
        let _ = self.ask.send(folder);
    }
}

/// The button of the context row.
pub(crate) fn toggle_button(app: &Rusterm, state: Shared, ui: &Ui) -> V {
    let fits = app.inspector_fits();
    let (fill, color) = if fits && app.inspector_open {
        (SECONDARY_CONTAINER, ON_SECONDARY_CONTAINER)
    } else if fits {
        (SURFACE, ON_SURFACE_VARIANT)
    } else {
        (SURFACE_HIGH, crate::look::OUTLINE)
    };
    let style = Style::row()
        .width(Length::Px(32.))
        .height(Length::Px(32.))
        .radius(16.)
        .align(Align::Center)
        .justify(Align::Center)
        .background(fill)
        .foreground(color)
        .state_layer(ON_SURFACE);
    let name = if fits {
        "Toggle Inspector"
    } else {
        "Inspector unavailable: terminal too narrow"
    };
    let art = symbol("inspector-toggle-symbol", MaterialSymbol::Dashboard, color);
    let button = V::new(
        Node::new(Role::Button, name)
            .id("inspector-toggle-btn")
            .disabled(!fits)
            .styled(style),
    )
    .children([art]);
    if fits {
        button
            .cursor(surface_app::CursorStyle::Pointer)
            .on_press(toggle_inspector(state, ui))
    } else {
        button
    }
}

/// A named box, so that a test and a screen reader can find a part.
fn part(id: &str, name: &str, style: Style, children: impl IntoIterator<Item = V>) -> V {
    V::new(Node::new(Role::Group, name).id(id).styled(style)).children(children)
}

fn heading(title: &str) -> V {
    medium(title, 11., ON_SURFACE_VARIANT)
}

fn section(title: &str, lines: impl IntoIterator<Item = V>) -> V {
    group(
        "",
        Style::column().gap(6.),
        [heading(title)].into_iter().chain(lines),
    )
}

/// The program, in the words of the panel.
fn subtitle(session: &Session, tab: Option<&Tab>) -> String {
    match session.program {
        Program::Claude => "Claude Code".to_owned(),
        Program::Codex => "Codex".to_owned(),
        Program::Agy => "agy".to_owned(),
        Program::Shell => match tab {
            Some(Tab::Running {
                fallback: Some(shell),
                ..
            }) => {
                let name = shell.file_name().unwrap_or(shell.as_os_str());
                format!("Shell · {}", name.to_string_lossy())
            }
            Some(Tab::Running { .. }) => "Shell · rush".to_owned(),
            _ => "Shell".to_owned(),
        },
    }
}

fn header(session: &Session, tab: Option<&Tab>, state: Shared, ui: &Ui) -> V {
    let (art, color) = agent_look(session.program);
    let circle = group(
        "",
        Style::row()
            .width(Length::Px(32.))
            .height(Length::Px(32.))
            .radius(16.)
            .align(Align::Center)
            .justify(Align::Center)
            .background(SURFACE_HIGH),
        [symbol("info-agent-icon", art, color)],
    );
    let named = session
        .session_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    // Beside the icon and the close button, and the mark of a session name.
    let room = CONTENT - 2. * 32. - 2. * HEADER_GAP - if named.is_some() { 22. } else { 0. };
    let title = medium(&fitted(session.display_name(), room, 14.), 14., ON_SURFACE);
    let title = match named {
        Some(name) => inline(
            4.,
            [
                symbol("info-session-name-icon", MaterialSymbol::Label, PRIMARY),
                part("info-session-name", name, Style::row(), [title]),
            ],
        ),
        None => part("inspector-title", session.name(), Style::row(), [title]),
    };
    let words = group(
        "",
        Style::column().grow(1.).clip(true),
        [
            title,
            part(
                "info-agent",
                session.program.label(),
                Style::row(),
                [text(&subtitle(session, tab), 11., ON_SURFACE_VARIANT)],
            ),
        ],
    );
    let close = icon_button(
        "inspector-close-btn",
        "Close Inspector",
        32.,
        MaterialSymbol::Close,
    )
    .on_press(close_inspector(state, ui));
    group(
        "",
        Style::row().gap(HEADER_GAP).align(Align::Center),
        [circle, words, close],
    )
}

/// The words, the icon and the colors of the status line.
fn status_words(session: &Session) -> (String, Status, Color) {
    let status = match session.exit {
        Some(exit) => {
            let (words, status) = match exit {
                ExitStatus::Code(0) => ("Exited".to_owned(), Status::Done),
                ExitStatus::Code(code) => (format!("Failed · exit {code}"), Status::Failed),
                ExitStatus::Signal(signal) => (format!("Failed · signal {signal}"), Status::Failed),
            };
            return (words, status, fill_of(status));
        }
        None => session.status,
    };
    let words = match (status, session.block_kind) {
        (Status::Waiting, Some(BlockKind::Permission)) => "Waiting for permission",
        (Status::Waiting, Some(BlockKind::Auth)) => "Waiting for sign-in",
        _ => status.label(),
    };
    (words.to_owned(), status, fill_of(status))
}

fn fill_of(status: Status) -> Color {
    match status {
        Status::Waiting => WARNING_CONTAINER,
        Status::Running => SECONDARY_CONTAINER,
        Status::Done => Color::rgb(0x12, 0x30, 0x2a),
        Status::Failed => ERROR_CONTAINER,
        Status::Idle => SURFACE_HIGH,
    }
}

fn color_of(status: Status) -> Color {
    match status {
        Status::Waiting => WAITING,
        Status::Running => RUNNING,
        Status::Done => DONE,
        Status::Failed => ERROR,
        Status::Idle => ON_SURFACE_VARIANT,
    }
}

/// The state of the agent and since when. Only a tab with a report has one.
fn status_line(app: &Rusterm, session: &Session) -> Option<V> {
    if !session.reported {
        return None;
    }
    let (words, status, fill) = status_words(session);
    let color = color_of(status);
    let (art, _) = status_look(status);
    let mut label = medium(&words, 13., color);
    if session.block_kind.is_some() && session.exit.is_none() {
        label = part("osc7501-kind", &words, Style::row(), [label]);
    }
    let mut row = vec![icon("inspector-status-icon", art, color), label, spacer()];
    if let Some(since) = session.status_since.filter(|_| status != Status::Idle) {
        let time = elapsed(since, (app.clock)());
        row.push(part(
            "inspector-status-time",
            &time,
            Style::row(),
            [text(&time, 11., color)],
        ));
    }
    let mut lines = vec![group("", Style::row().gap(6.).align(Align::Center), row)];
    if let Some(message) = &session.task_message {
        lines.push(part(
            "inspector-status-detail",
            &one_line(message, WHOLE),
            Style::row(),
            // The mono font is 0.6 of its size wide.
            [mono(
                &one_line(message, ((CONTENT - 24.) / 7.2) as usize - 1),
                12.,
                ON_SURFACE,
            )],
        ));
    }
    Some(part(
        "inspector-status",
        &words,
        Style::column()
            .gap(6.)
            .padding(12.)
            .radius(16.)
            .background(fill),
        lines,
    ))
}

/// The most of a text that a screen reader gets; the panel shows less.
pub(crate) const WHOLE: usize = 500;

fn progress_bar(percent: u8) -> V {
    meter("osc7501-progress", percent, RUNNING)
}

/// A bar with its percentage, in `color`.
fn meter(id: &str, percent: u8, color: Color) -> V {
    let percent = percent.min(100);
    let fill = group(
        "",
        Style::row()
            .width(Length::Percent(f32::from(percent) / 100.))
            .height(Length::Px(6.))
            .radius(3.)
            .background(color),
        [],
    );
    let track = group(
        "",
        Style::row()
            .grow(1.)
            .height(Length::Px(6.))
            .radius(3.)
            .background(SURFACE_HIGH),
        [fill],
    );
    let words = format!("{percent}%");
    part(
        id,
        &words,
        Style::row().gap(10.).align(Align::Center),
        [track, text(&words, 11., ON_SURFACE_VARIANT)],
    )
}

/// How full the context of a Claude Code tab is (#209, docs/context-usage.md,
/// section 5). Without data there is no row, and no guess.
fn context(app: &Rusterm, session: &Session) -> Option<V> {
    if session.program != Program::Claude {
        return None;
    }
    let shown = session.context(app)?;
    let model = |model: &Option<String>| {
        model
            .as_deref()
            .map(|name| text(&one_line(name, 40), 12., ON_SURFACE_VARIANT))
    };
    let (name, lines) = match shown {
        Shown::Percent { percent, model: m } => {
            let full = shown.nearly_full();
            let mut name = format!("Context {percent}%");
            if full {
                name.push_str(", nearly full");
            }
            let mut lines = Vec::new();
            if full {
                lines.push(group(
                    "",
                    Style::row().gap(6.).align(Align::Center),
                    [
                        symbol("inspector-context-icon", MaterialSymbol::Warning, WAITING),
                        medium("Nearly full", 13., WAITING),
                    ],
                ));
            }
            lines.push(meter("inspector-context-bar", *percent, if full { WAITING } else { RUNNING }));
            lines.extend(model(m));
            (name, lines)
        }
        Shown::Tokens { tokens, model: m } => {
            let words = crate::context_usage::tokens_words(*tokens);
            let mut lines = vec![text(&words, 13., ON_SURFACE)];
            lines.extend(model(m));
            (format!("Context {words}"), lines)
        }
        Shown::None => return None,
    };
    let name = match shown {
        Shown::Percent { model: Some(m), .. } | Shown::Tokens { model: Some(m), .. } => {
            format!("{name}, {m}")
        }
        _ => name,
    };
    Some(part(
        "inspector-context",
        &name,
        Style::column().gap(6.),
        [heading("CONTEXT")].into_iter().chain(lines),
    ))
}

fn task(session: &Session) -> Option<V> {
    // The summary repeats the message, which the status line has.
    let title = session.task_title.as_deref().or_else(|| {
        session
            .task_summary
            .as_deref()
            .filter(|_| !session.reported || session.task_message.is_none())
    });
    let title = title
        .map(|title| one_line(title, WHOLE))
        .filter(|t| !t.is_empty());
    if title.is_none() && session.progress.is_none() {
        return None;
    }
    let title = title.map(|title| {
        part(
            "info-task-summary",
            &title,
            Style::row(),
            [text(&fitted(&title, CONTENT, 13.), 13., ON_SURFACE)],
        )
    });
    let progress = session.progress.map(progress_bar);
    Some(section("TASK", title.into_iter().chain(progress)))
}

fn subtasks(session: &Session) -> Option<V> {
    let count = session.subtasks;
    if count == 0 {
        return None;
    }
    let name = if count == 1 {
        "1 sub-task".to_owned()
    } else {
        format!("{count} sub-tasks")
    };
    Some(section(
        "SUBTASKS",
        [part(
            "osc7501-subtasks",
            &name,
            Style::row(),
            [text(&format!("{count} running"), 13., ON_SURFACE)],
        )],
    ))
}

fn changes(app: &Rusterm, session: &Session) -> Option<V> {
    let changes = app.changes.get(session.path.as_ref()?)?;
    let files = match changes.files {
        1 => "1 file".to_owned(),
        files => format!("{files} files"),
    };
    let added = format!("+{}", changes.additions);
    let removed = format!("-{}", changes.deletions);
    let line = part(
        "inspector-changes",
        &format!("{files} {added} {removed}"),
        Style::row().gap(8.).align(Align::Center),
        [
            text(&files, 13., ON_SURFACE),
            medium(&added, 13., DONE),
            medium(&removed, 13., ERROR),
        ],
    );
    Some(section("CHANGES", [line]))
}

pub(crate) fn memory(bytes: u64) -> String {
    let megabytes = bytes as f64 / (1024. * 1024.);
    if megabytes >= 1024. {
        format!("{:.1} GB", megabytes / 1024.)
    } else {
        format!("{megabytes:.0} MB")
    }
}

fn resources(app: &Rusterm, session: &Session) -> Option<V> {
    let mut lines = Vec::new();
    let usage = app
        .sys_metrics
        .as_ref()
        .and_then(|sys| sys.session(session.live.unwrap_or(0)))
        .filter(|u| u.procs > 0 || u.rss_bytes > 0 || u.cpu_pct >= 1.);
    if let Some(usage) = usage {
        let word = if usage.procs == 1 {
            "process"
        } else {
            "processes"
        };
        let line = format!(
            "{} {word}, {:.0}% CPU, {}",
            usage.procs,
            usage.cpu_pct.max(0.),
            memory(usage.rss_bytes)
        );
        lines.push(part(
            "info-sys-tree",
            &line,
            Style::row(),
            [text(&line, 13., ON_SURFACE_VARIANT)],
        ));
    }
    let id = session
        .live
        .map_or_else(|| "0".to_owned(), |id| id.to_string());
    let commands = app
        .telemetry
        .as_ref()
        .map_or(0, |snap| snap.active_cmds_for(&id));
    if commands > 0 {
        let line = match commands {
            1 => "1 active cmd".to_owned(),
            count => format!("{count} active cmds"),
        };
        lines.push(part(
            "info-active-cmds",
            &line,
            Style::row(),
            [text(&line, 13., ON_SURFACE_VARIANT)],
        ));
    }
    (!lines.is_empty()).then(|| section("RESOURCES", lines))
}

fn auto_ask(app: &Rusterm, state: Shared, ui: &Ui) -> V {
    let tab = app.current().map_or(0, |ws| ws.selected);
    let (on, source) = app.resolve_auto_nudge(app.selected, tab);
    let label = match (on, source) {
        (true, AutoNudgeSource::Tab) => "Auto-Ask · ON",
        (false, AutoNudgeSource::Tab) => "Auto-Ask · OFF",
        (true, AutoNudgeSource::Profile) => "Auto-Ask · Profile (ON)",
        (false, AutoNudgeSource::Profile) => "Auto-Ask · Profile (OFF)",
        (true, _) => "Auto-Ask · Inherit (ON)",
        (false, _) => "Auto-Ask · Inherit (OFF)",
    };
    let (fill, color, bolt) = if on {
        (SECONDARY_CONTAINER, ON_SECONDARY_CONTAINER, PRIMARY)
    } else {
        (SURFACE_HIGH, ON_SURFACE_VARIANT, ON_SURFACE_VARIANT)
    };
    let pill = V::new(
        Node::new(Role::Button, "Tab settings")
            .id("info-auto-nudge")
            .styled(
                Style::row()
                    .height(Length::Px(26.))
                    .radius(13.)
                    .gap(4.)
                    .padding(5.)
                    .align(Align::Center)
                    .background(fill)
                    .foreground(color)
                    .state_layer(color),
            ),
    )
    .children([
        symbol("info-auto-nudge-icon", MaterialSymbol::Bolt, bolt),
        medium(label, 11., color),
    ])
    .cursor(surface_app::CursorStyle::Pointer)
    .on_press(open_tab_settings(state, ui));
    group("", Style::row(), [pill, spacer()])
}

/// The panel of `session`. A part without data is not there at all. The
/// header stays; the parts below it scroll in a low window.
pub(crate) fn panel(app: &Rusterm, session: &Session, state: Shared, ui: &Ui) -> V {
    let tab = tab_of(session, ui);
    let head = group(
        "",
        Style::column().padding(PADDING).shrink(0.),
        [header(session, tab.as_ref(), state, ui)],
    );
    let mut parts = Vec::new();
    parts.extend(status_line(app, session));
    let below_status = parts.len();
    parts.extend(task(session));
    parts.extend(subtasks(session));
    parts.extend(context(app, session));
    parts.extend(crate::start_claude_view::parts(app, session, state, ui));
    parts.extend(changes(app, session));
    parts.extend(resources(app, session));
    parts.extend(crate::pull_line::section(app, session));
    if session.tty_parent.is_none() {
        parts.push(auto_ask(app, state, ui));
    }
    process_page::pages(app, session, state, ui, below_status, &mut parts);
    let below = Edges {
        left: PADDING,
        right: PADDING,
        bottom: PADDING,
        top: 0.,
    };
    let content = group(
        "",
        Style::column().padding_edges(below).gap(PADDING).shrink(0.),
        parts,
    );
    let body = Node::new(Role::Group, "Inspector parts")
        .id("inspector-scroll")
        .styled(Style::column().grow(1.).clip(true))
        .shrink_to_fit_height();
    let body = View::new(body)
        .children([content])
        .on_scroll_input(|_| None)
        .vertical_touch_scroll()
        .accessibility_scroll_pages();
    let pane = Node::new(Role::Group, "Inspector")
        .id("inspector-pane")
        .styled(
            Style::column()
                .width(Length::Px(WIDTH))
                .grow(1.)
                .radius(16.)
                .clip(true)
                .background(DIALOG),
        )
        .shrink_to_fit_height();
    View::new(pane).children([head, body])
}
