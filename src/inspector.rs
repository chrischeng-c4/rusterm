//! The Tab Inspector (`docs/inspector.md`): the panel at the right of the
//! terminal, the clock of its status line, and the background count of the
//! changed files.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use surface::{Align, Color, Edges, Insets, Length, Node, Role, Style};
use surface_app::View;
use surface_material::MaterialSymbol;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::look::{
    DIALOG, DONE, ERROR, ERROR_CONTAINER, ON_SECONDARY_CONTAINER, ON_SURFACE, ON_SURFACE_VARIANT,
    PRIMARY, RUNNING, SECONDARY_CONTAINER, SURFACE, SURFACE_HIGH, WAITING, WARNING_CONTAINER,
};
use crate::process_page;
use crate::seen::Seen;
use crate::sessions::Tab;
use crate::terminal::{BlockKind, ExitStatus};
use crate::view::{
    agent_look, group, icon, icon_button, inline, medium, mono, spacer, status_look, symbol,
    tab_of, text, V,
};
use crate::worktree_diff::{inspect_by, CountError, DiffBase, GIT, TIME_LIMIT};
use crate::{
    close_inspector, open_tab_settings, toggle_inspector, AutoNudgeSource, Program, Rusterm,
    Session, Shared, Status, Ui,
};

/// The width of the panel.
pub(crate) const WIDTH: f32 = 320.;
/// The space inside the panel around its parts.
const PADDING: f32 = 16.;
/// The width of the parts inside a section card body.
pub(crate) const CONTENT: f32 = WIDTH - 2. * 8. - 2. * 10.;
/// The width inside the Inspector header / status line.
const STATUS_CONTENT: f32 = WIDTH - 2. * PADDING;
/// Outer horizontal/bottom padding of the sections column (`inspector-539.html`).
const SECTIONS_PAD: f32 = 8.;
/// Vertical gap between section cards (`inspector-539.html`).
const SECTIONS_GAP: f32 = 6.;
/// Vertical gap between items inside `#inspector-questions`.
const QUESTIONS_GAP: f32 = 10.;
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

/// Horizontal margin preserved beside the temporary narrow overlay Inspector.
const OVERLAY_MARGIN: f32 = 24.;
/// Width reserved for the compact Return button in narrow overlay mode.
const RETURN_BUTTON_WIDTH: f32 = 60.;

/// Panel width for the current window width: 320 px when docked, or clamped to
/// leave a side margin when rendered as a narrow overlay.
pub(crate) fn panel_width(window_width: f32, fits: bool) -> f32 {
    if fits {
        WIDTH
    } else {
        WIDTH.min((window_width - OVERLAY_MARGIN).max(0.))
    }
}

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

/// The widths of the ASCII characters from the space on in the UI font, the
/// wider one of its two weights, in hundredths of the font size, rounded up.
/// Each is the width alone or in a run, whichever is more: the font pulls two
/// slashes together, but not a slash and a letter.
#[rustfmt::skip]
const ASCII: [u8; 95] = [
    25, 32, 39, 77, 53, 92, 64, 21, 36, 36, 54, 52, 30, 35, 30, 29,
    57, 57, 57, 57, 57, 57, 57, 57, 57, 57, 31, 31, 52, 52, 52, 50,
    105, 65, 63, 68, 68, 58, 56, 70, 73, 28, 55, 64, 55, 89, 72, 73,
    61, 73, 63, 61, 59, 68, 64, 91, 61, 62, 60, 35, 29, 35, 58, 50,
    50, 56, 59, 54, 59, 55, 32, 59, 57, 26, 26, 52, 26, 88, 57, 58,
    59, 59, 35, 51, 33, 57, 48, 78, 50, 48, 50, 36, 30, 36, 53,
];

/// A little more than the width of `grapheme` in the UI font, in parts of
/// the font size. Surface cannot measure or elide a text while a view is
/// built.
fn advance(grapheme: &str) -> f32 {
    match grapheme.chars().next().unwrap_or(' ') {
        c @ ' '..='~' => f32::from(ASCII[c as usize - 0x20]) / 100.,
        '·' => 0.31,
        c if u32::from(c) >= 0x1f000 => 1.35,
        '—' => 1.02,
        c if grapheme.width() == 1 && letter(c) => letter_advance(c),
        _ if grapheme.width() > 1 => 1.02,
        _ => 0.92,
    }
}

/// Whether `c` is a letter of accented Latin, Greek, Cyrillic or Vietnamese.
fn letter(c: char) -> bool {
    c.is_alphabetic()
        && matches!(c, '\u{c0}'..='\u{1c3}' | '\u{370}'..='\u{45f}' | '\u{1ea0}'..='\u{1eff}')
}

fn letter_advance(c: char) -> f32 {
    match c {
        'Љ' | 'Њ' | 'Щ' | 'Ю' | 'Ш' | 'Æ' | 'Œ' | 'œ' => 1.02,
        'æ' | 'ш' | 'щ' | 'ю' | 'љ' | 'њ' | 'ω' | 'ώ' | 'ŵ' | 'ŉ' | 'Ж' | 'М' | 'Ф' | 'Ы' | 'Ћ'
        | 'Ђ' | 'Μ' | 'Φ' | 'Ψ' | 'Ώ' | 'Ή' | 'Ό' | 'Ύ' | 'ϓ' | 'ϔ' | 'Ϻ' | 'Ŵ' | 'Ĳ' => {
            0.92
        }
        'м' | 'ф' | 'ы' | 'ж' | 'φ' | 'ψ' => 0.76,
        c if c.is_lowercase() => 0.65,
        _ => 0.76,
    }
}

/// A little more than the width of `text` at `size`, in pixels.
pub(crate) fn width_of(text: &str, size: f32) -> f32 {
    text.graphemes(true).map(advance).sum::<f32>() * size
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

/// Counts the changes of `folder` with the program `git`. Without a repository
/// there are none. An error means that nothing is known about them.
pub(crate) fn count_by(
    git: &Path,
    folder: &Path,
    limit: Duration,
) -> Result<Option<Changes>, String> {
    let diff = match inspect_by(git, folder, DiffBase::Head, limit) {
        Ok(diff) => diff,
        Err(CountError::NoRepository) => return Ok(None),
        Err(CountError::Failed(why)) => return Err(why),
    };
    Ok((!diff.files.is_empty()).then_some(Changes {
        files: diff.files.len(),
        additions: diff.total_additions,
        deletions: diff.total_deletions,
    }))
}

/// Which folder is at `path` now: one that is made again there is another.
fn identity(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

/// What the line of a folder shows.
struct Counted {
    /// When it was last tried, with or without success.
    at: Instant,
    /// The last good count, and the folder that it is of.
    changes: Option<Changes>,
    of: Option<(u64, u64)>,
}

/// What the worker of the changes is told.
enum Ask {
    /// The folder whose line can be seen, if one can.
    Want(Option<PathBuf>),
    /// Whether anybody can see the window.
    Seen(bool),
}

/// Counts the changes of the folder that is asked for, on its own thread. It
/// runs git only for that folder, only while the window is seen, and at most
/// once in [`REFRESH`].
pub(crate) struct ChangesWorker {
    /// Shared with [`Self::watch`] weakly, so that the thread ends with this.
    ask: Arc<mpsc::Sender<Ask>>,
}

impl ChangesWorker {
    /// `found` is called when the count of a folder is another than before.
    pub(crate) fn start(found: impl Fn(PathBuf, Option<Changes>) + Send + 'static) -> Self {
        let count = |folder: &Path| count_by(Path::new(GIT), folder, TIME_LIMIT);
        Self::start_with(REFRESH, count, found)
    }

    /// [`Self::start`] with another way to count and another age of a count.
    pub(crate) fn start_with(
        refresh: Duration,
        count: impl Fn(&Path) -> Result<Option<Changes>, String> + Send + 'static,
        found: impl Fn(PathBuf, Option<Changes>) + Send + 'static,
    ) -> Self {
        let (ask, asked) = mpsc::channel::<Ask>();
        let _ = thread::Builder::new()
            .name("inspector changes".to_owned())
            .spawn(move || {
                let mut counted: HashMap<PathBuf, Counted> = HashMap::new();
                let mut wanted: Option<PathBuf> = None;
                let mut seen = true;
                loop {
                    let next = match wanted.as_ref().filter(|_| seen) {
                        None => asked.recv().map_err(|_| RecvTimeoutError::Disconnected),
                        Some(folder) => {
                            asked.recv_timeout(counted.get(folder).map_or(Duration::ZERO, |last| {
                                refresh.saturating_sub(last.at.elapsed())
                            }))
                        }
                    };
                    match next {
                        Ok(Ask::Want(folder)) => wanted = folder,
                        Ok(Ask::Seen(now)) => seen = now,
                        Err(RecvTimeoutError::Disconnected) => return,
                        Err(RecvTimeoutError::Timeout) => {
                            // Only a wait for a folder ends this way.
                            let Some(folder) = &wanted else {
                                continue;
                            };
                            let count = count(folder);
                            // After the count: the folder can be made again
                            // while it runs.
                            let of = identity(folder);
                            let last = counted.get(folder);
                            let before = last.and_then(|last| last.changes);
                            // A failed count says nothing, so the last good
                            // one of this folder stays.
                            let changes = count.unwrap_or_else(|_| {
                                last.filter(|last| last.of == of)
                                    .and_then(|last| last.changes)
                            });
                            let at = Instant::now();
                            counted.insert(folder.clone(), Counted { at, changes, of });
                            if changes != before {
                                found(folder.clone(), changes);
                            }
                        }
                    }
                }
            });
        Self { ask: Arc::new(ask) }
    }

    /// Nothing is counted while `seen` says that nobody sees the window.
    pub(crate) fn watch(&self, seen: &Seen) {
        let ask = Arc::downgrade(&self.ask);
        seen.tell(move |seen| {
            if let Some(ask) = ask.upgrade() {
                let _ = ask.send(Ask::Seen(seen));
            }
        });
    }

    pub(crate) fn want(&self, folder: Option<PathBuf>) {
        let _ = self.ask.send(Ask::Want(folder));
    }
}

/// The button of the context row. Always enabled so narrow windows can open
/// the temporary right-side overlay Inspector (`⌘I`).
pub(crate) fn toggle_button(app: &Rusterm, state: Shared, ui: &Ui) -> V {
    let shown = app.inspector_shown();
    let (fill, color) = if shown {
        (SECONDARY_CONTAINER, ON_SECONDARY_CONTAINER)
    } else {
        (SURFACE, ON_SURFACE_VARIANT)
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
    let art = symbol("inspector-toggle-symbol", MaterialSymbol::Dashboard, color);
    let waiting = app
        .current()
        .and_then(crate::Workspace::current)
        .is_some_and(|session| process_page::has_waiting_indicator(app, session));
    let questions_visible = shown
        && app
            .current()
            .and_then(crate::Workspace::current)
            .is_some_and(|session| {
                process_page::has_questions_section(app, session)
                    && app.section_open(session, process_page::InspectorSection::Questions)
            });
    let mut children = vec![art];
    if waiting && !questions_visible {
        let dot = V::new(
            Node::new(Role::Group, "")
                .id("inspector-waiting-dot")
                .styled(
                    Style::default()
                        .absolute(Insets {
                            left: Length::Auto,
                            right: Length::Px(4.),
                            top: Length::Px(4.),
                            bottom: Length::Auto,
                        })
                        .width(Length::Px(6.))
                        .height(Length::Px(6.))
                        .radius(3.)
                        .background(WAITING),
                ),
        );
        children.push(dot);
    }
    let queued = app
        .current()
        .and_then(crate::Workspace::current)
        .map_or(0, |session| app.msg_queue.count_for_tab(&session.tab_id));
    let toggle = V::new(
        crate::look::focusable(Role::Button, "Toggle Inspector", style).id("inspector-toggle-btn"),
    )
    .children(children)
    .cursor(surface_app::CursorStyle::Pointer)
    .on_press(toggle_inspector(state, ui));
    if let Some(pill) = crate::msg_queue_view::count_pill("inspector-queue-count", queued) {
        group(
            "",
            Style::row().gap(6.).align(Align::Center),
            [toggle, pill],
        )
    } else {
        toggle
    }
}

/// A named box, so that a test and a screen reader can find a part.
pub(crate) fn part(id: &str, name: &str, style: Style, children: impl IntoIterator<Item = V>) -> V {
    V::new(Node::new(Role::Group, name).id(id).styled(style)).children(children)
}

fn heading(title: &str) -> V {
    medium(title, 11., ON_SURFACE_VARIANT)
}

pub(crate) fn section(title: &str, lines: impl IntoIterator<Item = V>) -> V {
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

fn header(
    session: &Session,
    tab: Option<&Tab>,
    overlay: bool,
    content_width: f32,
    state: Shared,
    ui: &Ui,
) -> V {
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
    let return_reserve = if overlay {
        RETURN_BUTTON_WIDTH + HEADER_GAP
    } else {
        0.
    };
    // Beside the icon, optional Return button, and the close button.
    let words_room = (content_width - 2. * 32. - 2. * HEADER_GAP - return_reserve).max(0.);
    let room = (words_room - if named.is_some() { 22. } else { 0. }).max(0.);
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
    // The words give way, never the close or return buttons.
    let words = Node::new(Role::Group, "")
        .shrink_to_fit_width()
        .styled(Style::column().grow(1.).clip(true));
    let words = View::new(words).children([
        title,
        part(
            "info-agent",
            session.program.label(),
            Style::row(),
            [text(
                &fitted(&subtitle(session, tab), words_room, 11.),
                11.,
                ON_SURFACE_VARIANT,
            )],
        ),
    ]);
    let close = icon_button(
        "inspector-close-btn",
        "Close Inspector",
        32.,
        MaterialSymbol::Close,
    )
    .on_press(close_inspector(state, ui));
    let mut items = vec![circle, words];
    if overlay {
        let ret = V::new(
            crate::look::focusable(
                Role::Button,
                "Return to terminal",
                Style::row()
                    .width(Length::Px(RETURN_BUTTON_WIDTH))
                    .height(Length::Px(28.))
                    .radius(14.)
                    .align(Align::Center)
                    .justify(Align::Center)
                    .background(SECONDARY_CONTAINER)
                    .foreground(ON_SECONDARY_CONTAINER)
                    .state_layer(ON_SECONDARY_CONTAINER),
            )
            .id("inspector-return-btn"),
        )
        .children([medium("Return", 11., ON_SECONDARY_CONTAINER)])
        .cursor(surface_app::CursorStyle::Pointer)
        .on_press(close_inspector(state, ui));
        items.push(ret);
    }
    items.push(close);
    group("", Style::row().gap(HEADER_GAP).align(Align::Center), items)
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
        None => session.shown_status(),
    };
    let words = match (status, session.block_kind) {
        _ if session.asking => "Waiting for your answer",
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

/// The state of the agent and since when. Only a tab with a report or with a
/// question has one.
fn status_line(app: &Rusterm, session: &Session) -> Option<V> {
    if !session.reported && !session.asking {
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
                &one_line(message, ((STATUS_CONTENT - 24.) / 7.2) as usize - 1),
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

/// The bar of a percentage, as wide as there is room.
pub(crate) fn bar(percent: u8, color: Color) -> V {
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
    group(
        "",
        Style::row()
            .grow(1.)
            .height(Length::Px(6.))
            .radius(3.)
            .background(SURFACE_HIGH),
        [fill],
    )
}

fn progress_bar(percent: u8) -> V {
    let percent = percent.min(100);
    let words = format!("{percent}%");
    part(
        "osc7501-progress",
        &words,
        Style::row().gap(10.).align(Align::Center),
        [bar(percent, RUNNING), text(&words, 11., ON_SURFACE_VARIANT)],
    )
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
        crate::look::focusable(
            Role::Button,
            "Tab settings",
            Style::row()
                .height(Length::Px(26.))
                .radius(13.)
                .gap(4.)
                .padding(5.)
                .align(Align::Center)
                .background(fill)
                .foreground(color)
                .state_layer(color),
        )
        .id("info-auto-nudge"),
    )
    .children([
        symbol("info-auto-nudge-icon", MaterialSymbol::Bolt, bolt),
        medium(label, 11., color),
    ])
    .cursor(surface_app::CursorStyle::Pointer)
    .on_press(open_tab_settings(state, ui));
    group("", Style::row(), [pill, spacer()])
}

/// Measured layout heights for the pinned `Questions` card, populated from
/// `Setup::node_geometry_changed` so fixed parts are never guessed.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AskLayoutMetrics {
    /// Viewport height of `#inspector-scroll`.
    pub scroll_height: Option<f32>,
    /// Window height at the moment `scroll_height` was measured, used to adjust
    /// `scroll_height` immediately on the first frame after a resize.
    pub scroll_window_h: Option<f32>,
    /// Height of `#ask-panel-top` (header, optional forward row/bar, step pills, stop bar).
    pub top_height: Option<f32>,
    /// Height of `#ask-panel-bottom` (buttons and shortcuts; absent during stop confirm).
    pub bottom_height: Option<f32>,
    /// Height of `#ask-extras` (optional notice/return/forwarded/outcome cards above the panel).
    pub extras_height: Option<f32>,
    /// Height of `#ask-question-head` (prompt, hint, optional notice).
    pub q_head_height: Option<f32>,
    /// Height of `#ask-option-0` on a question step.
    pub option_first_height: Option<f32>,
    /// Height of `#ask-row-0` on the review step.
    pub review_first_height: Option<f32>,
}

/// Minimum scrolling body height when clamping a long question/option inside a
/// window that fits the card's fixed parts: one question line, the gap, and one
/// minimum-height option row.
const MIN_FLOOR_BODY_H: f32 =
    20. + crate::ask::panel::BODY_PARTS_GAP + crate::ask::panel::OPTION_MIN_HEIGHT;

/// Sizing mode computed for a pinned `Questions` section card from measured layout heights.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PinnedCardLayout {
    /// Measurements are not yet available: lay out naturally so nothing clips or scrolls.
    Natural,
    /// Window fits the card minimum and every folded header below: grow to fill remaining space.
    Grow { min_card_h: f32, min_body_h: f32 },
    /// Window is tight or another section is open: reserve at least `min_card_h` and scroll outer column as needed.
    Fixed { card_h: f32, min_body_h: f32 },
}

/// Pure rule for sizing a pinned `Questions` card:
/// 1. When the window fits the fixed parts, full prompt/first-item minimum, and every
///    folded heading below, the card grows to fill the space above those headings.
/// 2. When it fits fixed parts + full minimum but fewer folded headings, reserve only
///    the folded headings that fit and let the outer column scroll for the rest.
/// 3. When long question/option text exceeds the window but the fixed parts plus a
///    minimal scrolling body still fit inside `avail_inner`, keep the card inside the
///    window so all buttons stay visible while `ask-scroll` scrolls the long text.
/// 4. When even fixed parts plus that minimal body cannot fit (e.g. a very short
///    window with a 4-line title and step pills), reserve the full card minimum and
///    let the outer column scroll so every part can be reached.
pub(crate) fn compute_pinned_card_layout(
    scroll_height: f32,
    fixed_h: f32,
    raw_min_body_h: f32,
    below_count: usize,
    other_open: bool,
) -> PinnedCardLayout {
    let avail_inner = (scroll_height - SECTIONS_PAD).max(0.);
    let folded_h = below_count as f32 * process_page::FOLDED_SLOT_HEIGHT;
    let full_min_card_h = fixed_h + raw_min_body_h;
    let floor_body_h = raw_min_body_h.min(MIN_FLOOR_BODY_H);
    let room_for_body = avail_inner - fixed_h;
    if !other_open && avail_inner >= full_min_card_h + folded_h {
        PinnedCardLayout::Grow {
            min_card_h: full_min_card_h,
            min_body_h: raw_min_body_h,
        }
    } else if !other_open && avail_inner >= full_min_card_h {
        let remaining = avail_inner - full_min_card_h;
        let fit_folded =
            ((remaining / process_page::FOLDED_SLOT_HEIGHT).floor() as usize).min(below_count);
        let card_h = (avail_inner - fit_folded as f32 * process_page::FOLDED_SLOT_HEIGHT)
            .max(full_min_card_h);
        PinnedCardLayout::Fixed {
            card_h,
            min_body_h: raw_min_body_h,
        }
    } else if other_open && avail_inner >= full_min_card_h {
        PinnedCardLayout::Fixed {
            card_h: full_min_card_h,
            min_body_h: raw_min_body_h,
        }
    } else if room_for_body >= floor_body_h {
        PinnedCardLayout::Fixed {
            card_h: avail_inner,
            min_body_h: room_for_body,
        }
    } else {
        PinnedCardLayout::Fixed {
            card_h: full_min_card_h,
            min_body_h: raw_min_body_h,
        }
    }
}

fn update_metric(slot: &mut Option<f32>, height: f32) -> bool {
    let value = height.max(0.);
    if slot.is_some_and(|prev| (prev - value).abs() <= 0.25) {
        return false;
    }
    *slot = Some(value);
    true
}

/// Updates `ask_layout` from a `Setup::node_geometry_changed` callback.
/// Returns `Some(needs_rebuild)` for inspector/ask nodes, or `None` for other IDs.
pub(crate) fn geometry_changed(
    (state, set_state): Shared,
    id: &str,
    geo: surface_app::NodeGeometry,
) -> Option<bool> {
    let h = geo.bounds.height;
    let should_update = state.with(|rusterm| {
        let m = &rusterm.ask_layout;
        let current = match id {
            "inspector-scroll" => m.scroll_height,
            "ask-panel-top" => m.top_height,
            "ask-panel-bottom" => m.bottom_height,
            "ask-extras" => m.extras_height,
            "ask-question-head" => m.q_head_height,
            "ask-option-0" => m.option_first_height,
            "ask-row-0" => m.review_first_height,
            _ => return None,
        };
        let win_changed = id == "inspector-scroll"
            && m.scroll_window_h
                .is_none_or(|prev| (prev - rusterm.window.1).abs() > 0.25);
        Some(win_changed || current.is_none_or(|prev| (prev - h.max(0.)).abs() > 0.25))
    })?;

    if !should_update {
        return Some(false);
    }

    let mut changed = false;
    set_state.update(|rusterm| {
        let win_h = rusterm.window.1;
        let m = &mut rusterm.ask_layout;
        changed = match id {
            "inspector-scroll" => {
                let h_changed = update_metric(&mut m.scroll_height, h);
                let w_changed = update_metric(&mut m.scroll_window_h, win_h);
                h_changed || w_changed
            }
            "ask-panel-top" => update_metric(&mut m.top_height, h),
            "ask-panel-bottom" => update_metric(&mut m.bottom_height, h),
            "ask-extras" => update_metric(&mut m.extras_height, h),
            "ask-question-head" => update_metric(&mut m.q_head_height, h),
            "ask-option-0" => update_metric(&mut m.option_first_height, h),
            "ask-row-0" => update_metric(&mut m.review_first_height, h),
            _ => false,
        };
    });
    Some(changed)
}

fn pinned_ask_layout(
    app: &Rusterm,
    session: &Session,
    below_count: usize,
    other_open: bool,
) -> PinnedCardLayout {
    let Some(id) = session.live else {
        return PinnedCardLayout::Natural;
    };
    let Some(one) = app.asks.of(id).filter(|w| !w.draft.folded) else {
        return PinnedCardLayout::Natural;
    };
    let m = &app.ask_layout;
    let Some(measured_scroll_h) = m.scroll_height else {
        return PinnedCardLayout::Natural;
    };
    let scroll_h = match m.scroll_window_h {
        Some(prev_win_h) => (measured_scroll_h + (app.window.1 - prev_win_h)).max(0.),
        None => measured_scroll_h,
    };
    let Some(top_h) = m.top_height else {
        return PinnedCardLayout::Natural;
    };
    let has_bottom = !one.draft.confirming_stop;
    let bottom_h = if has_bottom {
        let Some(h) = m.bottom_height else {
            return PinnedCardLayout::Natural;
        };
        h.ceil()
    } else {
        0.
    };
    let has_extras = app.asks.notices.contains_key(&id)
        || app.asks.returned.contains_key(&id)
        || app.asks.forwarded_from(id).is_some()
        || app.asks.outcome.contains_key(&id);
    let extras_reserve = if has_extras {
        let Some(h) = m.extras_height else {
            return PinnedCardLayout::Natural;
        };
        h.ceil() + QUESTIONS_GAP
    } else {
        0.
    };
    let Some(q_head_h) = m.q_head_height else {
        return PinnedCardLayout::Natural;
    };
    let count = one.questions.len();
    let in_review = one.draft.at == count;
    let in_ask_back = one.draft.ask_back_open && one.draft.at < count;
    let min_body_h = if in_ask_back {
        q_head_h.ceil()
    } else if in_review {
        let Some(row0_h) = m.review_first_height else {
            return PinnedCardLayout::Natural;
        };
        q_head_h.ceil() + crate::ask::panel::BODY_PARTS_GAP + row0_h.ceil()
    } else {
        let Some(opt0_h) = m.option_first_height else {
            return PinnedCardLayout::Natural;
        };
        q_head_h.ceil() + crate::ask::panel::BODY_PARTS_GAP + opt0_h.ceil()
    };
    let card_chrome = 2. * process_page::CARD_PINNED_BORDER
        + process_page::HEADER_HEIGHT
        + process_page::CARD_BODY_TOP
        + process_page::CARD_BODY_BOTTOM;
    let panel_gaps = crate::ask::panel::PANEL_GAP * if has_bottom { 2. } else { 1. };
    let panel_chrome =
        2. * crate::ask::panel::PANEL_BORDER + 2. * crate::ask::panel::PANEL_PAD + panel_gaps;
    let fixed_h = card_chrome + extras_reserve + panel_chrome + top_h.ceil() + bottom_h;
    compute_pinned_card_layout(scroll_h, fixed_h, min_body_h, below_count, other_open)
}

/// The Questions section body inside the Inspector (`docs/inspector-questions.md`).
/// Mounts the live answering panel, read-only origin waiting card, and safe
/// cancellation notice when present, or the quiet empty card otherwise.
pub(crate) fn questions_page(
    app: &Rusterm,
    session: &Session,
    state: Shared,
    ui: &Ui,
    body_min: Option<f32>,
) -> V {
    let children =
        if let Some(ask_parts) = crate::ask::panel::view_sized(app, session, state, ui, body_min) {
            ask_parts
        } else {
            let card = part(
                "inspector-questions-card",
                "No waiting question",
                Style::column()
                    .gap(6.)
                    .padding(12.)
                    .radius(12.)
                    .background(SURFACE_HIGH),
                [
                    medium("No waiting question", 13., ON_SURFACE),
                    text(
                        "Questions from this tab will appear here.",
                        12.,
                        ON_SURFACE_VARIANT,
                    ),
                ],
            );
            vec![card]
        };
    let grow = body_min.is_some();
    let mut style = Style::column().gap(QUESTIONS_GAP).clip(true);
    style = if grow {
        style.grow(1.)
    } else {
        style.shrink(0.)
    };
    let node = Node::new(Role::Group, "Questions")
        .id("inspector-questions")
        .styled(style)
        .shrink_to_fit_width();
    let node = if grow {
        node.shrink_to_fit_height()
    } else {
        node
    };
    V::new(node).children(children)
}

/// The panel of `session`. Header and status line stay fixed at the top; below
/// them sits one column of foldable section cards (`Overview`, `Processes`,
/// `Questions`). When a question waits and is pinned unfolded with all other
/// sections folded in a tall enough window, its card fills the space above the
/// folded headers so its buttons stay visible while only its body scrolls.
pub(crate) fn panel(app: &Rusterm, session: &Session, state: Shared, ui: &Ui) -> V {
    let tab = tab_of(session, ui);
    let overlay = !app.inspector_fits();
    let width = panel_width(app.window.0, !overlay);
    let content_width = (width - 2. * PADDING).max(0.);
    let head = group(
        "",
        Style::column()
            .padding_edges(Edges {
                left: PADDING,
                right: PADDING,
                top: 14.,
                bottom: 10.,
            })
            .shrink(0.),
        [header(
            session,
            tab.as_ref(),
            overlay,
            content_width,
            state,
            ui,
        )],
    );
    let status = status_line(app, session);
    let mut pane_children = vec![head];
    if let Some(status_view) = status {
        pane_children.push(group(
            "",
            Style::column()
                .padding_edges(Edges {
                    left: PADDING,
                    right: PADDING,
                    top: 0.,
                    bottom: 10.,
                })
                .shrink(0.),
            [status_view],
        ));
    }

    let order = app.effective_section_order(session);
    let waiting = process_page::has_waiting_indicator(app, session);
    let pinned = process_page::pin_key(app, session).is_some();
    let pinned_q_open = pinned
        && app.section_open(session, process_page::InspectorSection::Questions)
        && order.contains(&process_page::InspectorSection::Questions);
    let other_open = order
        .iter()
        .any(|s| *s != process_page::InspectorSection::Questions && app.section_open(session, *s));
    let below_count = order
        .iter()
        .filter(|s| **s != process_page::InspectorSection::Questions)
        .count();
    let pinned_layout = if pinned_q_open {
        pinned_ask_layout(app, session, below_count, other_open)
    } else {
        PinnedCardLayout::Natural
    };
    let cached_procs = process_page::tab_processes(session, ui);
    let active_drag = app.active_section_drag(session);
    let movable: Vec<process_page::InspectorSection> = order
        .iter()
        .copied()
        .filter(|s| !(pinned && *s == process_page::InspectorSection::Questions))
        .collect();
    let movable_ids: Rc<[String]> = movable
        .iter()
        .map(|s| format!("inspector-card-{}", s.id()))
        .collect();

    let drag_session = app.current_drag_session().unwrap_or_default();
    let mut cards = Vec::with_capacity(order.len() + 1);
    for &section in &order {
        let open = app.section_open(session, section);
        let is_pinned_q = section == process_page::InspectorSection::Questions && pinned_q_open;
        let dragging = active_drag.is_some_and(|d| d.section == section);
        let (grow, min_height, explicit_height, body_min) = if is_pinned_q {
            match pinned_layout {
                PinnedCardLayout::Natural => (false, 0., None, None),
                PinnedCardLayout::Grow {
                    min_card_h,
                    min_body_h,
                } => (true, min_card_h, None, Some(min_body_h)),
                PinnedCardLayout::Fixed { card_h, min_body_h } => {
                    (false, 0., Some(card_h), Some(min_body_h))
                }
            }
        } else {
            (false, 0., None, None)
        };
        let body = if !open {
            None
        } else {
            match section {
                process_page::InspectorSection::Overview => {
                    let mut parts = Vec::new();
                    parts.extend(task(session));
                    parts.extend(subtasks(session));
                    parts.extend(crate::context_view::parts(app, session));
                    parts.extend(crate::start_claude_view::parts(app, session, state, ui));
                    parts.extend(changes(app, session));
                    parts.extend(resources(app, session));
                    parts.extend(crate::pull_line::section(app, session));
                    if session.tty_parent.is_none() {
                        parts.push(auto_ask(app, state, ui));
                    }
                    Some(group("", Style::column().gap(10.).shrink(0.), parts))
                }
                process_page::InspectorSection::Processes => Some(process_page::list(
                    cached_procs.as_ref(),
                    process_page::now_us(),
                )),
                process_page::InspectorSection::Questions => {
                    Some(questions_page(app, session, state, ui, body_min))
                }
                process_page::InspectorSection::Messages => {
                    Some(crate::messages_view::body(app, session, state, ui))
                }
            }
        };
        cards.push(process_page::section_card(
            app,
            session,
            process_page::CardState {
                section,
                open,
                waiting,
                pinned,
                dragging,
                drag_session: drag_session.clone(),
                movable_ids: Rc::clone(&movable_ids),
                grow,
                min_height,
                explicit_height,
                body,
                tab: cached_procs.as_ref(),
            },
            state,
            ui,
        ));
    }

    if let Some(drag) = active_drag {
        if let Some(pos) = movable.iter().position(|s| *s == drag.section) {
            if drag.target_slot != pos
                && drag.target_slot != pos + 1
                && drag.target_slot <= movable.len()
            {
                let offset = usize::from(
                    pinned && order.first() == Some(&process_page::InspectorSection::Questions),
                );
                let insert_at = (offset + drag.target_slot).min(cards.len());
                let drop_line = View::new(
                    Node::new(Role::Group, "").id("inspector-drop-line").styled(
                        Style::row()
                            .height(Length::Px(process_page::DROP_LINE_HEIGHT))
                            .radius(1.5)
                            .background(PRIMARY)
                            .shrink(0.),
                    ),
                );
                cards.insert(insert_at, drop_line);
            }
        }
    }

    let pad = Edges {
        left: SECTIONS_PAD,
        right: SECTIONS_PAD,
        bottom: SECTIONS_PAD,
        top: 0.,
    };
    let node = Node::new(Role::Group, "Inspector sections")
        .id("inspector-scroll")
        .styled(
            Style::column()
                .padding_edges(pad)
                .gap(SECTIONS_GAP)
                .grow(1.)
                .clip(true),
        )
        .shrink_to_fit_width()
        .shrink_to_fit_height();
    let sections_view = View::new(node)
        .children(cards)
        .on_scroll_input(|_| None)
        .vertical_touch_scroll()
        .accessibility_scroll_pages();
    pane_children.push(sections_view);

    let pane = Node::new(Role::Group, "Inspector")
        .id("inspector-pane")
        .styled(
            Style::column()
                .width(Length::Px(width))
                .grow(1.)
                .radius(16.)
                .clip(true)
                .background(DIALOG),
        )
        .shrink_to_fit_height();
    View::new(pane).children(pane_children)
}
