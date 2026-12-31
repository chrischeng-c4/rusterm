//! The session that runs a real program: its terminal, what the window shows
//! of it, and the keyboard, pointer and clipboard that drive it.

use crate::names::CLI;
use std::cell::{Cell, OnceCell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use surface::{
    Align, CellGrid, CellGridFit, CellMetrics, Color, Edges, FontFamily, Insets, Length, Node,
    Role, Style,
};
use surface_app::{
    AccessibilityPress, Composition, CursorStyle, GesturePhase, Key, KeyPress, MagnifyInput,
    Modifiers, PointDrag, PointDragSession, PointerButton, PointerInput, PointerModifiers,
    PointerPhase, Queue, ScrollInput, View,
};
use surface_material::MaterialSymbol;
use surface_platform::Clipboard;
use weave_desktop::{action, Action};

use crate::cells::{self, SearchHighlight, Selection};
use crate::claude_session::ClaudeSessionInfo;
use crate::composed::Composed;
use crate::control::Call;
use crate::copies::{self, Copied, Copies};
use crate::deliver::agent::{self, AGENTS};
use crate::deliver::{meet, needs_sign, steps, Met};
use crate::link_files::FileCheck;
use crate::slow_record::{part, Times};
use crate::terminal::{
    DefaultColors, ExitStatus, MouseMode, Position, ProgramStatus, SearchMatch, Snapshot,
    SpawnOptions, Terminal, INPUT_LIMIT,
};
use crate::transport::{InProcessTransport, MakeSteps, Now, SentDone, SessionTransport, Steps};
use crate::{folder, git_head, input, link_box, links, look, wake};

/// The least time between two wakes for a changed status of a program.
const STATUS_INTERVAL: Duration = Duration::from_millis(100);
/// The bytes that mark a bracketed paste.
const PASTE_MARKS: usize = 12;
/// Allowed range for dynamic terminal font size zoom.
const MIN_FONT_SIZE: f32 = 9.0;
const MAX_FONT_SIZE: f32 = 28.0;
/// Pinch magnification delta required to step font size by 1px.
const PINCH_STEP: f64 = 0.08;
/// Maximum lines per edge auto-scroll tick during local drag selection.
const MAX_EDGE_SCROLL_LINES: i32 = 5;

/// Keys whose trailing auto-repeats may be absorbed right after returning focus
/// from an ask panel back to its terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RepeatKey {
    Enter,
    Space,
}

/// Names a session for as long as it lives. It does not change when a tab
/// moves.
pub(crate) type SessionId = u64;

/// The IDs of the nodes of one session.
struct NodeIds {
    area: String,
    /// The node that Surface fits the grid to.
    grid: String,
    /// The node that holds the keyboard focus of the terminal.
    input: String,
    /// The node that takes the pointer and the wheel.
    screen: String,
}

impl NodeIds {
    fn new(session: SessionId) -> Self {
        Self {
            area: format!("terminal-{session}"),
            grid: format!("terminal-grid-{session}"),
            input: format!("terminal-input-{session}"),
            screen: format!("terminal-screen-{session}"),
        }
    }
}

type V = View<Action>;

/// Granularity of an active local text selection drag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelectionMode {
    Char,
    Word,
    Line,
}

/// Active raw pointer interaction started on [`PointerPhase::Down`].
#[derive(Clone, Copy, Debug)]
enum PointerGesture {
    /// Primary `⌘+Click` on a detected link; activates on `Up` unless dragged away.
    CmdClick { origin: (f32, f32) },
    /// The button is still down, but its release does nothing any more: a
    /// `⌘+Click` was dragged away, or the lines moved under the press.
    Over,
    /// Deferred primary press in Claude Code or click-only mouse mode:
    /// dragging promotes to local text selection, while releasing without
    /// dragging sends SGR/X10 Press + Release to the PTY.
    ClickOrSelect {
        origin: (f32, f32),
        pos: Position,
        col: u16,
        row: u16,
        button: u8,
        modifiers: Modifiers,
        sgr_mouse: bool,
    },
    /// Forwarding button events to the PTY (SGR or X10 mouse reporting).
    MouseReport { button: u8, last_cell: (u16, u16) },
    /// Local text selection drag with an anchor span fixed on `Down` (0px slop).
    Select {
        mode: SelectionMode,
        anchor_span: (Position, Position),
        dragged: bool,
    },
}

/// A command as the user saw it. It runs only while the screen still has it.
#[derive(Clone)]
struct SeenCommand {
    screen: Arc<Snapshot>,
    block: links::VisibleBangBlock,
}

/// Surface cancels a held press when its handle changes. An overlay index
/// alone is not stable because the terminal can replace the command in place.
struct CommandActions {
    run: AccessibilityPress<Action>,
    tty: AccessibilityPress<Action>,
    copy: AccessibilityPress<Action>,
}

impl CommandActions {
    fn new(live: &Rc<Live>, index: usize, block: &links::VisibleBangBlock) -> Self {
        let expected = Rc::new(block.clone());
        let bind = |invoke: fn(&Live, &SeenCommand)| {
            // Shown owns the handles. A strong reference would keep the PTY alive.
            let live = Rc::downgrade(live);
            let expected = Rc::clone(&expected);
            AccessibilityPress::new(action(move || {
                let Some(live) = live.upgrade() else { return };
                let now = live.transport.snapshot();
                let current = {
                    let shown = live.shown.borrow();
                    let same = shown.bang_blocks.get(index) == Some(expected.as_ref())
                        && links::still_shown(&now, &shown.snapshot, &expected);
                    same.then(|| SeenCommand {
                        screen: Arc::clone(&shown.snapshot),
                        block: expected.as_ref().clone(),
                    })
                };
                if let Some(current) = current {
                    invoke(&live, &current);
                }
            }))
        };
        Self {
            run: bind(|live, seen| live.run_shown(&seen.block.command, Some(seen))),
            tty: bind(|live, seen| live.run_tty_command(&seen.block.command, Some(seen))),
            copy: bind(|live, seen| live.copy_bang_command(&seen.block.command)),
        }
    }
}

/// How long the bar about a link that could not be opened stays.
const OPEN_FAILED_SHOWN: Duration = Duration::from_secs(8);

/// A link that could not be opened, for the bar that says so.
#[derive(Default)]
struct OpenFailure {
    /// The address or path, and whether it is a file.
    shown: Option<(String, bool)>,
    /// Counts the failures, so that an old timer does not close a newer bar.
    number: u64,
}

/// `text` in at most `max` characters, for one line of the bar: the middle
/// gives way, so that the domain of an address and its end stay in view.
/// Surface has no ellipsis of its own.
fn shorten(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    let tail = max / 3;
    let head = max.saturating_sub(tail + 1);
    let mut short: String = text.chars().take(head).collect();
    short.push('…');
    short.extend(text.chars().skip(count - tail));
    short
}

/// The width of the bar that the icon, the buttons and the space take, and a
/// generous width of one character of its small text.
const OPEN_FAILED_TAKEN: f32 = 230.;
const OPEN_FAILED_CHARACTER: f32 = 7.;

/// ⌘ is down over the terminal.
struct Held {
    /// The pointer, from the top left of the grid, in pixels.
    at: (f32, f32),
    /// The screen that was last looked at here.
    seen: Option<Arc<Snapshot>>,
}

/// The link under the pointer while ⌘ is held.
#[derive(Clone, Default, PartialEq)]
struct Found {
    /// The cells that are underlined. Empty when a click there opens no address
    /// and no file.
    cells: Vec<links::LinkCells>,
    /// Where a link goes whose text says something else.
    told: Option<Told>,
}

/// A destination, and the box that shows it.
#[derive(Clone, PartialEq)]
struct Told {
    to: links::Destination,
    place: link_box::Place,
}

/// What finds the link under the pointer, beside the drawn screen.
struct LinkLook {
    transport: Arc<dyn SessionTransport>,
    folder: Arc<Mutex<PathBuf>>,
    files: FileCheck,
}

/// Draws the window again, from any thread.
type Waker = Arc<dyn Fn() + Send + Sync>;

/// What the window shows. It changes only through [`Live`].
struct Shown {
    snapshot: Arc<Snapshot>,
    grid: Option<CellGrid>,
    selection: Option<Selection>,
    /// Active raw pointer interaction between `Down` and `Up`/`Cancel`.
    gesture: Option<PointerGesture>,
    /// What was under the pointer when a `⌘+Click` began. `Up` opens this,
    /// also when the screen changed in between.
    pressed_link: Option<links::LinkTarget>,
    /// Last hover cell reported in `MouseMode::Motion` (`?1003h`), to avoid duplicates.
    last_hover_cell: Option<(u16, u16)>,
    /// The size of a cell, known after the first layout.
    cell: CellMetrics,
    /// Dynamic terminal font size (clamped to `MIN_FONT_SIZE..=MAX_FONT_SIZE`).
    font_size: f32,
    /// Active search query and matched spans across history and screen.
    search_query: String,
    search_matches: Vec<SearchMatch>,
    search_current: Option<usize>,
    /// The next answer is the first for its query: it moves to the latest
    /// match.
    search_jump: bool,
    /// Accumulated trackpad pinch delta toward the next font size step.
    pinch_delta: f64,
    /// Wheel movement that did not add up to a line yet, in pixels.
    wheel: f32,
    /// Visible `! <cmd>` blocks in `snapshot`, cached across frames.
    bang_blocks: Vec<links::VisibleBangBlock>,
    bang_actions: Vec<OnceCell<CommandActions>>,
    /// The pointer of a selection past the edge. The view scrolls later in a
    /// tab of `rustermd`, and the selection then goes on to this place.
    past_edge: Option<PointerInput>,
    /// Set while ⌘ is held and the pointer is over the terminal.
    held: Option<Held>,
    link: Found,
    look: LinkLook,
    /// The text that an input method composes in this tab.
    composition: Option<Composition>,
    /// Number of times `CellGrid` was rebuilt after initial creation.
    redraws: u64,
    /// [`Times::screens`] just before `snapshot` was taken.
    screens: u64,
}

impl Shown {
    fn new(snapshot: Arc<Snapshot>, look: LinkLook) -> Self {
        let font_size = look::FONT_SIZE;
        let bang_blocks = links::visible_bang_blocks(&snapshot);
        Self {
            grid: cells::grid_with_options(
                &snapshot,
                None,
                SearchHighlight::default(),
                &[],
                font_size,
            ),
            snapshot,
            selection: None,
            gesture: None,
            pressed_link: None,
            last_hover_cell: None,
            cell: CellMetrics {
                width: font_size * 0.6,
                height: cells::line_height(font_size),
            },
            font_size,
            search_query: String::new(),
            search_matches: Vec::new(),
            search_current: None,
            search_jump: false,
            pinch_delta: 0.0,
            wheel: 0.,
            bang_actions: (0..bang_blocks.len()).map(|_| OnceCell::new()).collect(),
            bang_blocks,
            past_edge: None,
            held: None,
            link: Found::default(),
            look,
            composition: None,
            redraws: 0,
            screens: 0,
        }
    }

    /// The row and column under a point from the top left of the grid.
    fn cell_under(&self, (x, y): (f32, f32)) -> (u16, u16) {
        cells::cell_at(&self.snapshot, self.cell, x, y)
    }

    /// The screen with the text that is being composed, if there is any.
    fn composed(&self) -> Option<Composed> {
        Some(Composed::over(
            self.grid.as_ref()?,
            self.composition.as_ref()?,
            self.snapshot.cursor_cell.unwrap_or_default(),
            self.snapshot.exit.is_some(),
        ))
    }

    /// Whether text that is being composed is on a cell. What the program has
    /// under it cannot be seen, so there is no link and nothing is opened.
    fn is_composed_on(&self, (row, column): (u16, u16)) -> bool {
        let column = u32::from(column);
        self.composed()
            .is_some_and(|composed| composed.covers(row.into(), column..column + 1))
    }

    /// The press that is on its way does nothing any more.
    fn end_gesture(&mut self) {
        self.gesture = self.gesture.map(|_| PointerGesture::Over);
        self.pressed_link = None;
    }

    /// ⌘ is down with the pointer at `at`, or it is not.
    fn hold(&mut self, at: Option<(f32, f32)>) {
        match (at, &mut self.held) {
            (Some(at), Some(held)) => held.at = at,
            (Some(at), None) => self.held = Some(Held { at, seen: None }),
            (None, _) => {
                self.held = None;
                self.look.files.forget();
            }
        }
        self.look_again();
    }

    /// Draws again when another link is under the pointer, or none.
    fn look_again(&mut self) {
        if self.find_link() {
            self.redraw();
        }
    }

    /// Reads the link under the pointer from the shown screen. True when other
    /// cells are to be underlined, or another destination is to be shown.
    fn find_link(&mut self) -> bool {
        let link = self.link_held().unwrap_or_default();
        let changed = link != self.link;
        self.link = link;
        changed
    }

    fn link_held(&mut self) -> Option<Found> {
        let held = self.held.as_mut()?;
        let new = !held
            .seen
            .as_ref()
            .is_some_and(|seen| Arc::ptr_eq(seen, &self.snapshot));
        held.seen = Some(Arc::clone(&self.snapshot));
        let at = held.at;
        // A press for a selection or for the program is no click on a link, and
        // a click on an old screen opens nothing.
        let opens = matches!(self.gesture, None | Some(PointerGesture::CmdClick { .. }))
            && self.look.transport.is_current()
            && !self.is_composed_on(self.cell_under(at));
        let link = opens
            .then(|| {
                let (row, column) = self.cell_under(at);
                let folder = self
                    .look
                    .folder
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                links::link_at(&self.snapshot, &folder, row, column)
            })
            .flatten();
        let only = |cells| Found { cells, told: None };
        match link {
            Some(links::Link::Files(mut files)) => {
                let paths: Vec<PathBuf> = files.iter().map(|file| file.path.clone()).collect();
                let found = self.look.files.first(&paths, new)?;
                Some(only(files.swap_remove(found).cells))
            }
            Some(links::Link::Told { to, cells }) => {
                if let links::LinkTarget::File { path, .. } = to.target() {
                    self.look.files.first(&[path], new)?;
                } else {
                    self.look.files.forget();
                }
                // Without room for all of it the link is refused.
                let place = self.place_of(&to, &cells)?;
                let told = Some(Told { to, place });
                Some(Found { cells, told })
            }
            Some(links::Link::Url { cells, .. }) => {
                self.look.files.forget();
                Some(only(cells))
            }
            None => {
                self.look.files.forget();
                None
            }
        }
    }

    /// Where the box for a link with these cells is, when it fits.
    fn place_of(
        &self,
        to: &links::Destination,
        cells: &[links::LinkCells],
    ) -> Option<link_box::Place> {
        let size = self.snapshot.size;
        let rows = (cells.first()?.row, cells.last()?.row);
        link_box::place(to.shown(), self.cell, (size.columns, size.rows), rows)
    }

    fn redraw(&mut self) {
        self.find_link();
        let search = SearchHighlight {
            matches: &self.search_matches,
            current: self.search_current,
            query: &self.search_query,
        };
        self.grid = cells::grid_with_options(
            &self.snapshot,
            self.selection,
            search,
            &self.link.cells,
            self.font_size,
        );
        let blocks = links::visible_bang_blocks(&self.snapshot);
        self.bang_actions.resize_with(blocks.len(), OnceCell::new);
        for (index, block) in blocks.iter().enumerate() {
            if self.bang_blocks.get(index) != Some(block) {
                self.bang_actions[index].take();
            }
        }
        self.bang_blocks = blocks;
        self.redraws += 1;
    }
}

/// A box with a destination has to be there this long before a press opens it: a
/// program can change the link right before the button goes down.
const READ_AFTER: Duration = Duration::from_millis(300);

/// The same query is searched again at most this often.
const SEARCH_EVERY: Duration = Duration::from_millis(200);

/// Where the answer of a search waits for the UI thread, and when the next
/// one may start.
#[derive(Default)]
struct SearchSlot {
    /// Counts the queries. An answer for an earlier one is dropped.
    query: u64,
    /// `Some(None)` is a search that failed.
    answer: Option<Option<Vec<SearchMatch>>>,
    /// The screen changed since the last search started.
    stale: bool,
    /// When the last search started.
    started: Option<Instant>,
    /// A search of this query has no answer yet.
    running: bool,
    /// How long the last answered search took.
    cost: Duration,
    /// When a thread will wake the window for a search that has to wait.
    timer: Option<Instant>,
    /// Counts the lists of matches that were shown.
    list: u64,
    /// Matches of this list that a scroll went to, and where each was then.
    followed: Vec<(SearchMatch, SearchMatch)>,
    /// The scrollback is gone, and the window has not shown it.
    cleared: bool,
}

impl SearchSlot {
    /// What a scroll finds of the list before this one says nothing now.
    fn new_list(&mut self) {
        self.list += 1;
        self.followed.clear();
    }

    /// A search holds the screen of its tab, so a long one leaves twice its
    /// own time to the program before the next.
    fn due(&self) -> Option<Instant> {
        Some(self.started? + SEARCH_EVERY.max(self.cost * 3))
    }
}

/// Moves `matches` up by as much as `found` has moved, to `now`. The oldest
/// ones can fall off; returns how many did.
fn follow(matches: &mut Vec<SearchMatch>, found: SearchMatch, now: SearchMatch) -> usize {
    let up = found.start.line.saturating_sub(now.start.line);
    let gone = matches.partition_point(|m| m.start.line < up);
    matches.drain(..gone);
    for m in matches {
        m.start.line -= up;
        m.end.line -= up;
    }
    gone
}

/// The node that has the keyboard of the terminal of `session`.
pub(crate) fn input_node(session: SessionId) -> String {
    NodeIds::new(session).input
}

pub(crate) struct Live {
    session_id: SessionId,
    ids: NodeIds,
    /// The window shows this session. Output of a hidden one wakes nobody.
    visible: Arc<AtomicBool>,
    /// What the transport was told last. The window says it with each build,
    /// for every tab, and the transport may have to wait for a lock.
    told_shown: Cell<Option<bool>>,
    /// The field that had the keyboard before the shell came stays until the
    /// terminal takes a key: a composition of an input method may go on in it.
    start_field: Cell<bool>,
    /// Where the shell is, as last read.
    folder: Arc<Mutex<PathBuf>>,
    /// The git branch of `folder`, as last read without spawning subprocesses.
    branch: Arc<Mutex<Option<String>>>,
    /// The active Claude Code session info (`sessionId` + optional `name`)
    /// under the shell process tree, if any.
    claude_session: Arc<Mutex<Option<ClaudeSessionInfo>>>,
    /// What the scan has seen of an `agy` in this tab (#412).
    agy: crate::agy_scan::Slot,
    /// What of it the tab took last.
    agy_taken: RefCell<crate::agy_scan::Taken>,
    transport: Arc<dyn SessionTransport>,
    shown: RefCell<Shown>,
    drag: PointDragSession,
    clipboard: Clipboard,
    queue: RefCell<Option<Queue<Action>>>,
    open_failure: Arc<Mutex<OpenFailure>>,
    /// The destination that the last view of this terminal shows, and since when.
    told: RefCell<Option<(links::Destination, Instant)>>,
    search_slot: Arc<Mutex<SearchSlot>>,
    waker: RefCell<Option<Waker>>,
    /// The copies of all tabs of the window.
    copies: RefCell<Copies>,
    /// The view was moved since the user typed. The screen that shows it can
    /// be late.
    moved: Cell<bool>,
    /// Ignores held Enter/Space auto-repeats right after leaving an ask panel via that key.
    ignore_key_repeat: Cell<Option<RepeatKey>>,
}

fn rgb(color: Color) -> (u8, u8, u8) {
    (color.0, color.1, color.2)
}

/// One write, or none for no bytes.
fn at_once(bytes: Vec<u8>) -> Steps {
    if bytes.is_empty() {
        return Steps::new();
    }
    vec![(Duration::ZERO, bytes)]
}

/// Whether a paste may be so long. Refused before it is copied again: the
/// terminal cannot take more.
fn fits(text: &str) -> bool {
    let fits = text.len() <= INPUT_LIMIT - PASTE_MARKS;
    if !fits {
        eprintln!(
            "{CLI}: not pasted: {} bytes are more than the {INPUT_LIMIT} a paste takes",
            text.len()
        );
    }
    fits
}

/// No text is an empty paste: Claude Code looks for a picture in the clipboard
/// then (#301). Without bracketed paste it is nothing.
fn paste_steps(text: &str, now: &Now) -> Steps {
    let bracketed = now.screen.bracketed_paste;
    at_once(input::paste_for_app(text, bracketed, now.is_claude_code()))
}

/// What becomes of a text on its way into a tab, in this order.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Fate {
    /// The program has an input box, so nothing was typed. The text may have met
    /// it already.
    HandedBack(Met),
    Typing,
    /// Whether all of it was written. Also after [`Fate::HandedBack`].
    Done(bool),
}

impl Live {
    /// Starts the program of `session`. `wake` runs on the I/O thread of the
    /// terminal, or a little later on a thread of its own, and gets
    /// `session`: about 60 times a second at most for output of a visible
    /// session, once more when the program ends, and when the shell is in
    /// another folder or a program reports another status, visible or not.
    #[cfg(test)]
    pub fn start(
        session: SessionId,
        options: SpawnOptions,
        clipboard: Clipboard,
        wake: impl Fn(SessionId) + Send + Sync + 'static,
    ) -> Result<Rc<Self>, String> {
        Self::start_with_visibility(session, options, clipboard, true, wake)
    }

    /// Starts the program of `session` with an explicit initial visibility flag.
    /// Hidden background tabs (`initially_visible = false`) stay silent until
    /// shown, avoiding wasted redraws while background sessions resume.
    pub fn start_with_visibility(
        session: SessionId,
        mut options: SpawnOptions,
        clipboard: Clipboard,
        initially_visible: bool,
        wake: impl Fn(SessionId) + Send + Sync + 'static,
    ) -> Result<Rc<Self>, String> {
        options.colors = Some(DefaultColors {
            foreground: rgb(look::TERMINAL_FOREGROUND),
            background: rgb(look::TERMINAL_BACKGROUND),
        });
        let limiter = |error| format!("cannot start a thread: {error}");
        let wake = Arc::new(wake);
        // The system reports a folder with its links resolved.
        let start = std::fs::canonicalize(&options.cwd).unwrap_or_else(|_| options.cwd.clone());
        let start_branch = git_head::branch_for(&start);
        let folder = Arc::new(Mutex::new(start));
        let branch = Arc::new(Mutex::new(start_branch));
        let session_dir = options
            .env
            .iter()
            .rev()
            .find(|(k, _)| k == "CLAUDE_CONFIG_DIR")
            .map(|(_, p)| PathBuf::from(p).join("sessions"))
            .or_else(crate::claude_session::default_sessions_dir);
        let claude_session = Arc::new(Mutex::new(None));
        let pid = Arc::new(AtomicU32::new(0));
        // Reads the folder, git HEAD, and active Claude Code session info of
        // the shell, and wakes only when something changed. The last output is
        // followed by a read, so a `cd`, `git checkout`, `claude` start/exit,
        // or `/rename` is not missed.
        let names = wake::Limiter::new(folder::INTERVAL, {
            let (wake, folder, branch, claude_session, pid) = (
                Arc::clone(&wake),
                Arc::clone(&folder),
                Arc::clone(&branch),
                Arc::clone(&claude_session),
                Arc::clone(&pid),
            );
            move || {
                // Held over the read, so that an older read cannot win.
                let mut last = folder.lock().unwrap_or_else(PoisonError::into_inner);
                let shell_pid = pid.load(Ordering::SeqCst);
                let mut changed = false;
                if let Some(now) = folder::of_process(shell_pid) {
                    let next_branch = git_head::branch_for(&now);
                    let mut last_branch = branch.lock().unwrap_or_else(PoisonError::into_inner);
                    if *last != now || *last_branch != next_branch {
                        *last = now;
                        *last_branch = next_branch;
                        changed = true;
                    }
                }
                let next_claude = session_dir
                    .as_deref()
                    .and_then(|dir| crate::claude_session::for_process_tree_in(shell_pid, dir));
                let mut last_claude = claude_session
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if *last_claude != next_claude {
                    *last_claude = next_claude;
                    changed = true;
                }
                drop(last_claude);
                drop(last);
                if changed {
                    wake(session);
                }
            }
        })
        .map_err(limiter)?;
        let statuses = wake::Limiter::new(STATUS_INTERVAL, {
            let wake = Arc::clone(&wake);
            move || wake(session)
        })
        .map_err(limiter)?;
        let told = Arc::clone(&wake);
        let wakes = wake::Limiter::new(wake::INTERVAL, move || wake(session)).map_err(limiter)?;
        let wakes = Arc::new(wakes);
        let ended = Arc::clone(&wakes);
        let visible = Arc::new(AtomicBool::new(initially_visible));
        let seen = Arc::clone(&visible);
        // The terminal stays quiet after a wake until a snapshot is taken,
        // so a hidden session is silent from its first output on.
        let terminal = Terminal::spawn_watched(
            options,
            move || {
                if seen.load(Ordering::SeqCst) {
                    wakes.request();
                }
            },
            move |process| {
                pid.store(process, Ordering::SeqCst);
                names.request();
            },
            move || ended.request(),
            move || statuses.request(),
        )
        .map_err(|error| error.to_string())?;
        let transport: Arc<dyn SessionTransport> = Arc::new(InProcessTransport::new(terminal));
        let mut live = Self::from_transport(session, visible, folder, branch, transport, clipboard);
        // Keep the watcher's live cell, not a one-time copy at startup.
        Rc::get_mut(&mut live)
            .expect("freshly created Live")
            .claude_session = claude_session;
        live.set_waker(move || told(session));
        Ok(live)
    }

    /// Constructs a [`Live`] view handle backed by any [`SessionTransport`].
    pub fn from_transport(
        session: SessionId,
        visible: Arc<AtomicBool>,
        folder: Arc<Mutex<PathBuf>>,
        branch: Arc<Mutex<Option<String>>>,
        transport: Arc<dyn SessionTransport>,
        clipboard: Clipboard,
    ) -> Rc<Self> {
        let look = LinkLook {
            transport: Arc::clone(&transport),
            folder: Arc::clone(&folder),
            files: FileCheck::new(),
        };
        let shown = RefCell::new(Shown::new(transport.snapshot(), look));
        Rc::new(Self {
            session_id: session,
            ids: NodeIds::new(session),
            visible,
            told_shown: Cell::new(None),
            start_field: Cell::new(false),
            folder,
            branch,
            claude_session: Arc::new(Mutex::new(None)),
            agy: Default::default(),
            agy_taken: Default::default(),
            transport,
            shown,
            drag: PointDragSession::new(),
            clipboard,
            queue: RefCell::new(None),
            open_failure: Arc::default(),
            told: RefCell::default(),
            search_slot: Arc::default(),
            waker: RefCell::new(None),
            copies: RefCell::default(),
            moved: Cell::new(false),
            ignore_key_repeat: Cell::new(None),
        })
    }

    #[allow(dead_code)]
    pub fn transport(&self) -> &Arc<dyn SessionTransport> {
        &self.transport
    }

    /// Sets what draws the window again when something changes off the UI
    /// thread, other than the screen.
    pub fn set_waker(&self, wake: impl Fn() + Send + Sync + 'static) {
        let wake: Waker = Arc::new(wake);
        let files = Arc::clone(&wake);
        self.shown.borrow().look.files.set_waker(move || files());
        *self.waker.borrow_mut() = Some(wake);
    }

    /// The copies of the window, which this tab shares.
    pub(crate) fn set_copies(&self, copies: &Copies) {
        *self.copies.borrow_mut() = copies.clone();
    }

    /// Opens an address or a file. A failure shows a bar that closes itself.
    fn open(&self, target: &links::LinkTarget) {
        self.open_with(&links::open_program(), target);
    }

    fn open_with(&self, program: &Path, target: &links::LinkTarget) {
        let shown = match target {
            links::LinkTarget::Url(url) => (url.clone(), false),
            links::LinkTarget::File { path, .. } => (path.display().to_string(), true),
            links::LinkTarget::BangCommand(_) => return,
        };
        let failure = Arc::clone(&self.open_failure);
        let waker = self.waker.borrow().clone();
        links::open_with(program, target, move || {
            let wake = || waker.iter().for_each(|wake| wake());
            let lock = || failure.lock().unwrap_or_else(PoisonError::into_inner);
            let number = {
                let mut failure = lock();
                failure.number += 1;
                failure.shown = Some(shown);
                failure.number
            };
            wake();
            std::thread::sleep(OPEN_FAILED_SHOWN);
            let closed = {
                let mut failure = lock();
                failure.number == number && failure.shown.take().is_some()
            };
            if closed {
                wake();
            }
        });
    }

    #[cfg(test)]
    pub(crate) fn has_waker(&self) -> bool {
        self.waker.borrow().is_some()
    }

    pub fn attach(&self, queue: Queue<Action>) {
        *self.queue.borrow_mut() = Some(queue);
    }

    /// Says whether the window shows this session. A session that comes into
    /// view takes the output that arrived while it was hidden.
    pub fn set_visible(&self, visible: bool) {
        if self.told_shown.replace(Some(visible)) == Some(visible) {
            return;
        }
        self.transport.set_shown(visible);
        if !visible {
            self.start_field.set(false);
        }
        if !self.visible.swap(visible, Ordering::SeqCst) && visible {
            self.refresh();
        }
        // ⌘ can go up over another tab, and nothing says so here.
        if !visible {
            self.forget_held();
        }
    }

    /// Surface will not say here that ⌘ goes up: the terminal left the view,
    /// something covers it, or the window has another size.
    pub(crate) fn forget_held(&self) {
        let mut shown = self.shown.borrow_mut();
        if shown.held.is_some() {
            shown.hold(None);
        }
    }

    pub(crate) fn keep_start_field(&self) {
        self.start_field.set(true);
    }

    pub(crate) fn has_start_field(&self) -> bool {
        self.start_field.get()
    }

    /// The process id of the shell running in this session, if known.
    pub fn pid(&self) -> Option<u32> {
        self.transport.pid()
    }

    /// How the program ended. Reads transport state directly so hidden tabs
    /// do not need to rebuild a `CellGrid` just to report an exit.
    pub fn exit(&self) -> Option<ExitStatus> {
        self.transport.program_status().0
    }

    /// Reads both exit status and OSC 7501 program status in one transport call.
    pub fn program_status(&self) -> (Option<ExitStatus>, Option<ProgramStatus>) {
        self.transport.program_status()
    }

    #[cfg(test)]
    pub(crate) fn redraw_count(&self) -> u64 {
        self.shown.borrow().redraws
    }

    /// What the program reports of itself.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn status(&self) -> Option<ProgramStatus> {
        self.transport.program_status().1
    }

    /// The folder the shell is in, or was in when it could last be read.
    pub fn folder(&self) -> PathBuf {
        self.folder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The git branch of the shell's folder, if any.
    pub fn branch(&self) -> Option<String> {
        self.branch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The active Claude Code session info (`sessionId` + optional `name`)
    /// detected under this tab's shell, if any.
    pub fn claude_session(&self) -> Option<ClaudeSessionInfo> {
        self.claude_session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The slot that holds the Claude session of this tab. The scanner of
    /// daemon-backed tabs writes it, so it keeps a clone of this handle.
    pub(crate) fn claude_slot(&self) -> Arc<Mutex<Option<ClaudeSessionInfo>>> {
        Arc::clone(&self.claude_session)
    }

    /// What the scan says of the `agy` of this tab.
    pub(crate) fn agy_look(&self) -> crate::agy_scan::Look {
        self.agy
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .look
            .clone()
    }

    /// Whether the `agy` of the tab is known to have no conversation yet.
    pub(crate) fn agy_nothing_sent(&self) -> bool {
        self.agy
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .nothing_sent()
    }

    /// Whether an `agy` is on the terminal of the tab, in front or not.
    pub(crate) fn agy_there(&self) -> bool {
        self.agy
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .agy_there()
    }

    /// What the scan says of the `agy` of this tab, when that or the program
    /// that reports has changed since this was last asked (#412).
    pub(crate) fn agy_news(&self, app: Option<&str>) -> Option<crate::agy_scan::Look> {
        let look = self.agy_look();
        let mut taken = self.agy_taken.borrow_mut();
        crate::agy_scan::is_news(&mut taken, &look, app).then_some(look)
    }

    pub(crate) fn agy_slot(&self) -> crate::agy_scan::Slot {
        Arc::clone(&self.agy)
    }

    /// The active Claude Code session ID detected under this tab's shell, if any.
    #[allow(dead_code)]
    pub fn claude_session_id(&self) -> Option<String> {
        self.claude_session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|info| info.id.clone())
    }

    /// The active Claude Code session name (e.g. from `/rename`) detected under
    /// this tab's shell, if any.
    #[allow(dead_code)]
    pub fn claude_session_name(&self) -> Option<String> {
        self.claude_session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|info| info.name.clone())
    }

    /// Puts a line into the queue of the tab, as `tab open --cmd` types it,
    /// and says where to hear whether it was written.
    pub(crate) fn type_line(&self, line: String) -> Result<Receiver<bool>, String> {
        let (tell, written) = channel();
        let bytes = line.into_bytes();
        self.transport.acknowledge_status();
        self.transport
            .write_checked(
                bytes.len(),
                Box::new(move |_| at_once(bytes)),
                Box::new(move |typed| {
                    let _ = tell.send(typed);
                }),
            )
            .map_err(|err| format!("failed to write to terminal: {err}"))?;
        Ok(written)
    }

    /// Sends text (and optional Enter) from the Control Plane (`tab.send`), and
    /// says how many bytes and where to hear what becomes of it.
    ///
    /// For non-empty messages with `enter = true` sent to TUI agents (such as
    /// Claude Code) or long/pasted bursts, the trailing `\r` is written as a
    /// separate PTY write after a brief delay so TUI input parsers (e.g. Ink)
    /// do not swallow Enter as part of the paste burst.
    ///
    /// A text with Enter is only for a program that reports nothing as far as
    /// the window knows. When it turns out to be another one, nothing is typed
    /// and the text is handed back. So are several lines without Enter for the
    /// empty box of Claude Code: the message must be
    /// [delivered](crate::deliver::deliver).
    pub(crate) fn send_control_input(
        &self,
        text: &str,
        enter: bool,
        paste: bool,
        call: &Call,
    ) -> Result<(usize, Receiver<Fate>), String> {
        let typed = move |text: &str, now: &Now| match (text.is_empty(), enter) {
            (true, true) => at_once(b"\r".to_vec()),
            (true, false) => Steps::new(),
            _ => steps(text, paste, enter, now),
        };
        // For the answer. What is typed goes by the program as it is then.
        let shown = Now {
            screen: Arc::clone(&self.shown.borrow().snapshot),
            exit: None,
            status: self.status(),
            typed: 0,
        };
        let total = typed(text, &shown).iter().map(|(_, b)| b.len()).sum();
        let (tell, fate) = channel();
        if total == 0 {
            let _ = tell.send(Fate::Done(true));
            return Ok((0, fate));
        }
        let (text, call, told) = (text.to_owned(), call.clone(), tell.clone());
        let shell = Arc::clone(&self.transport);
        let make: MakeSteps = Box::new(move |now| {
            let reports = now.status.as_ref().is_some_and(|s| s.app.is_some());
            // An agent has a box before it says so. Without an answer about the
            // shell, nothing is typed here, and `deliver` asks again.
            let unreported = || {
                let front = |p| agent::in_front(AGENTS, Some(p)).is_some();
                shell.pid().is_none_or(front)
            };
            let mut steps = typed(&text, now);
            let handed_back = || {
                let met = Met::default();
                meet(&met, now);
                Fate::HandedBack(met)
            };
            let fate = match () {
                () if enter && !text.is_empty() && reports => handed_back(),
                () if enter && !text.trim().is_empty() && unreported() => handed_back(),
                () if !enter && needs_sign(&text, &steps, now) => handed_back(),
                () if call.begin() => Fate::Typing,
                () => return Steps::new(),
            };
            if matches!(fate, Fate::HandedBack(_)) {
                steps.clear();
            }
            let _ = told.send(fate);
            steps
        });
        let done = Box::new(move |written| {
            let _ = tell.send(Fate::Done(written));
        });
        self.transport.acknowledge_status();
        self.transport
            .write_checked(total, make, done)
            .map_err(|err| format!("failed to write to terminal: {err}"))?;
        Ok((total, fate))
    }

    /// Whether the program says what it does. A message for it is
    /// [delivered](crate::deliver::deliver), and not only typed.
    pub(crate) fn reports(&self) -> bool {
        self.status().is_some_and(|status| status.app.is_some())
    }

    /// The columns and rows of the terminal.
    pub fn size(&self) -> (u16, u16) {
        let size = self.shown.borrow().snapshot.size;
        (size.columns, size.rows)
    }

    /// Ends the program without waiting for it.
    pub fn end(&self) {
        self.transport.terminate();
    }

    /// Waits until a program that was told to end is gone.
    pub fn wait_for_end(&self) {
        self.transport.wait();
    }

    /// Asks for the keyboard focus, when the terminal is in the next view.
    pub fn focus(&self) {
        if let Some(queue) = &*self.queue.borrow() {
            queue.focus(&self.ids.input);
        }
    }

    /// Whether the program has put anything on the screen.
    pub(crate) fn has_written(&self) -> bool {
        let screen = self.transport.snapshot();
        screen.cursor_cell.is_some_and(|cell| cell != (0, 0))
            || screen.cells.iter().any(|cell| cell.character != ' ')
    }

    pub fn grid_id(&self) -> &str {
        &self.ids.grid
    }

    /// Takes the screen as it is now, and the answer of a search that has
    /// arrived.
    pub fn refresh(&self) {
        self.take_cleared();
        self.take_followed();
        self.take_answer();
        let changed = self.take_snapshot();
        self.search_again();
        if !self.take_answer() {
            let mut shown = self.shown.borrow_mut();
            if changed {
                shown.redraw();
            } else {
                // The disk may have answered, or the screen be current now.
                shown.look_again();
            }
        }
        let past_edge = self.shown.borrow_mut().past_edge.take();
        if let Some(input) = past_edge.filter(|_| changed) {
            self.extend_selection(input, false);
        } else {
            self.shown.borrow_mut().past_edge = past_edge;
        }
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, SearchSlot> {
        self.search_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the screen without drawing it. True when it is another one, and
    /// then an open search is out of date.
    fn take_snapshot(&self) -> bool {
        let screens = self.transport.times().map_or(0, Times::screens);
        let snapshot = self.transport.snapshot();
        let mut shown = self.shown.borrow_mut();
        shown.screens = screens;
        if Arc::ptr_eq(&snapshot, &shown.snapshot) {
            return false;
        }
        if snapshot.size != shown.snapshot.size {
            // Its lines are wrapped at other places now.
            shown.selection = None;
            shown.end_gesture();
        }
        shown.snapshot = snapshot;
        if !shown.search_query.is_empty() {
            self.slot().stale = true;
        }
        true
    }

    /// Starts the search that new output asks for, or has the window woken
    /// when it is due.
    fn search_again(&self) {
        let now = Instant::now();
        let due = {
            let slot = self.slot();
            if !slot.stale || slot.running {
                return;
            }
            slot.due()
        };
        let Some(due) = due.filter(|due| *due > now) else {
            let query = self.shown.borrow().search_query.clone();
            if !query.is_empty() {
                self.ask(&query);
            }
            return;
        };
        let Some(waker) = self.waker.borrow().clone() else {
            return;
        };
        let mut slot = self.slot();
        if slot.timer.is_some_and(|timer| timer > now && timer <= due) {
            return;
        }
        slot.timer = Some(due);
        let _ = std::thread::Builder::new()
            .name("rusterm-search-timer".into())
            .spawn(move || {
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                waker();
            });
    }

    /// Asks for the matches of `query`. An answer that comes later, from
    /// another thread, wakes the window.
    fn ask(&self, query: &str) {
        let slot = Arc::clone(&self.search_slot);
        let started = Instant::now();
        let number = {
            let mut slot = self.slot();
            slot.stale = false;
            slot.running = true;
            slot.started = Some(started);
            slot.query
        };
        let waker = self.waker.borrow().clone();
        let asker = std::thread::current().id();
        self.transport.search(
            query,
            Box::new(move |matches| {
                {
                    let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
                    if slot.query != number {
                        return;
                    }
                    slot.running = false;
                    slot.cost = started.elapsed();
                    slot.answer = Some(matches);
                }
                if std::thread::current().id() != asker {
                    waker.iter().for_each(|wake| wake());
                }
            }),
        );
    }

    /// Shows the matches that have arrived. False when there are none.
    fn take_answer(&self) -> bool {
        let answer = self.slot().answer.take();
        let Some(matches) = answer else {
            return false;
        };
        let jump = std::mem::take(&mut self.shown.borrow_mut().search_jump);
        // A failed search keeps the last result of its query. The result of
        // the query before it is not one of them.
        if matches.is_none() && !jump {
            return false;
        }
        let matches = matches.unwrap_or_default();
        let latest = matches.last().copied().filter(|_| jump);
        self.slot().new_list();
        let last = matches.len().checked_sub(1);
        let mut shown = self.shown.borrow_mut();
        shown.search_current = match (jump, shown.search_current) {
            (false, Some(current)) => last.map(|last| current.min(last)),
            _ => last,
        };
        shown.search_matches = matches;
        shown.redraw();
        drop(shown);
        if let Some(latest) = latest {
            self.go_to(latest);
        }
        true
    }

    /// Scrolls to a match. Where it is by then can come later.
    fn go_to(&self, found: SearchMatch) {
        let query = self.shown.borrow().search_query.clone();
        let slot = Arc::clone(&self.search_slot);
        let list = self.slot().list;
        let wake = self.wake_from_elsewhere();
        self.moved.set(true);
        self.transport.follow_match(
            &query,
            found,
            Box::new(move |now| {
                let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
                if slot.list == list {
                    slot.followed.extend(now.map(|now| (found, now)));
                }
                drop(slot);
                wake();
            }),
        );
        self.take_followed();
        self.take_snapshot();
        self.shown.borrow_mut().redraw();
    }

    /// Wakes the window, unless it is called on this thread.
    fn wake_from_elsewhere(&self) -> impl Fn() + Send + 'static {
        let waker = self.waker.borrow().clone();
        let asker = std::thread::current().id();
        move || {
            if std::thread::current().id() != asker {
                waker.iter().for_each(|wake| wake());
            }
        }
    }

    /// Moves the matches to where a scroll has found them.
    fn take_followed(&self) {
        let followed = std::mem::take(&mut self.slot().followed);
        for (found, now) in followed {
            let mut shown = self.shown.borrow_mut();
            let gone = follow(&mut shown.search_matches, found, now);
            shown.search_current = shown.search_current.map(|i| i.saturating_sub(gone));
            shown.redraw();
        }
    }

    /// What was asked for and not yet shown is no longer wanted.
    fn drop_answers(&self) {
        let mut slot = self
            .search_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        slot.query += 1;
        slot.answer = None;
        slot.new_list();
        slot.running = false;
        slot.stale = false;
    }

    /// `(current_1based, total)` of the matches that are shown.
    pub fn search_count(&self) -> (usize, usize) {
        let shown = self.shown.borrow();
        let current = shown.search_current.map_or(0, |current| current + 1);
        (current, shown.search_matches.len())
    }

    /// Sets the terminal font size (clamped to `9.0..=28.0`) and redraws.
    pub fn set_font_size(&self, size: f32) {
        if !size.is_finite() {
            return;
        }
        let clamped = size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
        let mut shown = self.shown.borrow_mut();
        if (clamped - shown.font_size).abs() <= f32::EPSILON {
            return;
        }
        shown.font_size = clamped;
        shown.cell = CellMetrics {
            width: clamped * 0.6,
            height: cells::line_height(clamped),
        };
        shown.redraw();
    }

    /// Current terminal font size in logical pixels.
    #[allow(dead_code)]
    pub fn font_size(&self) -> f32 {
        self.shown.borrow().font_size
    }

    /// Searches scrollback and screen for `query`, scrolls to the latest match,
    /// highlights all matches, and returns `(current_1based, total)`. For a
    /// tab of `rustermd` the answer comes later: until then this is what was
    /// shown before.
    pub fn set_search(&self, query: &str) -> (usize, usize) {
        if query.is_empty() {
            self.clear_search();
            return (0, 0);
        }
        self.drop_answers();
        {
            let mut shown = self.shown.borrow_mut();
            shown.search_query = query.to_owned();
            shown.search_jump = true;
        }
        self.ask(query);
        self.take_answer();
        self.search_count()
    }

    /// Moves to the next (`forward = true`) or previous (`forward = false`)
    /// search match, wrapping around, scrolls to it, and returns
    /// `(current_1based, total)`.
    pub fn step_search(&self, forward: bool) -> (usize, usize) {
        self.refresh();
        let found = {
            let mut shown = self.shown.borrow_mut();
            let total = shown.search_matches.len();
            if total == 0 {
                return (0, 0);
            }
            let next = match (shown.search_current, forward) {
                (Some(i), true) => (i + 1) % total,
                (None, true) => 0,
                (Some(i), false) => (i + total - 1) % total,
                (None, false) => total - 1,
            };
            shown.search_current = Some(next);
            shown.search_matches[next]
        };
        self.go_to(found);
        self.search_count()
    }

    /// Clears active search highlights and query.
    pub fn clear_search(&self) {
        self.drop_answers();
        let mut shown = self.shown.borrow_mut();
        if shown.search_query.is_empty()
            && shown.search_matches.is_empty()
            && shown.search_current.is_none()
        {
            return;
        }
        shown.search_query.clear();
        shown.search_matches.clear();
        shown.search_current = None;
        shown.redraw();
    }

    /// Clears saved scrollback history and redraws at the bottom of the screen.
    /// The selection and the matches name lines that are gone.
    /// For a tab of `rustermd` that is when it has answered.
    pub fn clear_scrollback(&self) {
        self.drop_selection();
        let slot = Arc::clone(&self.search_slot);
        let wake = self.wake_from_elsewhere();
        self.transport.clear_later(Box::new(move |cleared| {
            slot.lock().unwrap_or_else(PoisonError::into_inner).cleared |= cleared;
            wake();
        }));
        self.take_cleared();
    }

    /// The lines are about to be at other places, and the screen that says
    /// where can be late.
    fn drop_selection(&self) {
        self.shown.borrow_mut().end_gesture();
        self.clear_selection();
    }

    fn take_cleared(&self) {
        if !std::mem::take(&mut self.slot().cleared) {
            return;
        }
        self.drop_answers();
        let snapshot = self.transport.snapshot();
        let query = {
            let mut shown = self.shown.borrow_mut();
            shown.snapshot = snapshot;
            shown.selection = None;
            shown.end_gesture();
            shown.search_matches.clear();
            shown.search_current = None;
            shown.search_jump = true;
            shown.search_query.clone()
        };
        if !query.is_empty() {
            self.ask(&query);
            if self.take_answer() {
                return;
            }
        }
        self.shown.borrow_mut().redraw();
    }

    fn is_claude_code(&self) -> bool {
        self.status()
            .and_then(|s| s.app)
            .is_some_and(|app| app == "claude-code")
    }

    /// Resizes the program to the cells that fit. Returns true when the view
    /// must be built again.
    pub fn fit(&self, fit: CellGridFit) -> bool {
        let side = |count: u32| u16::try_from(count).unwrap_or(u16::MAX);
        let px = |value: f32| value.round().clamp(0.0, f32::from(u16::MAX)) as u16;
        self.shown.borrow_mut().cell = fit.cell;
        let before = self.shown.borrow().snapshot.size;
        if (side(fit.columns), side(fit.rows)) != (before.columns, before.rows) {
            self.drop_selection();
        }
        if let Err(error) = self.transport.resize(
            side(fit.columns),
            side(fit.rows),
            px(fit.cell.width),
            px(fit.cell.height),
        ) {
            eprintln!("{CLI}: cannot resize the terminal: {error}");
        }
        self.refresh();
        let changed = self.shown.borrow().snapshot.size != before;
        if changed {
            let mut shown = self.shown.borrow_mut();
            shown.redraw();
        }
        changed
    }

    /// Sends what the user typed: the view returns to the bottom and the
    /// selection goes away. Returns `true` when the bytes were accepted.
    fn send(&self, bytes: &[u8]) -> bool {
        self.transport.acknowledge_status();
        // A program that ended or stopped reading takes no input.
        if self.transport.write_user(bytes).is_err() {
            return false;
        }
        if self.moved.take() || self.shown.borrow().snapshot.scroll_offset > 0 {
            self.transport.scroll_to_bottom();
        }
        self.typed();
        true
    }

    /// [`Self::send`] of human input that depends on the program as it is then.
    fn send_checked(&self, size: usize, make: MakeSteps) -> bool {
        self.transport.acknowledge_status();
        let sent = self
            .transport
            .write_user_checked(size, make, Box::new(|_| {}));
        if sent.is_ok() {
            self.typed();
        }
        sent.is_ok()
    }

    /// Explicit human-clicked command execution sent as one atomic
    /// guard-protected batch on daemon transports (`WriteHumanCommandSteps`).
    fn send_human_command(&self, size: usize, make: MakeSteps) -> bool {
        self.transport.acknowledge_status();
        let sent = self
            .transport
            .write_human_command_checked(size, make, Box::new(|_| {}));
        if sent.is_ok() {
            self.typed();
        }
        sent.is_ok()
    }

    /// Types `line` when the user has typed nothing since `seq`. `done` hears
    /// whether it was typed.
    pub(crate) fn type_untouched(&self, line: String, seq: u64, done: SentDone) {
        self.transport.acknowledge_status();
        let size = line.len();
        let make: MakeSteps = Box::new(move |now| {
            if now.typed == seq && now.exit.is_none() {
                at_once(line.into_bytes())
            } else {
                Steps::new()
            }
        });
        let _ = self.transport.write_checked(size, make, done);
    }

    fn typed(&self) {
        let (scrolled, selected) = {
            let shown = self.shown.borrow();
            (shown.snapshot.scroll_offset > 0, shown.selection.is_some())
        };
        if selected {
            let mut shown = self.shown.borrow_mut();
            shown.selection = None;
            shown.redraw();
        }
        if scrolled {
            self.refresh();
        }
    }

    /// Runs an extracted `! <cmd>` shell command in the active terminal.
    #[cfg(test)]
    pub fn run_bang_command(&self, cmd: &str) {
        self.run_shown(cmd, None);
    }

    /// Runs a command, when the screen still has what the user `seen`.
    ///
    /// Inside Claude Code, sends a standalone `b"!"` immediately so Ink enters
    /// native Bash Mode, waits 35ms off the UI thread before pasting `cmd`, and
    /// waits 20ms before sending `b"\r"` to execute. Outside Claude Code, writes
    /// `paste(cmd, bracketed)` + `b"\r"` at once.
    fn run_shown(&self, cmd: &str, seen: Option<&SeenCommand>) {
        if cmd.trim().is_empty() {
            self.focus();
            return;
        }
        if cmd.len() > INPUT_LIMIT - PASTE_MARKS - 4 {
            eprintln!(
                "{CLI}: command not run: {} bytes are more than the {INPUT_LIMIT} limit",
                cmd.len()
            );
            self.focus();
            return;
        }
        let (cmd, seen) = (cmd.to_owned(), seen.cloned());
        self.send_human_command(
            cmd.len(),
            Box::new(move |now| {
                let gone = |seen: &SeenCommand| {
                    !links::still_shown(&now.screen, &seen.screen, &seen.block)
                };
                if seen.as_ref().is_some_and(gone) {
                    return Steps::new();
                }
                let mut bytes = input::paste(&cmd, now.screen.bracketed_paste);
                if now.is_claude_code() {
                    return vec![
                        (Duration::ZERO, b"!".to_vec()),
                        (Duration::from_millis(35), bytes),
                        (Duration::from_millis(20), b"\r".to_vec()),
                    ];
                }
                bytes.push(b'\r');
                at_once(bytes)
            }),
        );
        self.focus();
    }

    /// Types a command that was clicked, without its Enter.
    fn type_shown(&self, cmd: String) {
        let screen = Arc::clone(&self.shown.borrow().snapshot);
        self.send_checked(
            cmd.len(),
            Box::new(move |now| {
                let has = |screen: &Snapshot| {
                    let mut blocks = links::visible_bang_blocks(screen).into_iter();
                    blocks.find(|block| block.command == cmd)
                };
                // One that left between the press and the release is typed as
                // it was seen at the press.
                let still = has(&screen)
                    .is_none_or(|block| links::still_shown(&now.screen, &screen, &block));
                if !still {
                    return Steps::new();
                }
                let bracketed = now.screen.bracketed_paste;
                at_once(input::encode_bang_command(
                    &cmd,
                    bracketed,
                    now.is_claude_code(),
                ))
            }),
        );
    }

    fn run_tty_command(&self, cmd: &str, seen: Option<&SeenCommand>) {
        if cmd.trim().is_empty() || cmd.chars().any(char::is_control) {
            return;
        }
        // An agent following the Rusterm guide may suggest the wrapper itself.
        if cmd
            .split_ascii_whitespace()
            .take(3)
            .eq([crate::names::CLI, "tty", "--"])
        {
            let args = cmd
                .trim_start()
                .strip_prefix(crate::names::CLI)
                .unwrap_or(cmd);
            self.run_shown(&format!("{}{args}", crate::instance_name()), seen);
            return;
        }
        // Quote once for the caller. Run expansions, redirections and
        // pipelines only in the shell connected to the temporary PTY.
        let quoted = cmd.replace('\'', "'\\''");
        let line = format!("{} tty -- /bin/sh -c '{quoted}'", crate::instance_name());
        self.run_shown(&line, seen);
    }

    /// Copies an extracted `! <cmd>` shell command to the clipboard and restores
    /// keyboard focus to the terminal.
    pub fn copy_bang_command(&self, cmd: &str) {
        if !cmd.is_empty() {
            self.copy_text(&links::visible_copy(cmd));
        }
        self.focus();
    }

    fn copy_text(&self, text: &str) {
        if let Err(error) = self.copies.borrow().put(&self.clipboard, text) {
            eprintln!("{CLI}: {error}");
        }
    }

    pub fn copy(&self) {
        let selection = self.shown.borrow().selection;
        let Some(selection) = selection else {
            return;
        };
        let (start, end) = selection.ordered();
        let copying = self.copies.borrow().start();
        let clipboard = self.clipboard.clone();
        let done = Box::new(move |text| copying.finish(&clipboard, text));
        self.transport.copy_between(start, end, done);
    }

    pub fn paste(&self) {
        // Asked before the clipboard is read: a copy that ends between the two
        // is in the clipboard then.
        let late = self.copies.borrow().late();
        self.paste_text(copies::text_of(&self.clipboard), late);
    }

    /// Pastes what [`copies::text_of`] gave, or what the copy gives that was
    /// on its way then.
    pub(crate) fn paste_text(&self, text: Option<String>, late: Option<Arc<Copied>>) {
        let Some(late) = late else {
            if let Some(text) = text.filter(|text| fits(text)) {
                self.send_checked(text.len(), Box::new(move |now| paste_steps(&text, now)));
            }
            return;
        };
        // The text of ⌘C is on its way, and ⌘V means that text. What is typed
        // after it stays behind it.
        let copied = Arc::clone(&late);
        self.transport
            .hold_input(Box::new(move |stop| late.wait(stop)));
        self.send_checked(
            0,
            Box::new(move |now| {
                let text = copied.or(text).filter(|text| fits(text));
                text.map_or_else(Steps::new, |text| paste_steps(&text, now))
            }),
        );
    }

    /// Ignores auto-repeated unmodified `key` presses until another key, text, or pointer down arrives.
    pub(crate) fn ignore_next_key_repeat(&self, key: RepeatKey) {
        self.ignore_key_repeat.set(Some(key));
    }

    /// What a key press does, or `None` when it is not for the terminal.
    pub fn key(self: &Rc<Self>, press: &KeyPress) -> Option<Action> {
        if let Some(key) = self.ignore_key_repeat.get() {
            let matches = match key {
                RepeatKey::Enter => press.key == Key::Enter,
                RepeatKey::Space => press.key == Key::Space,
            };
            if press.repeat && matches && press.modifiers.is_empty() {
                return Some(action(|| {}));
            }
            self.ignore_key_repeat.set(None);
        }
        let command = Modifiers {
            meta: true,
            ..Modifiers::default()
        };
        let live = Rc::clone(self);
        if press.modifiers == command {
            return match &press.key {
                Key::Character(c) if c.eq_ignore_ascii_case("c") => {
                    Some(action(move || live.copy()))
                }
                Key::Character(c) if c.eq_ignore_ascii_case("v") => {
                    Some(action(move || live.paste()))
                }
                _ => None,
            };
        }
        let (application_cursor, keyboard_flags) = {
            let shown = self.shown.borrow();
            (
                shown.snapshot.application_cursor,
                shown.snapshot.keyboard_flags,
            )
        };
        let bytes = input::encode(press, application_cursor, keyboard_flags)?;
        let press = press.clone();
        Some(action(move || {
            let _part = part("key");
            if live.transport.is_current() {
                live.send_key(&bytes, false);
                return;
            }
            // The modes of the program are not known here.
            let press = press.clone();
            live.send_checked(
                bytes.len(),
                Box::new(move |now| {
                    let (cursor, flags) =
                        (now.screen.application_cursor, now.screen.keyboard_flags);
                    at_once(input::encode(&press, cursor, flags).unwrap_or_default())
                }),
            );
        }))
    }

    /// [`Self::send`] of a key, which is measured on its way.
    fn send_key(&self, bytes: &[u8], echo: bool) {
        let times = self.transport.times();
        if let Some(times) = times {
            times.key_of(echo, || self.transport.pid());
        }
        if !self.send(bytes) {
            if let Some(times) = times {
                times.refused();
            }
        }
    }

    /// Text that was typed or that an input method committed.
    pub fn text(&self, text: &str) {
        self.ignore_key_repeat.set(None);
        if !text.is_empty() {
            let _part = part("key");
            self.send_key(&input::paste(text, false), true);
        }
    }

    /// The pointer from the top left of the grid, while ⌘ is down over it.
    fn held_at(
        keys: Modifiers,
        position: Option<(f32, f32)>,
        bounds: surface::Rect,
    ) -> Option<(f32, f32)> {
        position
            .filter(|&(x, y)| keys.meta && bounds.contains(x, y))
            .map(|(x, y)| (x - bounds.x, y - bounds.y))
    }

    /// Whether [`Shown::hold`] has anything to do: ⌘ went down or up, or the
    /// pointer is over another cell with it. Without ⌘ a move does nothing.
    fn holds_anew(shown: &Shown, at: Option<(f32, f32)>) -> bool {
        match (&shown.held, at) {
            (None, None) => false,
            (Some(held), Some(at)) => shown.cell_under(held.at) != shown.cell_under(at),
            _ => true,
        }
    }

    /// Whether the terminal screen should accept `input` through raw pointer
    /// capture instead of letting it fall back to ordinary pointer routing.
    fn accepts_pointer_input(&self, input: PointerInput) -> bool {
        let shown = self.shown.borrow();
        let bypass = input.modifiers.alt || input.modifiers.shift;
        match input.phase {
            PointerPhase::Down => match input.button {
                Some(PointerButton::Primary) => true,
                Some(PointerButton::Middle | PointerButton::Secondary) => {
                    shown.snapshot.mouse_mode != MouseMode::None && !bypass
                }
                _ => false,
            },
            PointerPhase::Move => {
                let held = Self::held_at(input.modifiers, Some(input.position), input.bounds);
                if shown.gesture.is_some() || Self::holds_anew(&shown, held) {
                    true
                } else if shown.snapshot.mouse_mode == MouseMode::Motion && !bypass {
                    let (row, col) = cells::cell_at(
                        &shown.snapshot,
                        shown.cell,
                        input.position.0 - input.bounds.x,
                        input.position.1 - input.bounds.y,
                    );
                    shown.last_hover_cell != Some((col, row))
                } else {
                    false
                }
            }
            PointerPhase::Up | PointerPhase::Cancel => shown.gesture.is_some(),
        }
    }

    /// Zero-slop raw pointer handler for the terminal screen: immediate anchor
    /// on `Down`, double-click word & triple-click logical-line selection,
    /// direct `Modifiers.meta` `⌘+Click` link detection, `Alt`/`Shift` TUI
    /// mouse bypass, and immediate SGR/X10 button/drag/motion reporting.
    pub fn pointer_input(&self, input: PointerInput) {
        match input.phase {
            PointerPhase::Down => self.pointer_down(input),
            PointerPhase::Move => self.pointer_move(input),
            PointerPhase::Up => self.pointer_up(input),
            PointerPhase::Cancel => self.pointer_cancel(input),
        }
        let held = Self::held_at(input.modifiers, Some(input.position), input.bounds);
        self.shown.borrow_mut().hold(held);
    }

    fn pointer_down(&self, input: PointerInput) {
        self.ignore_key_repeat.set(None);
        self.shown.borrow_mut().past_edge = None;
        let (screen, pos, col, row, mouse_mode, sgr_mouse) = {
            let shown = self.shown.borrow();
            let (row, col) = cells::cell_at(
                &shown.snapshot,
                shown.cell,
                input.position.0 - input.bounds.x,
                input.position.1 - input.bounds.y,
            );
            let pos = cells::position(&shown.snapshot, row, col);
            (
                Arc::clone(&shown.snapshot),
                pos,
                col,
                row,
                shown.snapshot.mouse_mode,
                shown.snapshot.sgr_mouse,
            )
        };

        // ⌘ + Primary Click on a URL, file path, or `! <cmd>` block takes precedence
        // even inside a TUI with mouse reporting enabled.
        if input.modifiers.meta && input.button == Some(PointerButton::Primary) {
            if let Some(links::Link::Told { to, cells }) =
                links::link_at(&screen, &self.folder(), row, col)
            {
                if self.press_told(&to, &cells, input.position) {
                    return;
                }
            }
            let found =
                links::detect_shown_at(self.transport.as_ref(), &screen, &self.folder(), pos);
            // A command is looked for again right before it runs. What else is
            // in the place may be gone.
            let runs = matches!(found, Some(links::LinkTarget::BangCommand(_)));
            if !runs && !self.transport.is_current() {
                self.focus();
                return;
            }
            if let Some(target) = found {
                let mut shown = self.shown.borrow_mut();
                shown.gesture = Some(PointerGesture::CmdClick {
                    origin: input.position,
                });
                shown.pressed_link = Some(target);
                shown.last_hover_cell = None;
                drop(shown);
                self.focus();
                return;
            }
        }

        // TUI mouse reporting (unless Alt or Shift is held to bypass for local selection).
        let bypass = input.modifiers.alt || input.modifiers.shift;
        if mouse_mode != MouseMode::None && !bypass {
            // The program that wanted it may have ended.
            if !self.transport.is_current() {
                self.focus();
                return;
            }
            let prefer_local_drag = input.button == Some(PointerButton::Primary)
                && (self.is_claude_code() || mouse_mode == MouseMode::Click);
            if prefer_local_drag {
                if input.click_count < 2 {
                    let Some(button) = encode_pointer_button(input.button) else {
                        return;
                    };
                    {
                        let mut shown = self.shown.borrow_mut();
                        shown.gesture = Some(PointerGesture::ClickOrSelect {
                            origin: input.position,
                            pos,
                            col,
                            row,
                            button,
                            modifiers: input.modifiers,
                            sgr_mouse,
                        });
                        shown.last_hover_cell = None;
                        if shown.selection.take().is_some() {
                            shown.redraw();
                        }
                    }
                    self.focus();
                    return;
                }
                // Double/triple click falls through to local word/line selection below.
            } else {
                let Some(button) = encode_pointer_button(input.button) else {
                    return;
                };
                let bytes = input::encode_mouse(
                    input::MouseEventKind::Press,
                    button,
                    col,
                    row,
                    input.modifiers,
                    sgr_mouse,
                );
                {
                    let mut shown = self.shown.borrow_mut();
                    shown.gesture = Some(PointerGesture::MouseReport {
                        button,
                        last_cell: (col, row),
                    });
                    shown.last_hover_cell = None;
                    if shown.selection.take().is_some() {
                        shown.redraw();
                    }
                }
                let _ = self.transport.write_user(&bytes);
                self.focus();
                return;
            }
        }

        // Local text selection (Primary button only).
        if input.button != Some(PointerButton::Primary) {
            return;
        }

        let snapshot = Arc::clone(&self.shown.borrow().snapshot);
        let (mode, anchor_span, selection, dragged) = if input.click_count >= 3 {
            let span = line_bounds(self.transport.as_ref(), &snapshot, pos);
            (
                SelectionMode::Line,
                span,
                Some(Selection {
                    anchor: span.0,
                    head: span.1,
                }),
                true,
            )
        } else if input.click_count == 2 {
            let span = word_bounds(self.transport.as_ref(), pos);
            (
                SelectionMode::Word,
                span,
                Some(Selection {
                    anchor: span.0,
                    head: span.1,
                }),
                true,
            )
        } else {
            (SelectionMode::Char, (pos, pos), None, false)
        };

        {
            let mut shown = self.shown.borrow_mut();
            shown.gesture = Some(PointerGesture::Select {
                mode,
                anchor_span,
                dragged,
            });
            shown.last_hover_cell = None;
            if selection != shown.selection {
                shown.selection = selection;
                shown.redraw();
            }
        }
        self.focus();
    }

    /// ⌘+Click on a link whose text is not its address. It opens the string that
    /// the window shows, once that was there long enough to be read. Before that
    /// the press opens nothing. False when it is not taken: the link is refused,
    /// or it is a file that no box has shown.
    fn press_told(
        &self,
        to: &links::Destination,
        cells: &[links::LinkCells],
        origin: (f32, f32),
    ) -> bool {
        let mut shown = self.shown.borrow_mut();
        let has_box = shown.link.told.as_ref().is_some_and(|told| told.to == *to);
        let target = to.target();
        // Whether a file is there is not asked for a press: a server that is
        // gone would hold the window.
        let will_have_one =
            || matches!(target, links::LinkTarget::Url(_)) && shown.place_of(to, cells).is_some();
        if !self.transport.is_current() || !(has_box || will_have_one()) {
            return false;
        }
        let read = has_box
            && self
                .told
                .borrow()
                .as_ref()
                .is_some_and(|(last, since)| last == to && since.elapsed() >= READ_AFTER);
        let opens = read
            && match &target {
                links::LinkTarget::File { path, .. } => shown.look.files.is_there(path),
                _ => true,
            };
        shown.gesture = Some(PointerGesture::CmdClick { origin });
        shown.pressed_link = opens.then_some(target);
        shown.last_hover_cell = None;
        drop(shown);
        self.focus();
        true
    }

    /// The box with the destination of the link under the pointer. It has no
    /// node that takes the pointer, and is over everything else, so nothing
    /// hides a part of it.
    fn told_view(&self, told: &Told) -> V {
        let session = self.session_id;
        let place = &told.place;
        let (beside, above) = link_box::PADDING;
        let lines = place.lines.iter().enumerate().map(|(index, line)| {
            View::new(
                Node::new(Role::Text, line)
                    .id(format!("link-destination-{session}-{index}"))
                    .text(line)
                    .styled(
                        crate::view::type_style(
                            link_box::FONT_SIZE,
                            look::ON_SURFACE,
                            look::FONT_FAMILY,
                        )
                        .height(Length::Px(link_box::LINE_HEIGHT)),
                    ),
            )
        });
        let style = Style::column()
            .absolute(Insets {
                left: Length::Px(0.),
                top: Length::Px(place.top),
                right: Length::Auto,
                bottom: Length::Auto,
            })
            .width(Length::Px(place.width))
            .height(Length::Px(place.height))
            .padding_edges(Edges::new(beside, above, beside, above))
            .radius(8.)
            .background(look::SURFACE_HIGH);
        View::new(
            Node::new(Role::Tooltip, told.to.shown())
                .id(format!("link-destination-{session}"))
                .styled(style),
        )
        .children(lines.collect::<Vec<_>>())
    }

    fn pointer_move(&self, input: PointerInput) {
        let gesture = self.shown.borrow().gesture;
        match gesture {
            Some(PointerGesture::CmdClick { origin, .. }) => {
                if (input.position.0 - origin.0).hypot(input.position.1 - origin.1) > 6.0 {
                    self.shown.borrow_mut().end_gesture();
                }
            }
            Some(PointerGesture::MouseReport { button, last_cell }) => {
                let packet = {
                    let mut shown = self.shown.borrow_mut();
                    let snap = &shown.snapshot;
                    if !matches!(snap.mouse_mode, MouseMode::Drag | MouseMode::Motion) {
                        return;
                    }
                    let (row, col) = cells::cell_at(
                        snap,
                        shown.cell,
                        input.position.0 - input.bounds.x,
                        input.position.1 - input.bounds.y,
                    );
                    if (col, row) == last_cell {
                        return;
                    }
                    let bytes = input::encode_mouse(
                        input::MouseEventKind::Drag,
                        button,
                        col,
                        row,
                        input.modifiers,
                        snap.sgr_mouse,
                    );
                    shown.gesture = Some(PointerGesture::MouseReport {
                        button,
                        last_cell: (col, row),
                    });
                    bytes
                };
                let _ = self.transport.write_user(&packet);
            }
            Some(PointerGesture::ClickOrSelect {
                origin,
                pos,
                col,
                row,
                ..
            }) => {
                let moved_cell = {
                    let shown = self.shown.borrow();
                    let (cur_row, cur_col) = cells::cell_at(
                        &shown.snapshot,
                        shown.cell,
                        input.position.0 - input.bounds.x,
                        input.position.1 - input.bounds.y,
                    );
                    (cur_col, cur_row) != (col, row)
                };
                let moved_px =
                    (input.position.0 - origin.0).hypot(input.position.1 - origin.1) > 3.0;
                if moved_cell || moved_px {
                    self.update_selection_move(input, SelectionMode::Char, (pos, pos), true);
                }
            }
            Some(PointerGesture::Select {
                mode,
                anchor_span,
                dragged,
            }) => {
                self.update_selection_move(input, mode, anchor_span, dragged);
            }
            Some(PointerGesture::Over) | None => {
                // Hover motion in DEC ?1003h (`MouseMode::Motion`) with no button pressed.
                let bypass = input.modifiers.alt || input.modifiers.shift;
                // The program that wanted it may have ended.
                if bypass || !self.transport.is_current() {
                    return;
                }
                let packet = {
                    let mut shown = self.shown.borrow_mut();
                    let (sgr_mouse, col, row) = {
                        let snap = &shown.snapshot;
                        if snap.mouse_mode != MouseMode::Motion {
                            return;
                        }
                        let (row, col) = cells::cell_at(
                            snap,
                            shown.cell,
                            input.position.0 - input.bounds.x,
                            input.position.1 - input.bounds.y,
                        );
                        (snap.sgr_mouse, col, row)
                    };
                    if shown.last_hover_cell == Some((col, row)) {
                        return;
                    }
                    shown.last_hover_cell = Some((col, row));
                    input::encode_mouse(
                        input::MouseEventKind::Move,
                        3,
                        col,
                        row,
                        input.modifiers,
                        sgr_mouse,
                    )
                };
                let _ = self.transport.write_user(&packet);
            }
        }
    }

    fn update_selection_move(
        &self,
        input: PointerInput,
        mode: SelectionMode,
        anchor_span: (Position, Position),
        dragged: bool,
    ) {
        // Auto-scroll proportionally when drag-selecting past top/bottom edges.
        let cell_height = self.shown.borrow().cell.height.max(1.0);
        let scroll_lines = if input.position.1 < input.bounds.y {
            let overshoot = input.bounds.y - input.position.1;
            ((overshoot / cell_height).ceil() as i32).clamp(1, MAX_EDGE_SCROLL_LINES)
        } else if input.position.1 > input.bounds.y + input.bounds.height {
            let overshoot = input.position.1 - (input.bounds.y + input.bounds.height);
            -((overshoot / cell_height).ceil() as i32).clamp(1, MAX_EDGE_SCROLL_LINES)
        } else {
            0
        };
        if scroll_lines != 0 {
            self.moved.set(true);
            self.transport.scroll(scroll_lines);
            if self.take_snapshot() {
                self.shown.borrow_mut().redraw();
            }
        }
        // Set first: the size of the new screen can have ended the gesture.
        let mut shown = self.shown.borrow_mut();
        shown.gesture = Some(PointerGesture::Select {
            mode,
            anchor_span,
            dragged: dragged || scroll_lines != 0,
        });
        shown.past_edge = (scroll_lines != 0).then_some(input);
        drop(shown);
        self.extend_selection(input, true);
    }

    /// Selects from the start of the drag to the pointer in the shown screen.
    fn extend_selection(&self, input: PointerInput, moved: bool) {
        let Some(PointerGesture::Select {
            mode,
            anchor_span,
            dragged,
        }) = self.shown.borrow().gesture
        else {
            return;
        };
        let (snapshot, pos) = {
            let shown = self.shown.borrow();
            let (row, col) = cells::cell_at(
                &shown.snapshot,
                shown.cell,
                input.position.0 - input.bounds.x,
                input.position.1 - input.bounds.y,
            );
            (
                Arc::clone(&shown.snapshot),
                cells::position(&shown.snapshot, row, col),
            )
        };
        let head_span = match mode {
            SelectionMode::Char => (pos, pos),
            SelectionMode::Word => word_bounds(self.transport.as_ref(), pos),
            SelectionMode::Line => line_bounds(self.transport.as_ref(), &snapshot, pos),
        };
        let next_selection = extend_span(anchor_span, head_span);
        let now_dragged =
            dragged || (moved && (mode != SelectionMode::Char || pos != anchor_span.0));
        let mut shown = self.shown.borrow_mut();
        shown.gesture = Some(PointerGesture::Select {
            mode,
            anchor_span,
            dragged: now_dragged,
        });
        let selection = now_dragged.then_some(next_selection);
        if selection != shown.selection {
            shown.selection = selection;
            shown.redraw();
        }
    }

    fn pointer_up(&self, input: PointerInput) {
        self.shown.borrow_mut().past_edge = None;
        let gesture = self.shown.borrow_mut().gesture.take();
        match gesture {
            Some(PointerGesture::CmdClick { .. }) => {
                let target = self.shown.borrow_mut().pressed_link.take();
                match target {
                    Some(links::LinkTarget::BangCommand(cmd)) => {
                        self.type_shown(cmd);
                    }
                    Some(other) => self.open(&other),
                    None => {}
                }
                self.focus();
            }
            Some(PointerGesture::ClickOrSelect {
                col,
                row,
                button,
                modifiers,
                sgr_mouse,
                ..
            }) => {
                let mut bytes = input::encode_mouse(
                    input::MouseEventKind::Press,
                    button,
                    col,
                    row,
                    modifiers,
                    sgr_mouse,
                );
                bytes.extend_from_slice(&input::encode_mouse(
                    input::MouseEventKind::Release,
                    button,
                    col,
                    row,
                    modifiers,
                    sgr_mouse,
                ));
                let _ = self.transport.write_user(&bytes);
                self.focus();
            }
            Some(PointerGesture::MouseReport { button, .. }) => {
                let bytes = {
                    let shown = self.shown.borrow();
                    let snap = &shown.snapshot;
                    let (row, col) = cells::cell_at(
                        snap,
                        shown.cell,
                        input.position.0 - input.bounds.x,
                        input.position.1 - input.bounds.y,
                    );
                    input::encode_mouse(
                        input::MouseEventKind::Release,
                        button,
                        col,
                        row,
                        input.modifiers,
                        snap.sgr_mouse,
                    )
                };
                let _ = self.transport.write_user(&bytes);
                self.focus();
            }
            Some(PointerGesture::Select {
                mode,
                anchor_span,
                dragged,
            }) => {
                let (snapshot, pos) = {
                    let shown = self.shown.borrow();
                    let (row, col) = cells::cell_at(
                        &shown.snapshot,
                        shown.cell,
                        input.position.0 - input.bounds.x,
                        input.position.1 - input.bounds.y,
                    );
                    (
                        Arc::clone(&shown.snapshot),
                        cells::position(&shown.snapshot, row, col),
                    )
                };
                let head_span = match mode {
                    SelectionMode::Char => (pos, pos),
                    SelectionMode::Word => word_bounds(self.transport.as_ref(), pos),
                    SelectionMode::Line => line_bounds(self.transport.as_ref(), &snapshot, pos),
                };
                let selection = (dragged || mode != SelectionMode::Char || pos != anchor_span.0)
                    .then(|| extend_span(anchor_span, head_span));
                {
                    let mut shown = self.shown.borrow_mut();
                    if selection != shown.selection {
                        shown.selection = selection;
                        shown.redraw();
                    }
                }
                self.focus();
            }
            Some(PointerGesture::Over) | None => {}
        }
    }

    fn pointer_cancel(&self, input: PointerInput) {
        let gesture = self.shown.borrow_mut().gesture.take();
        if let Some(PointerGesture::MouseReport {
            button,
            last_cell: (col, row),
        }) = gesture
        {
            let sgr_mouse = self.shown.borrow().snapshot.sgr_mouse;
            let bytes = input::encode_mouse(
                input::MouseEventKind::Release,
                button,
                col,
                row,
                input.modifiers,
                sgr_mouse,
            );
            let _ = self.transport.write_user(&bytes);
        }
    }

    fn clear_selection(&self) {
        let mut shown = self.shown.borrow_mut();
        if shown.selection.take().is_some() {
            shown.redraw();
        }
    }

    fn select_points(&self, origin: (f32, f32), position: (f32, f32), bounds: surface::Rect) {
        let mut shown = self.shown.borrow_mut();
        let (r0, c0) = cells::cell_at(
            &shown.snapshot,
            shown.cell,
            origin.0 - bounds.x,
            origin.1 - bounds.y,
        );
        let (r1, c1) = cells::cell_at(
            &shown.snapshot,
            shown.cell,
            position.0 - bounds.x,
            position.1 - bounds.y,
        );
        let next = Some(Selection {
            anchor: cells::position(&shown.snapshot, r0, c0),
            head: cells::position(&shown.snapshot, r1, c1),
        });
        if shown.selection != next {
            shown.selection = next;
            shown.redraw();
        }
    }

    /// Handles trackpad/mouse wheel input: routes to PTY mouse wheel reporting,
    /// alternate-screen cursor scroll (`?1007h`), or local scrollback history.
    pub fn scroll_input(&self, input: ScrollInput) {
        if !self.transport.is_current() {
            // The program that wanted the wheel may have ended.
            self.shown.borrow_mut().wheel = 0.;
            return;
        }
        let (lines, snapshot, cell) = {
            let mut shown = self.shown.borrow_mut();
            shown.wheel -= input.delta.1;
            let lines = (shown.wheel / shown.cell.height.max(1.0)).trunc();
            shown.wheel -= lines * shown.cell.height.max(1.0);
            (lines as i32, Arc::clone(&shown.snapshot), shown.cell)
        };
        if lines == 0 {
            return;
        }
        if snapshot.mouse_mode != MouseMode::None && !input.modifiers.alt {
            let (row, col) = cells::cell_at(&snapshot, cell, input.position.0, input.position.1);
            let kind = if lines > 0 {
                input::MouseEventKind::WheelUp
            } else {
                input::MouseEventKind::WheelDown
            };
            let packet =
                input::encode_mouse(kind, 0, col, row, input.modifiers, snapshot.sgr_mouse);
            let count = lines.unsigned_abs().min(32) as usize;
            let mut bytes = Vec::with_capacity(packet.len() * count);
            for _ in 0..count {
                bytes.extend_from_slice(&packet);
            }
            let _ = self.transport.write_user(&bytes);
        } else if snapshot.alternate_screen && snapshot.alternate_scroll && !input.modifiers.alt {
            let bytes = input::encode_alternate_scroll(lines, snapshot.application_cursor);
            let _ = self.transport.write_wheel(&bytes);
        } else {
            self.moved.set(true);
            self.transport.scroll(lines);
            self.refresh();
        }
    }

    /// Moves through the history. `pixels` is positive towards the bottom.
    #[allow(dead_code)]
    pub fn wheel(&self, pixels: f32) {
        self.scroll_input(ScrollInput {
            position: (0., 0.),
            delta: (0., pixels),
            modifiers: Modifiers::default(),
        });
    }

    /// Handles trackpad pinch-to-zoom gestures on the terminal screen.
    pub fn magnify(&self, input: MagnifyInput) {
        let next_size = {
            let mut shown = self.shown.borrow_mut();
            match input.phase {
                GesturePhase::Started => {
                    shown.pinch_delta = input.delta;
                }
                GesturePhase::Moved => {
                    shown.pinch_delta += input.delta;
                }
                GesturePhase::Ended | GesturePhase::Cancelled => {
                    shown.pinch_delta = 0.0;
                    return;
                }
            }
            let steps = (shown.pinch_delta / PINCH_STEP).trunc();
            if steps == 0.0 {
                return;
            }
            shown.pinch_delta -= steps * PINCH_STEP;
            shown.font_size + steps as f32
        };
        self.set_font_size(next_size);
    }

    /// The terminal area: the grid, the input at the cursor over it, and on
    /// top the layer that takes the pointer.
    pub fn view(
        self: &Rc<Self>,
        command_actions: bool,
        on_terminal_focus: impl Fn() + 'static,
    ) -> V {
        let on_terminal_focus = Rc::new(on_terminal_focus);
        let shown = self.shown.borrow();
        if let Some(times) = self.transport.times() {
            times.built(shown.screens);
        }
        let fill = Insets::all(0.);
        let mut children = Vec::new();
        let composed = shown.composed();
        let grid = composed.as_ref().map(|composed| &composed.grid);
        if let Some(grid) = grid.or(shown.grid.as_ref()) {
            // The label is what a screen reader and a test read.
            let node = Node::new(Role::Group, grid.text())
                .id(&self.ids.grid)
                .cell_grid(grid.clone())
                .styled(Style::column().grow(1.));
            children.push(View::new(node));
        }
        if let Some(composed) = &composed {
            children.extend(composed.underlines(self.session_id, shown.cell));
        }
        children.push(self.input_view(&shown, composed.as_ref()));

        let pointer = Rc::clone(self);
        let drag_pointer = Rc::clone(self);
        let drag_clear = Rc::clone(&on_terminal_focus);
        let wheel = Rc::clone(self);
        let pinch = Rc::clone(self);
        let screen_keys = Rc::clone(self);
        let held_keys = Rc::clone(self);
        let screen = Node::new(Role::Group, "Terminal screen")
            .id(&self.ids.screen)
            // Only a focusable node takes a press from the input under it.
            .tab_index(0)
            .focus_color(Color(0, 0, 0, 0))
            .styled(Style::default().absolute(fill));
        children.push(
            View::new(screen)
                .cursor(if shown.link.cells.is_empty() {
                    CursorStyle::Text
                } else {
                    CursorStyle::Pointer
                })
                .on_modifiers_change(move |keys: PointerModifiers| {
                    let held = Live::held_at(keys.modifiers, keys.position, keys.bounds);
                    if !Live::holds_anew(&held_keys.shown.borrow(), held) {
                        return None;
                    }
                    let live = Rc::clone(&held_keys);
                    Some(action(move || live.shown.borrow_mut().hold(held)))
                })
                .translate_command_keys()
                .on_key(move |press: &KeyPress| {
                    if let Some(act) = screen_keys.key(press) {
                        let live = Rc::clone(&screen_keys);
                        return Some(action(move || {
                            live.focus();
                            act();
                        }));
                    }
                    if !press.modifiers.meta && !press.modifiers.control {
                        let text = match &press.key {
                            Key::Space => Some(" ".to_owned()),
                            Key::Character(c) if !c.is_empty() => Some(c.clone()),
                            _ => None,
                        };
                        if let Some(text) = text {
                            let live = Rc::clone(&screen_keys);
                            return Some(action(move || {
                                live.focus();
                                live.text(&text);
                            }));
                        }
                    }
                    None
                })
                .on_pointer_input(move |input: PointerInput| {
                    if !pointer.accepts_pointer_input(input) {
                        return None;
                    }
                    let live = Rc::clone(&pointer);
                    let clear = Rc::clone(&on_terminal_focus);
                    // The press ends the composition before the action runs.
                    let on_composed = pointer.command_press_on_composed(input);
                    Some(action(move || {
                        if input.phase == PointerPhase::Down {
                            clear();
                        }
                        if on_composed {
                            live.focus();
                        } else {
                            live.pointer_input(input);
                        }
                    }))
                })
                .on_point_drag_with_bounds(self.drag.clone(), move |drag, bounds| {
                    let live = Rc::clone(&drag_pointer);
                    let clear = Rc::clone(&drag_clear);
                    Some(action(move || {
                        clear();
                        match drag {
                            PointDrag::Tap { .. } => {
                                live.clear_selection();
                                live.focus();
                            }
                            PointDrag::Move { origin, position }
                            | PointDrag::End { origin, position } => {
                                live.select_points(origin, position, bounds);
                                if matches!(drag, PointDrag::End { .. }) {
                                    live.focus();
                                }
                            }
                            _ => {}
                        }
                    }))
                })
                .on_scroll_input(move |wheeled: ScrollInput| {
                    let live = Rc::clone(&wheel);
                    Some(action(move || live.scroll_input(wheeled)))
                })
                .on_magnify(move |magnify: MagnifyInput| {
                    let live = Rc::clone(&pinch);
                    Some(action(move || live.magnify(magnify)))
                }),
        );
        if command_actions {
            for (idx, row) in overlay_rows(&shown, composed.as_ref())
                .into_iter()
                .enumerate()
            {
                if let Some(row) = row {
                    let block = &shown.bang_blocks[idx];
                    children.push(self.bang_overlay_view(idx, block, row, &shown));
                }
            }
        }
        let failed = self
            .open_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shown
            .clone();
        if let Some((what, is_file)) = failed {
            let width = f32::from(shown.snapshot.size.columns) * shown.cell.width;
            let room = (width - OPEN_FAILED_TAKEN) / OPEN_FAILED_CHARACTER;
            // A cast saturates, so a narrow terminal still shows a few.
            children.push(self.open_failed_view(what, is_file, (room as usize).max(24)));
        }
        let told = shown.link.told.as_ref();
        children.extend(told.map(|told| self.told_view(told)));
        let mut last = self.told.borrow_mut();
        if last.as_ref().map(|(to, _)| to) != told.map(|told| &told.to) {
            *last = told.map(|told| (told.to.clone(), Instant::now()));
        }
        drop(last);
        let area = View::new(
            Node::new(Role::Group, "Terminal area").styled(Style::column().grow(1.).clip(true)),
        )
        .children(children);
        View::new(
            Node::new(Role::Group, "Terminal")
                .id(&self.ids.area)
                .styled(
                    Style::column()
                        .grow(1.)
                        .padding(16.)
                        .radius(16.)
                        .clip(true)
                        .background(look::TERMINAL_BACKGROUND),
                ),
        )
        .children([area])
    }

    /// Whether a ⌘ press is on text that is being composed.
    fn command_press_on_composed(&self, input: PointerInput) -> bool {
        if input.phase != PointerPhase::Down
            || input.button != Some(PointerButton::Primary)
            || !input.modifiers.meta
        {
            return false;
        }
        let shown = self.shown.borrow();
        shown.is_composed_on(shown.cell_under((
            input.position.0 - input.bounds.x,
            input.position.1 - input.bounds.y,
        )))
    }

    /// The input method writes where the cursor is. Its value is always
    /// empty: committed text goes to the program at once.
    fn input_view(self: &Rc<Self>, shown: &Shown, composed: Option<&Composed>) -> V {
        let (column, row) = shown.snapshot.cursor_cell.unwrap_or_default();
        let columns = shown.snapshot.size.columns.saturating_sub(column).max(1);
        let cell = shown.cell;
        let style = Style::default()
            .absolute(Insets {
                left: Length::Px(f32::from(column) * cell.width),
                top: Length::Px(f32::from(row) * cell.height),
                right: Length::Auto,
                bottom: Length::Auto,
            })
            .width(Length::Px(f32::from(columns) * cell.width))
            .height(Length::Px(cell.height))
            .font_family(FontFamily::Named(look::FONT_FAMILY.to_owned()))
            .font_size(shown.font_size)
            .foreground(look::TERMINAL_FOREGROUND);
        let style = match composed {
            Some(composed) => composed.field(style, cell),
            None => style,
        };
        let keys = Rc::clone(self);
        let text = Rc::clone(self);
        let composing = Rc::clone(self);
        View::new(
            crate::look::focusable(Role::TextInput, "Terminal input", style)
                .id(&self.ids.input)
                .text("")
                // The cursor of the program shows where the keys go.
                .focus_color(Color(0, 0, 0, 0))
                .text_input_caret_color(Color(0, 0, 0, 0)),
        )
        // The editor owns clipboard chords. Handle the layout key here,
        // where copy can read the grid and paste can use the PTY protocol.
        .translate_command_keys()
        .on_key(move |press| {
            keys.start_field.set(false);
            keys.key(press)
        })
        .on_input(move |typed| {
            let live = Rc::clone(&text);
            live.start_field.set(false);
            action(move || live.text(&typed))
        })
        .on_composition(move |composition| {
            let live = Rc::clone(&composing);
            action(move || {
                let mut shown = live.shown.borrow_mut();
                shown.composition.clone_from(&composition);
                shown.look_again();
            })
        })
    }

    /// The bar over the bottom of the terminal that says a link could not be
    /// opened. A click on it leaves the keyboard with the terminal.
    fn open_failed_view(self: &Rc<Self>, what: String, is_file: bool, room: usize) -> V {
        let session = self.session_id;
        let (title, copy) = if is_file {
            ("Could not open the file", "Copy path")
        } else {
            ("Could not open the link", "Copy address")
        };
        // The terminal's font is inherited here; the bar is part of the window.
        let style =
            |size: f32, color: Color| crate::view::type_style(size, color, look::UI_FONT_FAMILY);
        let line = |id: &str, text: &str, style: Style| {
            View::new(
                Node::new(Role::Text, text)
                    .id(format!("link-failed-{id}-{session}"))
                    .text(text)
                    .styled(style),
            )
        };
        let button = |name: &str, id: String, pad: f32, act: Action| {
            View::new(
                crate::look::focusable(
                    Role::Button,
                    name,
                    Style::row()
                        .height(Length::Px(32.))
                        .padding_edges(Edges::new(pad, 0., pad, 0.))
                        .radius(8.)
                        .align(Align::Center)
                        .foreground(look::PRIMARY)
                        .state_layer(look::PRIMARY),
                )
                .id(id),
            )
            .cursor(CursorStyle::Pointer)
            .on_press(act)
        };

        let live = Rc::clone(self);
        let text = what.clone();
        let copy_button = button(
            copy,
            format!("link-failed-copy-{session}"),
            10.,
            action(move || {
                live.copy_text(&text);
                live.focus();
            }),
        )
        .children([line(
            "copy-label",
            copy,
            style(12., look::PRIMARY).font_weight(500),
        )]);
        let live = Rc::clone(self);
        let dismiss = button(
            "Dismiss",
            format!("link-failed-dismiss-{session}"),
            8.,
            action(move || {
                live.open_failure
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .shown = None;
                live.focus();
            }),
        )
        .children([crate::view::symbol(
            &format!("link-failed-close-symbol-{session}"),
            MaterialSymbol::Close,
            look::ON_SURFACE_VARIANT,
        )]);

        // Takes only the room the buttons leave: a long address is cut off.
        let words = View::new(
            Node::new(Role::Group, "").styled(
                Style::column()
                    .width(Length::Px(0.))
                    .grow(1.)
                    .clip(true)
                    .gap(2.),
            ),
        )
        .children([
            line(
                "title",
                title,
                style(13., look::ON_SURFACE).font_weight(500),
            ),
            line(
                "detail",
                &shorten(&what, room),
                style(12., look::ON_SURFACE_VARIANT),
            ),
        ]);
        View::new(
            Node::new(Role::Status, format!("{title}: {what}"))
                .id(format!("link-failed-{session}"))
                .styled(
                    Style::row()
                        .absolute(Insets {
                            top: Length::Auto,
                            right: Length::Px(12.),
                            left: Length::Px(12.),
                            bottom: Length::Px(12.),
                        })
                        .background(look::SURFACE_HIGH)
                        .radius(12.)
                        .padding_edges(Edges::new(14., 8., 8., 8.))
                        .gap(12.)
                        .align(Align::Center),
                ),
        )
        .children([
            crate::view::symbol(
                &format!("link-failed-symbol-{session}"),
                MaterialSymbol::Error,
                look::ERROR,
            ),
            words,
            copy_button,
            dismiss,
        ])
    }

    /// Floating Run, interactive terminal and Copy actions anchored to the right edge
    /// of a visible `! <cmd>` block, painted above `terminal-screen` so plain
    /// single clicks activate the buttons cleanly.
    fn bang_overlay_view(
        self: &Rc<Self>,
        idx: usize,
        block: &links::VisibleBangBlock,
        row: Option<u16>,
        shown: &Shown,
    ) -> V {
        const BUTTON: f32 = 24.;
        const GAP: f32 = 4.;
        const PAD: f32 = 2.;
        let actions = shown.bang_actions[idx].get_or_init(|| CommandActions::new(self, idx, block));
        let cell_height = shown.cell.height;
        let session = self.session_id;
        let block_rows = f32::from(block.end_row.saturating_sub(block.start_row) + 1);
        // Leave a pixel between adjacent commands even at the smallest zoom.
        // Keep the targets wide without borrowing height from another row.
        let block_height = block_rows * cell_height;
        // Beside the command they stay inside their one row.
        let room = if row.is_some() {
            cell_height
        } else {
            block_height
        };
        let height = (room - 1.).clamp(1., 24.);
        // The buttons sit on the command, or on the free row beside it.
        let offset = match row {
            None => ((block_height - height) * 0.5).floor(),
            Some(row) => {
                (f32::from(row) - f32::from(block.start_row)) * cell_height
                    + ((cell_height - height) * 0.5).floor()
            }
        };
        let top = f32::from(block.start_row) * cell_height + offset;
        let button_style = |color: Color| {
            Style::row()
                .width(Length::Px(BUTTON))
                .height(Length::Px(height))
                .radius(5.)
                .align(Align::Center)
                .justify(Align::Center)
                .foreground(color)
                .state_layer(color)
        };

        // Tint the same physical rows as the extracted command, clipped to
        // the terminal area. Hover belongs to the button alone. A dragged
        // press must not leave a second row lit when the pointer moves away.
        let highlight = |inset: f32| {
            View::new(
                Node::new(Role::Group, "")
                    .state_layer_from_parent()
                    .mouse_hover_only()
                    .state_layer_alphas(18, 0, 0)
                    .styled(
                        Style::row()
                            .absolute(Insets {
                                top: Length::Px(-offset),
                                right: Length::Px(inset + BUTTON + PAD + GAP),
                                left: Length::Auto,
                                bottom: Length::Auto,
                            })
                            .width(Length::Px(
                                shown.cell.width * f32::from(shown.snapshot.size.columns),
                            ))
                            .height(Length::Px(block_height))
                            .state_layer(look::PRIMARY),
                    ),
            )
        };

        let run_id = format!("bang-run-{session}-{idx}");
        let run_icon = crate::view::symbol(
            &format!("bang-run-symbol-{session}-{idx}"),
            MaterialSymbol::PlayArrow,
            look::PRIMARY,
        );
        let run_button = View::new(
            crate::look::focusable(Role::Button, "Run command", button_style(look::PRIMARY))
                .id(&run_id)
                .state_layer_alphas(52, 0, 76),
        )
        .children([highlight(0.), run_icon])
        .cursor(CursorStyle::Pointer)
        .focus_on_pointer_release()
        .suppress_repeated_activation()
        .on_accessible_press(actions.run.clone());

        let tty_button = View::new(
            crate::look::focusable(
                Role::Button,
                "Run in interactive terminal",
                button_style(look::PRIMARY),
            )
            .id(format!("bang-tty-{session}-{idx}"))
            .state_layer_alphas(52, 0, 76),
        )
        .children([
            highlight(BUTTON + GAP),
            crate::view::symbol(
                &format!("bang-tty-symbol-{session}-{idx}"),
                MaterialSymbol::Terminal,
                look::PRIMARY,
            ),
        ])
        .cursor(CursorStyle::Pointer)
        .focus_on_pointer_release()
        .suppress_repeated_activation()
        .on_accessible_press(actions.tty.clone());

        let copy_id = format!("bang-copy-{session}-{idx}");
        let copy_icon_id = format!("bang-copy-symbol-{session}-{idx}");
        let copy_icon = if height < 15. {
            // The smallest Material copy glyph is 16 dp. Draw its two
            // overlapping sheets at the available size when zoomed out.
            compact_copy_icon(&copy_icon_id, height - 1.)
        } else {
            crate::view::symbol(
                &copy_icon_id,
                MaterialSymbol::ContentCopy,
                look::ON_SURFACE_VARIANT,
            )
        };
        let copy_button = View::new(
            crate::look::focusable(
                Role::Button,
                "Copy command",
                button_style(look::ON_SURFACE_VARIANT),
            )
            .id(&copy_id)
            .state_layer_alphas(52, 0, 76),
        )
        .children([highlight(2. * (BUTTON + GAP)), copy_icon])
        .cursor(CursorStyle::Pointer)
        .focus_on_pointer_release()
        .on_accessible_press(actions.copy.clone());

        View::new(
            Node::new(Role::Group, "Command actions")
                .id(format!("bang-overlay-{session}-{idx}"))
                .styled(
                    Style::row()
                        .absolute(Insets {
                            top: Length::Px(top),
                            right: Length::Px(8.),
                            left: Length::Auto,
                            bottom: Length::Auto,
                        })
                        .background(look::SURFACE_HIGH)
                        .height(Length::Px(height))
                        .radius(6.)
                        .gap(GAP)
                        .padding_edges(Edges::new(PAD, 0., PAD, 0.))
                        .align(Align::Center),
                ),
        )
        .children(if block.runnable {
            vec![run_button, tty_button, copy_button]
        } else {
            vec![copy_button]
        })
    }
}

/// The width of the buttons and their margin at the right edge, in pixels.
const OVERLAY_REACH: f32 = 92.;

/// Where the buttons of each block go so that they cover no text: `Some(None)`
/// on the block, `Some(Some(row))` on a free row beside it, `None` nowhere.
fn overlay_rows(shown: &Shown, composed: Option<&Composed>) -> Vec<Option<Option<u16>>> {
    let size = shown.snapshot.size;
    let reach = (OVERLAY_REACH / shown.cell.width).ceil() as u16;
    let first = usize::from(size.columns.saturating_sub(reach));
    let free = |row: u16| {
        let columns = first as u32..size.columns.into();
        shown.snapshot.row(row)[first..]
            .iter()
            .all(|cell| matches!(cell.character, ' ' | '\0'))
            // Text that is being composed is not covered either.
            && !composed.is_some_and(|composed| composed.covers(row.into(), columns))
    };
    let mut taken = Vec::new();
    shown
        .bang_blocks
        .iter()
        .map(|block| {
            // The rows under the buttons when they are centered on the block.
            let rows = block.end_row - block.start_row + 1;
            let height = (f32::from(rows) * shown.cell.height - 1.).clamp(1., 24.);
            let inset = (f32::from(rows) * shown.cell.height - height) * 0.5;
            let from = block.start_row + (inset / shown.cell.height) as u16;
            let to = block.end_row - (inset / shown.cell.height) as u16;
            if (from..=to).all(free) {
                return Some(None);
            }
            let below = Some(block.end_row + 1).filter(|&row| row < size.rows);
            let row = [below, block.start_row.checked_sub(1)]
                .into_iter()
                .flatten()
                .find(|&row| !taken.contains(&row) && free(row))?;
            taken.push(row);
            Some(Some(row))
        })
        .collect()
}

fn compact_copy_icon(id: &str, size: f32) -> V {
    let sheet = |x, y| {
        View::new(
            Node::new(Role::Group, "").styled(
                Style::row()
                    .absolute(Insets {
                        left: Length::Px(x),
                        top: Length::Px(y),
                        right: Length::Auto,
                        bottom: Length::Auto,
                    })
                    .width(Length::Px(size - 3.))
                    .height(Length::Px(size - 2.))
                    .radius(1.)
                    .background(look::SURFACE_HIGH)
                    .border(1., look::ON_SURFACE_VARIANT),
            ),
        )
    };
    View::new(
        Node::new(Role::Group, "").id(id).styled(
            Style::row()
                .width(Length::Px(size - 1.))
                .height(Length::Px(size)),
        ),
    )
    .children([sheet(0., 2.), sheet(2., 0.)])
}

fn encode_pointer_button(button: Option<PointerButton>) -> Option<u8> {
    match button {
        Some(PointerButton::Primary) => Some(0),
        Some(PointerButton::Middle) => Some(1),
        Some(PointerButton::Secondary) => Some(2),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Word,
    Space,
    Punct,
}

fn char_class(ch: char) -> CharClass {
    if ch.is_whitespace() {
        CharClass::Space
    } else if ch.is_alphanumeric() || ch == '_' {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

/// Inclusive cell bounds of the word (or contiguous space/punctuation run)
/// containing `pos` on its logical line.
fn word_bounds(transport: &dyn SessionTransport, pos: Position) -> (Position, Position) {
    let Some(logical) = transport.logical_line(pos.line) else {
        return (pos, pos);
    };
    let Some(idx) = logical
        .cells
        .iter()
        .position(|&(start, end)| start <= pos && pos <= end)
    else {
        return (pos, pos);
    };
    let classes: Vec<CharClass> = logical.text.chars().map(char_class).collect();
    if idx >= classes.len() {
        return (pos, pos);
    }
    let target = classes[idx];
    let mut start_idx = idx;
    while start_idx > 0 && classes[start_idx - 1] == target {
        start_idx -= 1;
    }
    let mut end_idx = idx;
    while end_idx + 1 < classes.len() && classes[end_idx + 1] == target {
        end_idx += 1;
    }
    (logical.cells[start_idx].0, logical.cells[end_idx].1)
}

/// Inclusive cell bounds of the entire logical line (across wrapped rows)
/// containing `pos`.
fn line_bounds(
    transport: &dyn SessionTransport,
    snapshot: &Snapshot,
    pos: Position,
) -> (Position, Position) {
    let last_col = snapshot.size.columns.saturating_sub(1);
    if let Some(logical) = transport.logical_line(pos.line) {
        (
            Position {
                line: logical.start_line,
                column: 0,
            },
            Position {
                line: logical.end_line,
                column: last_col,
            },
        )
    } else {
        (
            Position {
                line: pos.line,
                column: 0,
            },
            Position {
                line: pos.line,
                column: last_col,
            },
        )
    }
}

/// Extends an anchor span symmetrically toward a head span so dragging forward
/// or backward keeps the entire anchor word/line selected.
fn extend_span(anchor: (Position, Position), head: (Position, Position)) -> Selection {
    if head.0 < anchor.0 {
        Selection {
            anchor: anchor.1,
            head: head.0,
        }
    } else if head.1 > anchor.1 {
        Selection {
            anchor: anchor.0,
            head: head.1,
        }
    } else {
        Selection {
            anchor: anchor.0,
            head: anchor.1,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::home::Alone;
    use surface::Rect;

    fn raw_pointer(
        phase: PointerPhase,
        button: Option<PointerButton>,
        position: (f32, f32),
        bounds: Rect,
        modifiers: Modifiers,
        click_count: u8,
    ) -> PointerInput {
        PointerInput {
            phase,
            button,
            position,
            bounds,
            modifiers,
            click_count,
        }
    }

    fn start_live(script: &str, cols: u16, rows: u16) -> (Rc<Live>, mpsc::Receiver<SessionId>) {
        let mut opts = SpawnOptions::new("/bin/sh", "/")
            .args(["-c", script])
            .env("PATH", "/usr/bin:/bin")
            .size(cols, rows);
        opts.alone();
        let (tx, rx) = mpsc::channel();
        let live = Live::start(0, opts, Clipboard::memory(), move |id| {
            let _ = tx.send(id);
        })
        .expect("start live");
        (live, rx)
    }

    fn wait_text(live: &Live, rx: &mpsc::Receiver<SessionId>, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            live.refresh();
            let text = live.shown.borrow().snapshot.text();
            if text.contains(needle) {
                return text;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                rx.recv_timeout(left).is_ok(),
                "timed out waiting for {needle:?}; screen:\n{text}"
            );
        }
    }

    #[test]
    fn a_long_line_is_shortened_in_the_middle() {
        assert_eq!(
            shorten("https://example.com/a", 40),
            "https://example.com/a"
        );
        let long = "https://example.com/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/end";
        let short = shorten(long, 40);
        assert_eq!(short.chars().count(), 40);
        assert!(short.starts_with("https://example.com/"), "{short}");
        assert!(short.contains('…') && short.ends_with("/end"), "{short}");
        // Characters, not bytes, are counted.
        assert_eq!(shorten(&"路".repeat(50), 20).chars().count(), 20);
    }

    /// Nothing else draws the window of a quiet tab, so the failure must
    /// ask for it itself.
    #[test]
    fn a_link_that_cannot_be_opened_wakes_the_window() {
        let (live, _wakes) = start_live("exec sleep 30", 40, 8);
        let (wake, woken) = mpsc::channel();
        live.set_waker(move || {
            let _ = wake.send(());
        });
        live.open_with(
            Path::new("/usr/bin/false"),
            &links::LinkTarget::Url("https://example.com/".to_owned()),
        );
        woken.recv_timeout(Duration::from_secs(30)).expect("a wake");
        let shown = live.open_failure.lock().unwrap().shown.clone();
        assert_eq!(shown, Some(("https://example.com/".to_owned(), false)));
    }

    /// The link is the one on the screen as it is drawn, also when the
    /// program has written another one since.
    #[test]
    fn a_click_reads_the_link_that_is_shown() {
        let link = |uri: &str| format!("\\033]8;;{uri}\\033\\\\{uri}\\033]8;;\\033\\\\");
        let script = format!(
            "printf '{}'; read x; printf '\\033[H{}'; exec sleep 30",
            link("https://a.com/old"),
            link("https://a.com/new")
        );
        let (live, wakes) = start_live(&script, 40, 8);
        wait_text(&live, &wakes, "a.com/old");
        live.transport.write_user(b"\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !live.transport.snapshot().text().contains("a.com/new") {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        live.pointer_input(PointerInput {
            phase: PointerPhase::Down,
            button: Some(PointerButton::Primary),
            position: (look::FONT_SIZE * 0.6 * 1.5, 1.),
            bounds: surface::Rect::default(),
            modifiers: Modifiers {
                meta: true,
                ..Modifiers::default()
            },
            click_count: 1,
        });
        assert_eq!(
            live.shown.borrow().pressed_link,
            Some(links::LinkTarget::Url("https://a.com/old".to_owned()))
        );
    }

    const FIELD: Rect = Rect {
        x: 0.,
        y: 0.,
        width: 1000.,
        height: 500.,
    };

    /// The pointer over the second cell of the first row, with ⌘ down.
    fn on_link(live: &Live, phase: PointerPhase) {
        let pressed = phase == PointerPhase::Down;
        let command = Modifiers {
            meta: true,
            ..Modifiers::default()
        };
        live.pointer_input(raw_pointer(
            phase,
            pressed.then_some(PointerButton::Primary),
            (look::FONT_SIZE * 0.6 * 1.5, 1.),
            FIELD,
            command,
            u8::from(pressed),
        ));
    }

    /// Presses on the link. Returns whether the press was taken as one on a
    /// link, and what the release would open. It is not released.
    fn press_link(live: &Live) -> (bool, Option<links::LinkTarget>) {
        live.shown.borrow_mut().pressed_link = None;
        on_link(live, PointerPhase::Down);
        let shown = live.shown.borrow();
        let taken = matches!(shown.gesture, Some(PointerGesture::CmdClick { .. }));
        let opens = shown.pressed_link.clone();
        drop(shown);
        on_link(live, PointerPhase::Cancel);
        (taken, opens)
    }

    /// The box of the last view is there since `ago`.
    fn up_since(live: &Live, ago: Duration) {
        let mut told = live.told.borrow_mut();
        told.as_mut().expect("a box in the last view").1 = Instant::now() - ago;
    }

    fn osc_line(uri: &str) -> String {
        format!("printf '\\033[H\\033]8;;{uri}\\033\\\\the page\\033]8;;\\033\\\\'; ")
    }

    const LONG: Duration = Duration::from_secs(1);

    /// The central rule: a press opens the string of the last view, never one
    /// that only the newest frame has.
    #[test]
    fn a_press_opens_only_a_destination_that_the_last_view_had() {
        let (a, b) = ("https://a.example/a", "https://a.example/b");
        let opens = |uri: &str| Some(links::LinkTarget::Url(uri.to_owned()));
        let script = format!(
            "stty -echo; {}echo; echo ONE; read x; {}printf '\\033[5;1HTWO'; exec sleep 30",
            osc_line(a),
            osc_line(b)
        );
        let (live, wakes) = start_live(&script, 60, 12);
        wait_text(&live, &wakes, "ONE");
        on_link(&live, PointerPhase::Move);
        assert_eq!(press_link(&live), (true, None), "no view had a box yet");
        let _ = live.view(false, || {});
        up_since(&live, LONG);
        assert_eq!(press_link(&live), (true, opens(a)));

        live.transport.write_user(b"\n").unwrap();
        wait_text(&live, &wakes, "TWO");
        let told = live.shown.borrow().link.told.clone();
        assert_eq!(told.expect("the new link").to.shown(), b);
        assert_eq!(press_link(&live), (true, None), "the view still says a");
        let _ = live.view(false, || {});
        up_since(&live, LONG);
        assert_eq!(press_link(&live), (true, opens(b)));
    }

    /// A program can change the link right before the button goes down.
    #[test]
    fn a_press_opens_nothing_until_the_box_was_there_long_enough_to_be_read() {
        let uri = "https://a.example/a";
        let (live, wakes) = start_live(&format!("{}echo; echo ONE; read x", osc_line(uri)), 60, 12);
        wait_text(&live, &wakes, "ONE");
        on_link(&live, PointerPhase::Move);
        let _ = live.view(false, || {});
        up_since(&live, Duration::ZERO);
        assert_eq!(press_link(&live), (true, None));
        // The same box in more views does not start again.
        up_since(&live, LONG);
        let _ = live.view(false, || {});
        let url = links::LinkTarget::Url(uri.to_owned());
        assert_eq!(press_link(&live), (true, Some(url)));
        // It went away in between.
        live.forget_held();
        let _ = live.view(false, || {});
        assert!(live.told.borrow().is_none());
        on_link(&live, PointerPhase::Move);
        let _ = live.view(false, || {});
        assert_eq!(press_link(&live), (true, None));
    }

    /// The thread of the window asks the disk only for a file whose box was
    /// read: a server that is gone can hold it for minutes.
    #[test]
    fn a_press_on_a_file_that_was_not_shown_does_not_ask_the_disk() {
        use std::sync::atomic::AtomicUsize;
        let line = osc_line("file:///some/file");
        let (live, wakes) = start_live(&format!("{line}echo; echo ONE; read x"), 60, 12);
        wait_text(&live, &wakes, "ONE");
        let asked = Arc::new(AtomicUsize::new(0));
        let here = std::thread::current().id();
        let count = Arc::clone(&asked);
        live.shown.borrow_mut().look.files = FileCheck::asking(move |_| {
            if std::thread::current().id() == here {
                count.fetch_add(1, Ordering::SeqCst);
            }
            true
        });
        press_link(&live);
        assert_eq!(asked.load(Ordering::SeqCst), 0, "no box");
        let deadline = Instant::now() + Duration::from_secs(30);
        while live.shown.borrow().link.told.is_none() {
            assert!(Instant::now() < deadline);
            on_link(&live, PointerPhase::Move);
            live.shown.borrow_mut().look_again();
            std::thread::sleep(Duration::from_millis(5));
        }
        press_link(&live);
        assert_eq!(asked.load(Ordering::SeqCst), 0, "no view with the box");
        let _ = live.view(false, || {});
        up_since(&live, Duration::ZERO);
        press_link(&live);
        assert_eq!(asked.load(Ordering::SeqCst), 0, "not long enough");
        up_since(&live, LONG);
        assert!(press_link(&live).1.is_some());
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    /// What is refused is no link: the press goes on as on any text.
    #[test]
    fn a_press_on_a_link_that_is_refused_is_not_taken() {
        // Twelve rows have room for this one under the first row, and not when
        // the link is in the middle.
        let long = format!("https://a.example/{}", "x".repeat(400));
        let middle = "printf '\\033[6;1H'; ";
        let (live, wakes) = start_live(
            &format!(
                "{middle}{}echo; echo ONE; read x",
                osc_line(&long).replace("\\033[H", "")
            ),
            60,
            12,
        );
        wait_text(&live, &wakes, "ONE");
        let to = links::destination(&long).expect("an address");
        let shown = live.shown.borrow();
        let run = |row| {
            [links::LinkCells {
                row,
                start: 0,
                end: 7,
            }]
        };
        assert!(shown.place_of(&to, &run(0)).is_some());
        assert!(shown.place_of(&to, &run(5)).is_none());
        let down = 5.5 * shown.cell.height;
        drop(shown);
        let command = Modifiers {
            meta: true,
            ..Modifiers::default()
        };
        let button = Some(PointerButton::Primary);
        live.pointer_input(raw_pointer(
            PointerPhase::Down,
            button,
            (4., down),
            FIELD,
            command,
            1,
        ));
        let gesture = live.shown.borrow().gesture;
        assert!(
            !matches!(gesture, Some(PointerGesture::CmdClick { .. })),
            "{gesture:?}"
        );

        let long = format!("https://a.example/{}", "x".repeat(1500));
        for uri in ["file:///no/such/file", "ftp://a.example/", long.as_str()] {
            let script = format!("{}echo; echo ONE; read x", osc_line(uri));
            let (live, wakes) = start_live(&script, 60, 12);
            wait_text(&live, &wakes, "ONE");
            on_link(&live, PointerPhase::Move);
            assert_eq!(press_link(&live), (false, None), "{uri:.40}");
        }
    }

    /// Measured with the fonts of the window. A width is laid out in whole
    /// pixels, and a line that is one too narrow is painted as two.
    #[test]
    fn every_line_of_the_box_is_drawn_as_one_line_inside_it() {
        use surface::{FontFamily, TextMeasurer as _};
        let mut fonts = surface_wgpu::TextSystem::default();
        for font in crate::fonts() {
            fonts.add_font(font);
        }
        // Emoji and symbols of a path come from the fonts of the Mac.
        for path in look::system_fallback_font_paths() {
            fonts.add_font_file(&path).expect("a font of the Mac");
        }
        let long = format!("https://a.example/{}", "sign-up/".repeat(20));
        let mut uris: Vec<String> = (18..160).map(|end| long[..end].to_owned()).collect();
        for letter in [
            "中", "é", "e\u{301}", "😀", "⏺", "→", "⎿", "∑", "①", "ｱ", "Ж", "한",
        ] {
            let repeated = |count| format!("file:///a/{}", letter.repeat(count));
            uris.extend([1, 5, 20, 33, 60].map(repeated));
        }
        let mono = |size: f32, height: f32| {
            Style::default()
                .font_family(FontFamily::Named(look::FONT_FAMILY.to_owned()))
                .font_size(size)
                .line_height(height)
                .text_style()
        };
        let text = mono(link_box::FONT_SIZE, link_box::LINE_HEIGHT);
        let (live, _wakes) = start_live("exec sleep 30", 40, 8);
        let mut wrong = Vec::new();
        for size in [9., 10., 11., 12., 13.] {
            let cell = CellMetrics {
                height: cells::line_height(size),
                ..fonts.cell_metrics(&mono(size, cells::line_height(size)))
            };
            for uri in &uris {
                let to = links::destination(uri).expect("a destination");
                let place = link_box::place(to.shown(), cell, (90, 30), (0, 0)).expect("room");
                let told = Told { to, place };
                let (seen, view_live) = (told.clone(), Rc::clone(&live));
                let app = weave_desktop::WeaveApp::new(
                    || {},
                    move |_| {
                        move || {
                            let root = Node::new(Role::Window, "test").id("window");
                            View::new(root.styled(Style::column()))
                                .children([view_live.told_view(&seen)])
                        }
                    },
                );
                let mut window = surface_app::Runtime::new(app).expect("a window");
                window
                    .render_extended(1000., 800., &mut fonts)
                    .expect("a frame");
                let bounds = |id: &str| {
                    let node = window.dom().by_id(id).expect("a node");
                    window.computed().expect("a layout").nodes[node.index()].bounds
                };
                let of_box = bounds("link-destination-0");
                for (index, line) in told.place.lines.iter().enumerate() {
                    let of_line = bounds(&format!("link-destination-0-{index}"));
                    let (width, height) = fonts.measure_text(line, &text, Some(of_line.width));
                    let ends = (of_line.x + width, of_line.y + height);
                    let inside =
                        ends.0 <= of_box.x + of_box.width && ends.1 <= of_box.y + of_box.height;
                    if height > link_box::LINE_HEIGHT || !inside {
                        wrong.push((size, line.clone(), of_line.width, width, height));
                    }
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "{} lines: {:?}",
            wrong.len(),
            &wrong[..wrong.len().min(5)]
        );
    }

    #[test]
    fn sgr_mouse_click_drag_wheel_and_option_bypass_in_pty() {
        let script = "stty -echo -icanon; printf '\\033[?1002h\\033[?1006hREADY\\n'; exec cat -v";
        let (live, rx) = start_live(script, 160, 12);
        wait_text(&live, &rx, "READY");

        // Configure predictable 10x20 cell metrics and screen bounds.
        let bounds = Rect {
            x: 100.0,
            y: 50.0,
            width: 1600.0,
            height: 240.0,
        };
        live.shown.borrow_mut().cell = CellMetrics {
            width: 10.0,
            height: 20.0,
        };
        let none = Modifiers::default();

        // Immediate 0px-slop Primary Down at cell (col=2, row=1) -> SGR Press arrives before Up!
        live.pointer_input(raw_pointer(
            PointerPhase::Down,
            Some(PointerButton::Primary),
            (125.0, 75.0),
            bounds,
            none,
            1,
        ));
        wait_text(&live, &rx, "^[[<0;3;2M");
        live.pointer_input(raw_pointer(
            PointerPhase::Up,
            Some(PointerButton::Primary),
            (125.0, 75.0),
            bounds,
            none,
            0,
        ));
        wait_text(&live, &rx, "^[[<0;3;2M^[[<0;3;2m");

        // Middle (button 1) and Secondary (button 2) clicks report their exact SGR button codes.
        live.pointer_input(raw_pointer(
            PointerPhase::Down,
            Some(PointerButton::Middle),
            (115.0, 55.0),
            bounds,
            none,
            1,
        ));
        live.pointer_input(raw_pointer(
            PointerPhase::Up,
            Some(PointerButton::Middle),
            (115.0, 55.0),
            bounds,
            none,
            0,
        ));
        wait_text(&live, &rx, "^[[<1;2;1M^[[<1;2;1m");

        let ctrl = Modifiers {
            control: true,
            ..none
        };
        live.pointer_input(raw_pointer(
            PointerPhase::Down,
            Some(PointerButton::Secondary),
            (135.0, 55.0),
            bounds,
            ctrl,
            1,
        ));
        live.pointer_input(raw_pointer(
            PointerPhase::Up,
            Some(PointerButton::Secondary),
            (135.0, 55.0),
            bounds,
            ctrl,
            0,
        ));
        // Secondary (2) | Control (16) = 18.
        wait_text(&live, &rx, "^[[<18;4;1M^[[<18;4;1m");

        // Drag from cell (0, 0) -> (4, 1) -> Press (1,1), Drag (5,2), Release (5,2).
        live.pointer_input(raw_pointer(
            PointerPhase::Down,
            Some(PointerButton::Primary),
            (105.0, 55.0),
            bounds,
            none,
            1,
        ));
        live.pointer_input(raw_pointer(
            PointerPhase::Move,
            Some(PointerButton::Primary),
            (145.0, 75.0),
            bounds,
            none,
            0,
        ));
        live.pointer_input(raw_pointer(
            PointerPhase::Up,
            Some(PointerButton::Primary),
            (145.0, 75.0),
            bounds,
            none,
            0,
        ));
        wait_text(&live, &rx, "^[[<0;1;1M^[[<32;5;2M^[[<0;5;2m");

        // Wheel up at node-local (25, 45) -> cell (col=2, row=2) -> 1-based (3, 3).
        live.scroll_input(ScrollInput {
            position: (25.0, 45.0),
            delta: (0.0, -20.0),
            modifiers: none,
        });
        wait_text(&live, &rx, "^[[<64;3;3M");

        // Holding Option or Shift bypasses mouse reporting and selects locally instead!
        for bypass in [
            Modifiers { alt: true, ..none },
            Modifiers {
                shift: true,
                ..none
            },
        ] {
            live.clipboard.set_text("").unwrap();
            live.pointer_input(raw_pointer(
                PointerPhase::Down,
                Some(PointerButton::Primary),
                (101.0, 51.0),
                bounds,
                bypass,
                1,
            ));
            live.pointer_input(raw_pointer(
                PointerPhase::Move,
                Some(PointerButton::Primary),
                (141.0, 51.0),
                bounds,
                bypass,
                0,
            ));
            live.pointer_input(raw_pointer(
                PointerPhase::Up,
                Some(PointerButton::Primary),
                (141.0, 51.0),
                bounds,
                bypass,
                0,
            ));
            live.copy();
            assert_eq!(
                live.clipboard.get_text(),
                Ok(Some("READY".into())),
                "bypass modifiers: {bypass:?}"
            );
        }
    }

    #[test]
    fn double_click_word_and_triple_click_logical_line_selection() {
        // Width 16 so the long line wraps across 2 physical rows.
        let script = "printf 'hello_world, ok!\\n0123456789abcdefWRAP\\nDONE\\n'; read x";
        let (live, rx) = start_live(script, 16, 8);
        wait_text(&live, &rx, "DONE");

        let bounds = Rect {
            x: 10.0,
            y: 20.0,
            width: 160.0,
            height: 160.0,
        };
        live.shown.borrow_mut().cell = CellMetrics {
            width: 10.0,
            height: 20.0,
        };
        let none = Modifiers::default();

        // Double-click inside `hello_world` (row 0, col 3) selects the whole identifier.
        live.pointer_input(raw_pointer(
            PointerPhase::Down,
            Some(PointerButton::Primary),
            (45.0, 25.0),
            bounds,
            none,
            2,
        ));
        live.pointer_input(raw_pointer(
            PointerPhase::Up,
            Some(PointerButton::Primary),
            (45.0, 25.0),
            bounds,
            none,
            0,
        ));
        live.copy();
        assert_eq!(live.clipboard.get_text(), Ok(Some("hello_world".into())));

        // Double-click on `hello_world` and drag to `ok` extends selection by whole words.
        live.pointer_input(raw_pointer(
            PointerPhase::Down,
            Some(PointerButton::Primary),
            (25.0, 25.0),
            bounds,
            none,
            2,
        ));
        live.pointer_input(raw_pointer(
            PointerPhase::Move,
            Some(PointerButton::Primary),
            (145.0, 25.0),
            bounds,
            none,
            0,
        ));
        live.pointer_input(raw_pointer(
            PointerPhase::Up,
            Some(PointerButton::Primary),
            (145.0, 25.0),
            bounds,
            none,
            0,
        ));
        live.copy();
        assert_eq!(
            live.clipboard.get_text(),
            Ok(Some("hello_world, ok".into()))
        );

        // Triple-click on the wrapped continuation row (row 2, `WRAP`) selects the full logical line!
        live.pointer_input(raw_pointer(
            PointerPhase::Down,
            Some(PointerButton::Primary),
            (25.0, 65.0),
            bounds,
            none,
            3,
        ));
        live.pointer_input(raw_pointer(
            PointerPhase::Up,
            Some(PointerButton::Primary),
            (25.0, 65.0),
            bounds,
            none,
            0,
        ));
        live.copy();
        assert_eq!(
            live.clipboard.get_text(),
            Ok(Some("0123456789abcdefWRAP".into()))
        );
    }

    #[test]
    fn alternate_screen_scroll_sends_cursor_keys_to_pty() {
        let script =
            "stty -echo -icanon; printf '\\033[?1049h\\033[?1007h\\033[?1hALTREADY\\n'; exec cat -v";
        let (live, rx) = start_live(script, 80, 12);
        wait_text(&live, &rx, "ALTREADY");

        live.shown.borrow_mut().cell = CellMetrics {
            width: 10.0,
            height: 20.0,
        };

        // Scroll up 2 lines (-40px) in app-cursor alternate screen -> `^[OA^[OA`.
        live.scroll_input(ScrollInput {
            position: (20.0, 20.0),
            delta: (0.0, -40.0),
            modifiers: Modifiers::default(),
        });
        wait_text(&live, &rx, "^[OA^[OA");

        // Scroll down 1 line (+20px) -> `^[OB`.
        live.scroll_input(ScrollInput {
            position: (20.0, 20.0),
            delta: (0.0, 20.0),
            modifiers: Modifiers::default(),
        });
        wait_text(&live, &rx, "^[OB");
    }

    #[test]
    fn live_key_sends_shift_enter_and_option_word_keys() {
        let script = "stty -echo -icanon -icrnl; echo KREADY; exec cat -v";
        let (live, rx) = start_live(script, 80, 12);
        wait_text(&live, &rx, "KREADY");

        let opt_left = KeyPress::new(
            Key::ArrowLeft,
            Modifiers {
                alt: true,
                ..Modifiers::default()
            },
        );
        (live.key(&opt_left).expect("option+left handled"))();
        wait_text(&live, &rx, "^[b");

        let csi_u_script =
            "stty -echo -icanon -icrnl; printf '\\033[>1u'; echo UREADY; exec cat -v";
        let (csi_live, csi_rx) = start_live(csi_u_script, 80, 12);
        wait_text(&csi_live, &csi_rx, "UREADY");

        let shift_enter = KeyPress::new(
            Key::Enter,
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
        );
        (csi_live.key(&shift_enter).expect("shift+enter handled"))();
        wait_text(&csi_live, &csi_rx, "^[[13;2u");
    }

    #[test]
    fn search_step_clear_and_clear_scrollback_work_on_live() {
        let script =
            "echo 'needle first'; i=0; while [ $i -lt 30 ]; do echo row-$i; i=$((i+1)); done; \
             echo 'needle last'; read x";
        let (live, rx) = start_live(script, 40, 8);
        wait_text(&live, &rx, "needle last");

        // set_search finds both matches and focuses the latest (2 of 2).
        assert_eq!(live.set_search("needle"), (2, 2));
        // Step backward moves to match 1 of 2 and scrolls history into view!
        assert_eq!(live.step_search(false), (1, 2));
        assert!(live.shown.borrow().snapshot.text().contains("needle first"));
        // Verify active highlight is rendered on the grid.
        let has_current = live
            .shown
            .borrow()
            .grid
            .as_ref()
            .unwrap()
            .cells()
            .iter()
            .any(|c| c.background == cells::SEARCH_CURRENT);
        assert!(has_current, "expected bright highlight on active match");

        // Step forward wraps back to match 2 of 2.
        assert_eq!(live.step_search(true), (2, 2));
        assert!(live.shown.borrow().snapshot.text().contains("needle last"));

        live.clear_search();
        let has_any_highlight = live
            .shown
            .borrow()
            .grid
            .as_ref()
            .unwrap()
            .cells()
            .iter()
            .any(|c| c.background == cells::SEARCH_CURRENT || c.background == cells::SEARCH_MATCH);
        assert!(!has_any_highlight);

        assert!(live.shown.borrow().snapshot.history > 0);
        live.clear_scrollback();
        assert_eq!(live.shown.borrow().snapshot.history, 0);
        assert_eq!(live.shown.borrow().snapshot.scroll_offset, 0);
    }

    use crate::terminal::{LogicalLine, Prompt};
    use crate::transport::SearchDone;

    /// A local terminal whose searches are answered when the test says so.
    struct Held {
        inner: InProcessTransport,
        asked: Mutex<Vec<(String, SearchDone)>>,
        /// Takes no input any more.
        full: AtomicBool,
        times: Option<Arc<Times>>,
    }

    impl SessionTransport for Held {
        fn times(&self) -> Option<&Times> {
            self.times.as_deref()
        }
        fn write_user(&self, bytes: &[u8]) -> std::io::Result<()> {
            if self.full.load(Ordering::SeqCst) {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            self.inner.write_user(bytes)
        }
        fn send_control_input(&self, text: &str, submit: bool) -> std::io::Result<()> {
            self.inner.send_control_input(text, submit)
        }
        fn deliver(&self, message: crate::deliver::Message) -> crate::deliver::Answer {
            self.inner.deliver(message)
        }
        fn resize(&self, c: u16, r: u16, w: u16, h: u16) -> std::io::Result<()> {
            self.inner.resize(c, r, w, h)
        }
        fn scroll(&self, lines: i32) {
            self.inner.scroll(lines);
        }
        fn scroll_to_bottom(&self) {
            self.inner.scroll_to_bottom();
        }
        fn snapshot(&self) -> Arc<Snapshot> {
            self.inner.snapshot()
        }
        fn fresh_snapshot(&self) -> std::io::Result<Arc<Snapshot>> {
            self.inner.fresh_snapshot()
        }
        fn tail_lines(&self, max: usize) -> Vec<String> {
            self.inner.tail_lines(max)
        }
        fn text_between(&self, start: Position, end: Position) -> String {
            self.inner.text_between(start, end)
        }
        fn copy_between(&self, start: Position, end: Position, done: crate::transport::CopyDone) {
            self.inner.copy_between(start, end, done);
        }
        fn program_status(&self) -> (Option<ExitStatus>, Option<ProgramStatus>) {
            self.inner.program_status()
        }
        fn acknowledge_status(&self) {
            self.inner.acknowledge_status();
        }
        fn prompt(&self) -> Prompt {
            self.inner.prompt()
        }
        fn type_at_prompt(&self, line: &str) -> std::io::Result<Prompt> {
            self.inner.type_at_prompt(line)
        }
        fn pid(&self) -> Option<u32> {
            self.inner.pid()
        }
        fn terminate(&self) {
            self.inner.terminate();
        }
        fn wait(&self) {
            self.inner.wait();
        }
        fn user_input_seq(&self) -> u64 {
            self.inner.user_input_seq()
        }
        fn search(&self, query: &str, done: SearchDone) {
            self.asked.lock().unwrap().push((query.to_owned(), done));
        }
        fn scroll_to_match(&self, query: &str, found: SearchMatch) -> Option<SearchMatch> {
            self.inner.scroll_to_match(query, found)
        }
        fn clear_scrollback(&self) -> bool {
            self.inner.clear_scrollback()
        }
        fn follow_match(
            &self,
            query: &str,
            found: SearchMatch,
            done: crate::transport::FollowDone,
        ) {
            self.inner.follow_match(query, found, done);
        }
        fn clear_later(&self, done: crate::transport::ClearDone) {
            self.inner.clear_later(done);
        }
        fn write_checked(
            &self,
            size: usize,
            make: MakeSteps,
            done: SentDone,
        ) -> std::io::Result<()> {
            self.inner.write_checked(size, make, done)
        }
        fn hold_input(&self, until: crate::transport::Hold) {
            self.inner.hold_input(until);
        }
        fn drop_input(&self) {
            self.inner.drop_input();
        }
        fn flush(&self, end: Instant) -> bool {
            self.inner.flush(end)
        }
        fn logical_line(&self, line: usize) -> Option<LogicalLine> {
            self.inner.logical_line(line)
        }
        fn set_shown(&self, shown: bool) {
            self.inner.set_shown(shown);
        }
        fn sync_state(&self) -> std::io::Result<()> {
            self.inner.sync_state()
        }
        fn is_current(&self) -> bool {
            self.inner.is_current()
        }
    }

    /// The next thing that is typed, such as a report of the pointer, is not
    /// that key.
    #[test]
    fn a_key_that_is_refused_is_not_measured() {
        let folder = std::env::temp_dir().join(format!("rt-live-full-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("slow.jsonl");
        let record = crate::slow_record::Record::with(file.clone(), || false, || false).unwrap();
        let mut options = SpawnOptions::new("/bin/cat", "/");
        options.alone();
        let times = Times::new(7, Some(record.clone()));
        let held = Arc::new(Held {
            inner: InProcessTransport::new(Terminal::spawn(options, || {}).unwrap()),
            asked: Mutex::new(Vec::new()),
            full: AtomicBool::new(true),
            times: Some(Arc::clone(&times)),
        });
        let live = Live::from_transport(
            0,
            Arc::new(AtomicBool::new(true)),
            Arc::default(),
            Arc::default(),
            Arc::clone(&held) as Arc<dyn SessionTransport>,
            Clipboard::memory(),
        );
        let answered = || {
            std::thread::sleep(Duration::from_millis(150));
            times.put(true);
            times.done(false);
        };
        live.text("x");
        answered();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !record.is_written_for_test() {
            assert!(Instant::now() < deadline, "the record hangs");
            std::thread::sleep(Duration::from_millis(5));
        }
        let text = || std::fs::read_to_string(&file).unwrap_or_default();
        assert_eq!(text(), "", "of the key that was refused");
        // One that is taken has its line.
        held.full.store(false, Ordering::SeqCst);
        live.text("x");
        answered();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !text().contains("key to rustermd") {
            assert!(Instant::now() < deadline, "no line");
            std::thread::sleep(Duration::from_millis(5));
        }
        live.end();
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn a_late_answer_is_shown_after_a_wake_and_one_for_an_older_query_is_dropped() {
        let mut options = SpawnOptions::new("/bin/sh", "/").args(["-c", "echo ab ab; read x"]);
        options.alone();
        let terminal = Terminal::spawn(options, || {}).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !terminal.snapshot().text().contains("ab ab") {
            assert!(Instant::now() < deadline, "no output");
            std::thread::sleep(Duration::from_millis(15));
        }
        std::thread::sleep(Duration::from_millis(200));
        let held = Arc::new(Held {
            inner: InProcessTransport::new(terminal),
            asked: Mutex::new(Vec::new()),
            full: AtomicBool::new(false),
            times: None,
        });
        let live = Live::from_transport(
            0,
            Arc::new(AtomicBool::new(true)),
            Arc::default(),
            Arc::default(),
            Arc::clone(&held) as Arc<dyn SessionTransport>,
            Clipboard::memory(),
        );
        let (wake, woken) = mpsc::channel();
        live.set_waker(move || {
            let _ = wake.send(());
        });
        let answer = |index: usize| {
            let (query, done) = held.asked.lock().unwrap().remove(index);
            let matches = held.inner.terminal().search(&query);
            std::thread::spawn(move || done(Some(matches)))
                .join()
                .unwrap();
        };

        assert_eq!(live.set_search("a"), (0, 0));
        assert_eq!(live.set_search("ab"), (0, 0));
        answer(0);
        live.refresh();
        assert_eq!(live.search_count(), (0, 0), "the answer for `a` is old");
        answer(0);
        woken.recv_timeout(Duration::from_secs(5)).expect("a wake");
        live.refresh();
        assert_eq!(live.search_count(), (2, 2));

        // Clear drops the matches and asks again; what was on its way is old.
        live.set_search("b");
        live.clear_scrollback();
        assert_eq!(live.search_count(), (0, 0));
        answer(0);
        live.refresh();
        assert_eq!(live.search_count(), (0, 0));
        answer(0);
        live.refresh();
        assert_eq!(live.search_count(), (2, 2));

        live.clear_search();
        live.end();
    }

    /// A held terminal that keeps 50 lines, so its scrollback is soon full,
    /// with the window on it. `read x` lets the test print more.
    fn held(script: &str) -> (Arc<Held>, Rc<Live>) {
        let mut options = SpawnOptions::new("/bin/sh", "/")
            .args(["-c", script])
            .size(40, 8);
        options.scrollback = 50;
        options.alone();
        let terminal = Terminal::spawn(options, || {}).unwrap();
        let held = Arc::new(Held {
            inner: InProcessTransport::new(terminal),
            asked: Mutex::new(Vec::new()),
            full: AtomicBool::new(false),
            times: None,
        });
        printed(&held, "READY");
        let live = Live::from_transport(
            0,
            Arc::new(AtomicBool::new(true)),
            Arc::default(),
            Arc::default(),
            Arc::clone(&held) as Arc<dyn SessionTransport>,
            Clipboard::memory(),
        );
        (held, live)
    }

    /// Waits until the program has printed a line with `needle` and is quiet.
    fn printed(held: &Held, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !held.tail_lines(3).iter().any(|line| line.contains(needle)) {
            assert!(Instant::now() < deadline, "no {needle}");
            std::thread::sleep(Duration::from_millis(15));
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    /// Answers the oldest search that waits.
    fn answer(held: &Held, failed: bool) {
        let (query, done) = held.asked.lock().unwrap().remove(0);
        done((!failed).then(|| held.inner.terminal().search(&query)));
    }

    fn asked(held: &Held) -> usize {
        held.asked.lock().unwrap().len()
    }

    /// The text of each highlighted run in the grid.
    fn highlighted(live: &Live) -> Vec<String> {
        let shown = live.shown.borrow();
        let grid = shown.grid.as_ref().unwrap();
        let mut runs = vec![String::new()];
        for (cell, shown) in grid.cells().iter().zip(shown.snapshot.cells.iter()) {
            if cell.background == cells::SEARCH_CURRENT || cell.background == cells::SEARCH_MATCH {
                runs.last_mut().unwrap().push(shown.character);
            } else if !runs.last().unwrap().is_empty() {
                runs.push(String::new());
            }
        }
        runs.retain(|run| !run.is_empty());
        runs
    }

    /// Eighty lines, one `needle` among the last, then five more lines for
    /// each line that is typed.
    const FILLING: &str = "i=0; while [ $i -lt 70 ]; do echo row-$i; i=$((i+1)); done; \
        echo needle; echo a; echo b; echo c; echo READY; \
        while read x; do echo 1; echo 2; echo 3; echo 4; echo $x; done";

    fn print_more(held: &Held, live: &Live, mark: &str) {
        held.write_user(format!("{mark}\r").as_bytes()).unwrap();
        printed(held, mark);
        live.refresh();
    }

    #[test]
    fn the_same_query_starts_at_most_every_200_ms_and_a_new_one_at_once() {
        let (held, live) = held(FILLING);
        let (wake, woken) = mpsc::channel();
        live.set_waker(move || {
            let _ = wake.send(());
        });
        live.set_search("needle");
        assert_eq!(asked(&held), 1);
        let started = Instant::now();
        answer(&held, false);
        live.refresh();

        print_more(&held, &live, "one");
        if started.elapsed() < Duration::from_millis(190) {
            assert_eq!(asked(&held), 0, "too soon after the last search");
        }
        // The change is still searched, with no further output.
        while asked(&held) == 0 {
            woken.recv_timeout(Duration::from_secs(5)).expect("a wake");
            live.refresh();
        }
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert_eq!(asked(&held), 1);

        // Output while a search is on its way starts no second one.
        std::thread::sleep(Duration::from_millis(250));
        print_more(&held, &live, "two");
        assert_eq!(asked(&held), 1);

        live.set_search("row");
        assert_eq!(asked(&held), 2, "a new query does not wait");
        live.end();
    }

    #[test]
    fn a_long_search_makes_the_next_one_wait_longer() {
        let (held, live) = held(FILLING);
        let started = Instant::now();
        live.set_search("needle");
        std::thread::sleep(Duration::from_millis(300));
        let answered = Instant::now();
        answer(&held, false);
        live.refresh();
        print_more(&held, &live, "one");
        // 300 ms of search: the next starts 900 ms after the last one did.
        if answered.elapsed() < Duration::from_millis(500) {
            assert_eq!(asked(&held), 0);
        }
        // How long the search took depends on how late the sleep ends, so the
        // next one is looked for until it starts (#487).
        while asked(&held) == 0 {
            assert!(answered.elapsed() < Duration::from_secs(30), "no search");
            std::thread::sleep(Duration::from_millis(20));
            live.refresh();
        }
        assert!(started.elapsed() >= Duration::from_millis(900));
        assert_eq!(asked(&held), 1);
        live.end();
    }

    #[test]
    fn a_full_scrollback_moves_no_highlight_onto_another_line() {
        let (held, live) = held(FILLING);
        live.set_search("needle");
        answer(&held, false);
        live.refresh();
        assert_eq!(highlighted(&live), ["needle"]);
        // The lines move up in the full scrollback; no search has answered.
        print_more(&held, &live, "one");
        for run in highlighted(&live) {
            assert_eq!(run, "needle");
        }
        // Next goes to where the match is now.
        print_more(&held, &live, "two");
        live.step_search(true);
        assert!(live.shown.borrow().snapshot.text().contains("needle"));
        assert_eq!(highlighted(&live), ["needle"]);
        live.end();
    }

    #[test]
    fn a_failed_search_keeps_the_last_result_and_a_new_query_shows_none() {
        let (held, live) = held(FILLING);
        live.set_search("needle");
        answer(&held, false);
        live.refresh();
        assert_eq!(live.search_count(), (1, 1));
        std::thread::sleep(Duration::from_millis(250));
        print_more(&held, &live, "one");
        answer(&held, true);
        live.refresh();
        assert_eq!(live.search_count(), (1, 1));
        live.set_search("row");
        answer(&held, true);
        live.refresh();
        assert_eq!(live.search_count(), (0, 0));
        live.end();
    }

    #[test]
    fn edge_auto_scroll_extends_local_drag_into_scrollback() {
        let script =
            "i=0; while [ $i -lt 40 ]; do echo item-$i; i=$((i+1)); done; echo BOTTOM; read x";
        let (live, rx) = start_live(script, 40, 8);
        wait_text(&live, &rx, "BOTTOM");

        let bounds = Rect {
            x: 0.0,
            y: 100.0,
            width: 320.0,
            height: 160.0,
        };
        live.shown.borrow_mut().cell = CellMetrics {
            width: 8.0,
            height: 20.0,
        };
        assert_eq!(live.shown.borrow().snapshot.scroll_offset, 0);

        // Start drag inside bounds, then drag 50px above bounds.y -> auto-scrolls up ~3 lines.
        live.pointer_input(raw_pointer(
            PointerPhase::Down,
            Some(PointerButton::Primary),
            (10.0, 200.0),
            bounds,
            Modifiers::default(),
            1,
        ));
        live.pointer_input(raw_pointer(
            PointerPhase::Move,
            Some(PointerButton::Primary),
            (10.0, 50.0),
            bounds,
            Modifiers::default(),
            0,
        ));
        let offset = live.shown.borrow().snapshot.scroll_offset;
        assert!(
            (1..=5).contains(&offset),
            "expected proportional edge scroll 1..=5, got {offset}"
        );
        assert!(live.shown.borrow().selection.is_some());
    }

    #[test]
    fn dynamic_font_size_clamps_and_pinch_magnify_zooms() {
        let (live, _rx) = start_live("read x", 40, 8);
        assert_eq!(live.font_size(), look::FONT_SIZE);

        live.set_font_size(18.0);
        assert_eq!(live.font_size(), 18.0);
        assert_eq!(live.shown.borrow().grid.as_ref().unwrap().size(), 18.0);

        live.set_font_size(99.0);
        assert_eq!(live.font_size(), MAX_FONT_SIZE);

        live.set_font_size(2.0);
        assert_eq!(live.font_size(), MIN_FONT_SIZE);

        live.set_font_size(13.0);
        live.magnify(MagnifyInput {
            position: (10.0, 10.0),
            delta: 0.16,
            phase: GesturePhase::Started,
        });
        assert_eq!(live.font_size(), 15.0);

        live.magnify(MagnifyInput {
            position: (10.0, 10.0),
            delta: -0.09,
            phase: GesturePhase::Moved,
        });
        assert_eq!(live.font_size(), 14.0);
    }

    #[test]
    fn a_late_copy_of_nothing_is_an_empty_paste_and_a_failed_one_is_none() {
        let script = "stty -echo -icanon; printf '\\033[?2004hREADY\\n'; exec cat -v";
        for (copied, typed) in [
            (Some(String::new()), "^[[200~^[[201~after"),
            (None, "after"),
        ] {
            let (live, rx) = start_live(script, 80, 14);
            wait_text(&live, &rx, "READY");
            let copying = live.copies.borrow().start();
            live.paste();
            live.text("after");
            copying.finish(&live.clipboard, copied);
            let text = wait_text(&live, &rx, "after");
            assert!(text.lines().any(|line| line.trim() == typed), "{text}");
        }
    }

    #[test]
    fn claude_code_bang_paste_and_cmd_click_inject_native_bash_mode() {
        // Advertise OSC 7501 app=claude-code, enable bracketed paste (?2004h),
        // render a wrapped `! <cmd>` block, then echo raw stdin via `cat -v`.
        let script = "stty -echo -icanon; \
                      printf '\\033]7501;app=claude-code:state=blocked\\007\\033[?2004h'; \
                      printf '  ! for g in hitl_59fe9c17-1234-4abc-9def-\\n'; \
                      printf '    0123456789ab; do echo $g; done\\n\\nCREADY\\n'; \
                      exec cat -v";
        let (live, rx) = start_live(script, 200, 14);
        wait_text(&live, &rx, "CREADY");
        assert!(live.is_claude_code());

        // 1. Smart paste of a wrapped `! ` command sends `!` + bracketed paste.
        live.clipboard
            .set_text(
                "  ! for g in hitl_0cfc211c-1111-4abc-9def-\n    222233334444; do echo ok; done\n",
            )
            .unwrap();
        live.paste();
        wait_text(
            &live,
            &rx,
            "!^[[200~for g in hitl_0cfc211c-1111-4abc-9def-222233334444; do echo ok; done^[[201~",
        );

        // 2. ⌘+Click on row 1 (continuation row of the rendered `! ` block) injects it.
        let bounds = Rect {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 280.0,
        };
        live.shown.borrow_mut().cell = CellMetrics {
            width: 10.0,
            height: 20.0,
        };
        let meta = Modifiers {
            meta: true,
            ..Modifiers::default()
        };
        live.pointer_input(raw_pointer(
            PointerPhase::Down,
            Some(PointerButton::Primary),
            (65.0, 25.0),
            bounds,
            meta,
            1,
        ));
        live.pointer_input(raw_pointer(
            PointerPhase::Up,
            Some(PointerButton::Primary),
            (65.0, 25.0),
            bounds,
            meta,
            0,
        ));
        wait_text(
            &live,
            &rx,
            "!^[[200~for g in hitl_59fe9c17-1234-4abc-9def-0123456789ab; do echo $g; done^[[201~",
        );
    }

    #[test]
    fn hover_motion_deduplicates_pointer_acceptance_within_same_cell() {
        let script = "stty -echo -icanon; printf '\\033[?1003h\\033[?1006hMREADY\\n'; exec cat -v";
        let (live, rx) = start_live(script, 80, 12);
        wait_text(&live, &rx, "MREADY");

        let bounds = Rect {
            x: 10.0,
            y: 20.0,
            width: 800.0,
            height: 240.0,
        };
        live.shown.borrow_mut().cell = CellMetrics {
            width: 10.0,
            height: 20.0,
        };
        let none = Modifiers::default();

        // First move into cell (col=2, row=1) is accepted and records last_hover_cell.
        let move_same_cell_1 = raw_pointer(PointerPhase::Move, None, (31.0, 41.0), bounds, none, 0);
        assert!(live.accepts_pointer_input(move_same_cell_1));
        live.pointer_input(move_same_cell_1);

        // Moving inside the same cell is rejected before triggering a view rebuild.
        let move_same_cell_2 = raw_pointer(PointerPhase::Move, None, (38.0, 58.0), bounds, none, 0);
        assert!(!live.accepts_pointer_input(move_same_cell_2));

        // Moving to a different cell is accepted again.
        let move_next_cell = raw_pointer(PointerPhase::Move, None, (41.0, 41.0), bounds, none, 0);
        assert!(live.accepts_pointer_input(move_next_cell));
    }

    #[test]
    fn claude_code_run_bang_command_enters_bash_mode_and_executes_async() {
        let script = "stty -echo -icanon -icrnl; \
                      printf '\\033]7501;app=claude-code:state=blocked\\007\\033[?2004h'; \
                      printf '  ! echo claude_ok\\nREADY\\n'; \
                      exec cat -v";
        let (live, rx) = start_live(script, 160, 10);
        wait_text(&live, &rx, "READY");
        assert!(live.is_claude_code());
        assert_eq!(
            live.shown.borrow().bang_blocks,
            vec![links::VisibleBangBlock {
                start_row: 0,
                end_row: 0,
                command: "echo claude_ok".into(),
                runnable: true,
            }]
        );

        // A command that waited on this thread would take 55 ms each time. A
        // late thread does not do so every time, so the fastest counts (#487).
        let mut fastest = Duration::MAX;
        for _ in 0..10 {
            assert!(live.is_claude_code());
            let started = Instant::now();
            live.run_bang_command("echo claude_ok");
            fastest = fastest.min(started.elapsed());
            if fastest < Duration::from_millis(30) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(
            fastest < Duration::from_millis(30),
            "run_bang_command must not block the UI thread: {fastest:?}"
        );
        wait_text(&live, &rx, "!^[[200~echo claude_ok^[[201~^M");
    }

    #[test]
    fn selection_pointer_cancel_wheel_and_accessors() {
        let script = "stty -echo -icanon -icrnl; \
                      printf '\\033[?1000h\\033[?1006halpha beta\\ngamma delta\\nREADY\\n'; \
                      exec cat -v";
        let (live, rx) = start_live(script, 80, 10);
        wait_text(&live, &rx, "READY");

        // Accessors: transport, claude_session_id, claude_session_name.
        assert!(live.transport().pid().is_some());
        assert!(live.claude_session_id().is_none());
        assert!(live.claude_session_name().is_none());
        *live.claude_session.lock().unwrap() = Some(crate::claude_session::ClaudeSessionInfo {
            id: "sess-123".into(),
            name: Some("my-session".into()),
            resumed: None,
            derived: false,
        });
        assert_eq!(live.claude_session_id().as_deref(), Some("sess-123"));
        assert_eq!(live.claude_session_name().as_deref(), Some("my-session"));

        let bounds = surface::Rect {
            x: 10.0,
            y: 20.0,
            width: 800.0,
            height: 200.0,
        };
        live.shown.borrow_mut().cell = CellMetrics {
            width: 10.0,
            height: 20.0,
        };

        // `select_points` sets selection and `clear_selection` clears it.
        live.select_points((15.0, 25.0), (65.0, 25.0), bounds);
        assert!(live.shown.borrow().selection.is_some());
        live.clear_selection();
        assert!(live.shown.borrow().selection.is_none());

        // `pointer_cancel` emits a mouse release sequence when cancelling a MouseReport gesture.
        live.shown.borrow_mut().gesture = Some(PointerGesture::MouseReport {
            button: 0,
            last_cell: (3, 2),
        });
        live.pointer_cancel(raw_pointer(
            PointerPhase::Cancel,
            None,
            (40.0, 60.0),
            bounds,
            Modifiers::default(),
            0,
        ));
        assert!(live.shown.borrow().gesture.is_none());
        wait_text(&live, &rx, "^[[<0;4;3m");

        // `wheel()` forwards through `scroll_input` (mouse wheel when ?1000h is active).
        live.wheel(-40.0);
        live.wheel(40.0);

        // `send_control_input` with empty text + enter=true writes `\r`.
        live.send_control_input("", true, false, &Call::default())
            .unwrap();

        // Search edge cases: 0 matches, `step_search` when current is None (forward & backward),
        // `clear_scrollback` while search is active, and `clear_search` when already empty.
        assert_eq!(live.set_search("definitely_not_on_screen_xyz"), (0, 0));
        assert_eq!(live.step_search(true), (0, 0));
        let (cur, tot) = live.set_search("alpha");
        assert!(tot >= 1 && cur >= 1);
        live.shown.borrow_mut().search_current = None;
        assert_eq!(live.step_search(true), (1, tot));
        live.shown.borrow_mut().search_current = None;
        assert_eq!(live.step_search(false), (tot, tot));
        live.clear_scrollback();
        live.clear_search();
        live.clear_search();

        // CmdClick gesture move & downward drag overshoot.
        let cmd_mod = Modifiers {
            meta: true,
            ..Modifiers::default()
        };
        live.shown.borrow_mut().gesture = Some(PointerGesture::CmdClick {
            origin: (20.0, 30.0),
        });
        live.pointer_input(raw_pointer(
            PointerPhase::Move,
            None,
            (80.0, 90.0),
            bounds,
            cmd_mod,
            0,
        ));
        live.shown.borrow_mut().gesture = Some(PointerGesture::Select {
            mode: SelectionMode::Char,
            anchor_span: (
                Position { line: 0, column: 0 },
                Position { line: 0, column: 0 },
            ),
            dragged: true,
        });
        live.pointer_input(raw_pointer(
            PointerPhase::Move,
            None,
            (20.0, bounds.y + bounds.height + 30.0),
            bounds,
            Modifiers::default(),
            0,
        ));
        live.pointer_input(raw_pointer(
            PointerPhase::Up,
            Some(PointerButton::Primary),
            (20.0, bounds.y + bounds.height + 30.0),
            bounds,
            Modifiers::default(),
            0,
        ));

        // `line_bounds` fallback when `logical_line` returns None + `extend_span` directions.
        let snap = live.shown.borrow().snapshot.clone();
        let (lb_start, lb_end) = line_bounds(
            live.transport.as_ref(),
            &snap,
            Position {
                line: 9999,
                column: 3,
            },
        );
        assert_eq!(lb_start.line, 9999);
        assert_eq!(lb_end.line, 9999);
        let anchor = (
            Position { line: 1, column: 2 },
            Position { line: 1, column: 5 },
        );
        let before = (
            Position { line: 1, column: 0 },
            Position { line: 1, column: 1 },
        );
        let after = (
            Position { line: 1, column: 6 },
            Position { line: 1, column: 9 },
        );
        assert_eq!(extend_span(anchor, before).head, before.0);
        assert_eq!(extend_span(anchor, after).head, after.1);
        assert_eq!(extend_span(anchor, anchor).anchor, anchor.0);
    }

    struct PrivateRunShownDir {
        dir: PathBuf,
        socket: PathBuf,
        rx_log: PathBuf,
    }

    impl PrivateRunShownDir {
        fn new(label: &str) -> Self {
            use std::os::unix::fs::DirBuilderExt;
            use std::sync::atomic::AtomicU64;
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = (0..64)
                .find_map(|_| {
                    let n = SEQ.fetch_add(1, Ordering::Relaxed);
                    let d = PathBuf::from(format!("/tmp/rt-rs-{}-{label}-{n}", std::process::id()));
                    match std::fs::DirBuilder::new().mode(0o700).create(&d) {
                        Ok(()) => Some(d),
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                        Err(e) => panic!("create 0700 test dir failed: {e}"),
                    }
                })
                .expect("allocate unique 0700 /tmp dir within 64 attempts");
            let socket = dir.join("pty.sock");
            let rx_log = dir.join("rx.log");
            Self {
                dir,
                socket,
                rx_log,
            }
        }
    }

    impl Drop for PrivateRunShownDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn read_logged_rx_bytes(path: &Path) -> Vec<u8> {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for line in text.lines() {
            let Some((_ts, hex)) = line.split_once(':') else {
                continue;
            };
            let bytes = hex.as_bytes();
            let mut i = 0;
            while i + 1 < bytes.len() {
                if let (Ok(s), Ok(b)) = (
                    std::str::from_utf8(&bytes[i..i + 2]),
                    u8::from_str_radix(std::str::from_utf8(&bytes[i..i + 2]).unwrap_or("00"), 16),
                ) {
                    let _ = s;
                    out.push(b);
                }
                i += 2;
            }
        }
        out
    }

    fn start_daemon_claude_live(
        label: &str,
    ) -> (
        PrivateRunShownDir,
        crate::daemon::DaemonServer,
        Arc<crate::daemon_client::DaemonClient>,
        Arc<crate::window_transport::Readers>,
        crate::daemon::SessionInfo,
        Rc<Live>,
        SeenCommand,
    ) {
        use crate::daemon::{DaemonServer, SpawnSessionRequest};
        use crate::daemon_client::DaemonClient;
        use crate::window_transport::{Readers, WindowTransport};

        let priv_dir = PrivateRunShownDir::new(label);
        let server = DaemonServer::start(&priv_dir.socket).expect("start private daemon");
        let client = Arc::new(DaemonClient::connect(&priv_dir.socket).expect("connect daemon"));
        let py = r#"
import os, select, sys, termios, time
rx_path = sys.argv[1]
fd = 0
attrs = termios.tcgetattr(fd)
attrs[0] &= ~(termios.ICRNL)
attrs[3] &= ~(termios.ECHO | termios.ICANON | termios.ISIG)
attrs[6][termios.VMIN] = 0
attrs[6][termios.VTIME] = 0
termios.tcsetattr(fd, termios.TCSANOW, attrs)
t0 = time.monotonic()
os.write(1, b"\x1b]7501;app=claude-code:state=done\x07\x1b[?2004h  ! echo run_ok\r\nREADY\r\n")
deadline = t0 + 10.0
while time.monotonic() < deadline:
    r, _, _ = select.select([fd], [], [], 0.02)
    if r:
        chunk = os.read(fd, 4096)
        if not chunk:
            break
        ms = int((time.monotonic() - t0) * 1000)
        with open(rx_path, "a") as f:
            f.write(f"{ms}:{chunk.hex()}\n")
"#;
        let mut opts = SpawnOptions::new("/bin/sh", "/tmp")
            .args([
                "-c",
                "set -m; /usr/bin/python3 -I -B -u -c \"$1\" \"$2\"; rc=$?; exit $rc",
                "rusterm-shell",
                py,
                priv_dir.rx_log.to_str().expect("utf8 rx_log path"),
            ])
            .env("PATH", "/usr/bin:/bin")
            .size(120, 12);
        opts.alone();
        let req = SpawnSessionRequest::from_options("ws".into(), opts, false);
        let info = client.spawn_session(req).expect("spawn claude responder");
        // Wait for the daemon's real terminal parser to ingest OSC 7501, DECSET
        // 2004h, and READY before starting Readers, because Readers::start does
        // not subscribe to Output notifications.
        let daemon_ready_dl = Instant::now() + Duration::from_secs(5);
        loop {
            let snap = client.snapshot(info.id).expect("poll daemon snapshot");
            let st = client
                .program_status(info.id)
                .expect("poll daemon program_status");
            let is_claude =
                st.status.as_ref().and_then(|s| s.app.as_deref()) == Some("claude-code");
            if is_claude && snap.bracketed_paste && snap.text().contains("READY") {
                break;
            }
            assert!(
                Instant::now() < daemon_ready_dl,
                "timed out waiting for daemon terminal to parse claude responder (claude={is_claude}, bp={}, text={:?})",
                snap.bracketed_paste,
                snap.text()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let readers = Readers::start(&client, || {}, |_| {}).expect("start readers");
        let tab = WindowTransport::attach(&client, &readers, &info, Arc::default(), Arc::default());
        // Mark the tab visible before type erasure so readers keep polling past
        // the initial blank frame until the responder prints READY.
        tab.set_shown(true);
        let transport: Arc<dyn SessionTransport> = Arc::new(tab);
        let live = Live::from_transport(
            info.id,
            Arc::new(AtomicBool::new(true)),
            Arc::new(Mutex::new(PathBuf::from("/tmp"))),
            Arc::new(Mutex::new(None)),
            transport,
            Clipboard::memory(),
        );
        let ready_dl = Instant::now() + Duration::from_secs(5);
        let seen = loop {
            live.refresh();
            let snap = live.shown.borrow().snapshot.clone();
            let block = live
                .shown
                .borrow()
                .bang_blocks
                .iter()
                .find(|b| b.command == "echo run_ok")
                .cloned();
            if live.transport.is_current()
                && live.is_claude_code()
                && snap.bracketed_paste
                && snap.text().contains("READY")
            {
                if let Some(block) = block {
                    break SeenCommand {
                        screen: snap,
                        block,
                    };
                }
            }
            assert!(
                Instant::now() < ready_dl,
                "timed out waiting for claude responder ready (current={}, claude={}, bp={}, text={:?})",
                live.transport.is_current(),
                live.is_claude_code(),
                snap.bracketed_paste,
                snap.text()
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        let fresh = client
            .snapshot(info.id)
            .expect("fresh snapshot for seen verification");
        assert!(
            links::still_shown(&fresh, &seen.screen, &seen.block),
            "fresh snapshot must still show clicked echo run_ok block"
        );
        (priv_dir, server, client, readers, info, live, seen)
    }

    #[test]
    fn run_shown_busy_loop_lock_rejects_without_buffering_or_replay() {
        let (priv_dir, server, client, readers, info, live, seen) =
            start_daemon_claude_live("run-shown-busy");
        let guard = server
            .state()
            .try_acquire_loop_delivery_lock(info.id)
            .expect("acquire loop delivery lock");
        let seq_before = client
            .program_status(info.id)
            .expect("status before")
            .user_input_seq;

        // Explicit command execution while the loop delivery lock is held.
        live.run_shown("echo run_ok", Some(&seen));
        let flushed_cmd = live
            .transport
            .flush(Instant::now() + Duration::from_secs(5));

        // Ordinary human input (arrow key + bracketed paste) while still locked
        // must remain buffered and replay intact after unlock.
        let arrow = b"\x1b[A";
        let human_paste = b"\x1b[200~human\x1b[201~";
        live.transport
            .write_user(arrow)
            .expect("queue ordinary arrow key");
        live.transport
            .write_user(human_paste)
            .expect("queue ordinary human paste");
        let flushed_human = live
            .transport
            .flush(Instant::now() + Duration::from_secs(5));
        let rx_while_locked = read_logged_rx_bytes(&priv_dir.rx_log);

        drop(guard);

        let mut expected_human = Vec::with_capacity(arrow.len() + human_paste.len());
        expected_human.extend_from_slice(arrow);
        expected_human.extend_from_slice(human_paste);
        let replay_dl = Instant::now() + Duration::from_secs(3);
        let rx_after = loop {
            let got = read_logged_rx_bytes(&priv_dir.rx_log);
            if got
                .windows(expected_human.len())
                .any(|w| w == expected_human)
                || Instant::now() >= replay_dl
            {
                break got;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let seq_after = client
            .program_status(info.id)
            .expect("status after")
            .user_input_seq;

        live.end();
        drop(live);
        drop(readers);
        drop(client);
        server.shutdown();

        assert!(flushed_cmd, "queue flush after run_shown must finish");
        assert!(flushed_human, "queue flush after human keys must finish");
        assert!(
            rx_while_locked.is_empty(),
            "no bytes may reach PTY while loop lock is held (got {rx_while_locked:?})"
        );
        assert_eq!(
            rx_after, expected_human,
            "run_shown command must NOT be buffered or replayed on unlock; only ordinary human keys may replay"
        );
        assert_eq!(
            seq_after,
            seq_before + 2,
            "only the two ordinary human inputs may count toward user_input_seq"
        );
    }

    #[test]
    fn run_shown_unheld_claude_code_sends_three_ordered_steps() {
        use crate::loops::LoopTabPort;

        let (priv_dir, server, client, readers, info, live, seen) =
            start_daemon_claude_live("run-shown-ok");
        let seq_before = client
            .program_status(info.id)
            .expect("status before")
            .user_input_seq;
        let expected = b"!\x1b[200~echo run_ok\x1b[201~\r";
        live.run_shown("echo run_ok", Some(&seen));
        let flushed = live
            .transport
            .flush(Instant::now() + Duration::from_secs(5));
        let rx_dl = Instant::now() + Duration::from_secs(3);
        let rx_after = loop {
            let got = read_logged_rx_bytes(&priv_dir.rx_log);
            if got.len() >= expected.len() || Instant::now() >= rx_dl {
                break got;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let seq_after = client
            .program_status(info.id)
            .expect("status after")
            .user_input_seq;
        let obs_after = server
            .state()
            .loop_tab_port(info.id)
            .expect("loop tab port")
            .observe();

        live.end();
        drop(live);
        drop(readers);
        drop(client);
        server.shutdown();

        assert!(flushed, "queue flush after run_shown must finish");
        assert_eq!(
            rx_after, expected,
            "unheld Claude Code run_shown must emit '!', bracketed paste, and CR in exact order"
        );
        assert_eq!(
            seq_after,
            seq_before + 3,
            "all three run_shown steps must increment wire user_input_seq"
        );
        assert!(
            !obs_after.previous_turn_completed,
            "unheld Claude Code run_shown CR must mark human_turn_blocking=true"
        );
    }

    #[derive(Clone, Copy)]
    enum HcsProxyMode {
        HelloOmitted,
        HelloFalse,
        ErrorAfterAdvertise,
        DisconnectAfterRead,
    }

    fn rewrite_hello_hcs(answer: &str, mode: HcsProxyMode) -> String {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(answer.trim()) else {
            return answer.to_owned();
        };
        let Some(obj) = value.as_object_mut() else {
            return answer.to_owned();
        };
        obj.insert("supports_atomic_delivery".into(), serde_json::json!(true));
        obj.insert("supports_delivery_auth".into(), serde_json::json!(true));
        obj.insert("supports_loop_gate".into(), serde_json::json!(true));
        match mode {
            HcsProxyMode::HelloOmitted => {
                obj.remove("supports_human_command_steps");
            }
            HcsProxyMode::HelloFalse => {
                obj.insert(
                    "supports_human_command_steps".into(),
                    serde_json::json!(false),
                );
            }
            HcsProxyMode::ErrorAfterAdvertise | HcsProxyMode::DisconnectAfterRead => {
                obj.insert(
                    "supports_human_command_steps".into(),
                    serde_json::json!(true),
                );
            }
        }
        let mut out = serde_json::to_string(&value).expect("serialize rewritten hello");
        out.push('\n');
        out
    }

    fn run_legacy_hcs_proxy_case(label: &str, mode: HcsProxyMode) {
        use crate::daemon::{DaemonServer, SpawnSessionRequest};
        use crate::daemon_client::DaemonClient;
        use crate::window_transport::{Readers, WindowTransport};
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::sync::atomic::AtomicUsize;

        let priv_dir = PrivateRunShownDir::new(label);
        let real = priv_dir.dir.join("real.sock");
        let proxy_sock = priv_dir.dir.join("proxy.sock");
        let server = DaemonServer::start(&real).expect("start private daemon");

        let py = r#"
import os, select, sys, termios, time
rx_path = sys.argv[1]
fd = 0
attrs = termios.tcgetattr(fd)
attrs[0] &= ~(termios.ICRNL)
attrs[3] &= ~(termios.ECHO | termios.ICANON | termios.ISIG)
attrs[6][termios.VMIN] = 0
attrs[6][termios.VTIME] = 0
termios.tcsetattr(fd, termios.TCSANOW, attrs)
t0 = time.monotonic()
os.write(1, b"\x1b]7501;app=claude-code:state=done\x07\x1b[?2004h  ! echo run_ok\r\nREADY\r\n")
deadline = t0 + 10.0
while time.monotonic() < deadline:
    r, _, _ = select.select([fd], [], [], 0.02)
    if r:
        chunk = os.read(fd, 4096)
        if not chunk:
            break
        ms = int((time.monotonic() - t0) * 1000)
        with open(rx_path, "a") as f:
            f.write(f"{ms}:{chunk.hex()}\n")
"#;
        let mut opts = SpawnOptions::new("/bin/sh", "/tmp")
            .args([
                "-c",
                "set -m; /usr/bin/python3 -I -B -u -c \"$1\" \"$2\"; rc=$?; exit $rc",
                "rusterm-shell",
                py,
                priv_dir.rx_log.to_str().expect("utf8 rx_log path"),
            ])
            .env("PATH", "/usr/bin:/bin")
            .size(120, 12);
        opts.alone();
        let info = server
            .state()
            .spawn_session(SpawnSessionRequest::from_options("ws".into(), opts, false))
            .expect("spawn claude responder");

        // Wait until the daemon's real terminal parser has ingested READY, BP, and app=claude-code.
        let direct_client = DaemonClient::connect(&real).expect("connect direct daemon");
        let daemon_ready_dl = Instant::now() + Duration::from_secs(5);
        loop {
            let snap = direct_client
                .snapshot(info.id)
                .expect("poll daemon snapshot");
            let st = direct_client
                .program_status(info.id)
                .expect("poll daemon status");
            let is_claude =
                st.status.as_ref().and_then(|s| s.app.as_deref()) == Some("claude-code");
            if is_claude && snap.bracketed_paste && snap.text().contains("READY") {
                break;
            }
            assert!(
                Instant::now() < daemon_ready_dl,
                "timed out waiting for direct daemon parse (claude={is_claude}, bp={}, text={:?})",
                snap.bracketed_paste,
                snap.text()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(direct_client);

        let stop = Arc::new(AtomicBool::new(false));
        let counting = Arc::new(AtomicBool::new(false));
        let write_user_count = Arc::new(AtomicUsize::new(0));
        let write_checked_count = Arc::new(AtomicUsize::new(0));
        let write_hcs_count = Arc::new(AtomicUsize::new(0));
        let listener = UnixListener::bind(&proxy_sock).expect("bind private proxy");
        listener.set_nonblocking(true).expect("nonblocking proxy");

        let real_bg = real.clone();
        let stop_bg = Arc::clone(&stop);
        let counting_bg = Arc::clone(&counting);
        let wu_bg = Arc::clone(&write_user_count);
        let wc_bg = Arc::clone(&write_checked_count);
        let hcs_bg = Arc::clone(&write_hcs_count);
        let proxy = std::thread::spawn(move || {
            let mut workers = Vec::new();
            let outer_deadline = Instant::now() + Duration::from_secs(15);
            while !stop_bg.load(Ordering::Acquire) && Instant::now() < outer_deadline {
                match listener.accept() {
                    Ok((client_s, _)) => {
                        let Ok(server_s) = UnixStream::connect(&real_bg) else {
                            break;
                        };
                        let _ = client_s.set_nonblocking(false);
                        let _ = server_s.set_nonblocking(false);
                        let _ = client_s.set_read_timeout(Some(Duration::from_millis(250)));
                        let _ = client_s.set_write_timeout(Some(Duration::from_secs(2)));
                        let _ = server_s.set_read_timeout(Some(Duration::from_millis(250)));
                        let _ = server_s.set_write_timeout(Some(Duration::from_secs(2)));
                        let stop_w = Arc::clone(&stop_bg);
                        let counting_w = Arc::clone(&counting_bg);
                        let wu_w = Arc::clone(&wu_bg);
                        let wc_w = Arc::clone(&wc_bg);
                        let hcs_w = Arc::clone(&hcs_bg);
                        workers.push(std::thread::spawn(move || {
                            let Ok(req_clone) = client_s.try_clone() else {
                                return;
                            };
                            let Ok(ans_clone) = server_s.try_clone() else {
                                return;
                            };
                            let mut requests = BufReader::new(req_clone);
                            let mut answers = BufReader::new(ans_clone);
                            let (mut client_w, mut server_w) = (client_s, server_s);
                            let (mut request, mut answer) = (String::new(), String::new());
                            while !stop_w.load(Ordering::Acquire) && Instant::now() < outer_deadline
                            {
                                request.clear();
                                answer.clear();
                                match requests.read_line(&mut request) {
                                    Ok(0) => return,
                                    Ok(_) => {}
                                    Err(e)
                                        if matches!(
                                            e.kind(),
                                            std::io::ErrorKind::WouldBlock
                                                | std::io::ErrorKind::TimedOut
                                        ) =>
                                    {
                                        continue;
                                    }
                                    Err(_) => return,
                                }
                                let op = serde_json::from_str::<serde_json::Value>(request.trim())
                                    .ok()
                                    .and_then(|v| v.get("op").and_then(|o| o.as_str()).map(str::to_owned));
                                let active = counting_w.load(Ordering::Acquire);
                                if active {
                                    match op.as_deref() {
                                        Some("write_user") => {
                                            wu_w.fetch_add(1, Ordering::SeqCst);
                                        }
                                        Some("write_checked_steps") => {
                                            wc_w.fetch_add(1, Ordering::SeqCst);
                                        }
                                        Some("write_human_command_steps") => {
                                            hcs_w.fetch_add(1, Ordering::SeqCst);
                                            match mode {
                                                HcsProxyMode::ErrorAfterAdvertise => {
                                                    let err = "{\"kind\":\"error\",\"message\":\"simulated human command failure\"}\n";
                                                    let _ = client_w.write_all(err.as_bytes());
                                                    let _ = client_w.flush();
                                                    continue;
                                                }
                                                HcsProxyMode::DisconnectAfterRead => {
                                                    return;
                                                }
                                                HcsProxyMode::HelloOmitted
                                                | HcsProxyMode::HelloFalse => {}
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                if server_w.write_all(request.as_bytes()).is_err() {
                                    return;
                                }
                                let got_answer = loop {
                                    if stop_w.load(Ordering::Acquire)
                                        || Instant::now() >= outer_deadline
                                    {
                                        return;
                                    }
                                    match answers.read_line(&mut answer) {
                                        Ok(0) => return,
                                        Ok(_) => break true,
                                        Err(e)
                                            if matches!(
                                                e.kind(),
                                                std::io::ErrorKind::WouldBlock
                                                    | std::io::ErrorKind::TimedOut
                                            ) =>
                                        {
                                            continue;
                                        }
                                        Err(_) => return,
                                    }
                                };
                                if !got_answer {
                                    return;
                                }
                                if op.as_deref() == Some("hello") {
                                    answer = rewrite_hello_hcs(&answer, mode);
                                }
                                if client_w.write_all(answer.as_bytes()).is_err() {
                                    return;
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            stop_bg.store(true, Ordering::Release);
            for w in workers {
                let _ = w.join();
            }
        });

        struct StopProxy {
            stop: Arc<AtomicBool>,
            handle: Option<std::thread::JoinHandle<()>>,
        }
        impl Drop for StopProxy {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Release);
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }
        let mut _proxy_guard = StopProxy {
            stop: Arc::clone(&stop),
            handle: Some(proxy),
        };

        let client = Arc::new(DaemonClient::connect(&proxy_sock).expect("connect proxy"));
        let readers = Readers::start(&client, || {}, |_| {}).expect("start readers");
        let tab = WindowTransport::attach(&client, &readers, &info, Arc::default(), Arc::default());
        tab.set_shown(true);
        let transport: Arc<dyn SessionTransport> = Arc::new(tab);
        let live = Live::from_transport(
            info.id,
            Arc::new(AtomicBool::new(true)),
            Arc::new(Mutex::new(PathBuf::from("/tmp"))),
            Arc::new(Mutex::new(None)),
            transport,
            Clipboard::memory(),
        );
        let ready_dl = Instant::now() + Duration::from_secs(5);
        let seen = loop {
            live.refresh();
            let snap = live.shown.borrow().snapshot.clone();
            let block = live
                .shown
                .borrow()
                .bang_blocks
                .iter()
                .find(|b| b.command == "echo run_ok")
                .cloned();
            if live.transport.is_current()
                && live.is_claude_code()
                && snap.bracketed_paste
                && snap.text().contains("READY")
            {
                if let Some(block) = block {
                    break SeenCommand {
                        screen: snap,
                        block,
                    };
                }
            }
            assert!(
                Instant::now() < ready_dl,
                "timed out waiting for proxy live ready (current={}, claude={}, bp={}, text={:?})",
                live.transport.is_current(),
                live.is_claude_code(),
                snap.bracketed_paste,
                snap.text()
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        let fresh = client
            .snapshot(info.id)
            .expect("fresh snapshot for seen verification");
        assert!(
            links::still_shown(&fresh, &seen.screen, &seen.block),
            "fresh snapshot must still show clicked echo run_ok block"
        );
        let seq_before = client
            .program_status(info.id)
            .expect("status before")
            .user_input_seq;

        counting.store(true, Ordering::Release);
        live.run_shown("echo run_ok", Some(&seen));
        let flushed_cmd = live
            .transport
            .flush(Instant::now() + Duration::from_secs(5));
        let hcs_after_cmd = write_hcs_count.load(Ordering::SeqCst);
        let wu_after_cmd = write_user_count.load(Ordering::SeqCst);
        let wc_after_cmd = write_checked_count.load(Ordering::SeqCst);
        let seq_after_cmd = client
            .program_status(info.id)
            .expect("status after cmd")
            .user_input_seq;
        let rx_after_cmd = read_logged_rx_bytes(&priv_dir.rx_log);

        let (flushed_key, rx_final, seq_after_key) = match mode {
            HcsProxyMode::HelloOmitted | HcsProxyMode::HelloFalse => {
                live.transport
                    .write_user(b"k")
                    .expect("ordinary key must still work after refused legacy run_shown");
                let fk = live
                    .transport
                    .flush(Instant::now() + Duration::from_secs(5));
                let dl = Instant::now() + Duration::from_secs(2);
                let got = loop {
                    let bytes = read_logged_rx_bytes(&priv_dir.rx_log);
                    if bytes.contains(&b'k') || Instant::now() >= dl {
                        break bytes;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                };
                let seq = client
                    .program_status(info.id)
                    .expect("status after key")
                    .user_input_seq;
                (fk, got, seq)
            }
            HcsProxyMode::ErrorAfterAdvertise | HcsProxyMode::DisconnectAfterRead => {
                (true, rx_after_cmd.clone(), seq_after_cmd)
            }
        };

        live.end();
        drop(live);
        drop(readers);
        drop(client);
        stop.store(true, Ordering::Release);
        if let Some(h) = _proxy_guard.handle.take() {
            let _ = h.join();
        }
        server.shutdown();

        assert!(flushed_cmd, "queue flush after run_shown must finish");
        assert!(flushed_key, "queue flush after ordinary key must finish");
        assert_eq!(wu_after_cmd, 0, "must never fall back to WriteUser");
        assert_eq!(wc_after_cmd, 0, "must never fall back to WriteCheckedSteps");
        assert!(
            rx_after_cmd.is_empty(),
            "no command bytes may reach PTY (got {rx_after_cmd:?})"
        );
        assert_eq!(
            seq_after_cmd, seq_before,
            "rejected/failed run_shown must not increment user_input_seq"
        );
        match mode {
            HcsProxyMode::HelloOmitted | HcsProxyMode::HelloFalse => {
                assert_eq!(
                    hcs_after_cmd, 0,
                    "unsupported daemon must never receive write_human_command_steps"
                );
                assert_eq!(
                    rx_final, b"k",
                    "existing connection must still deliver ordinary human key once"
                );
                assert_eq!(seq_after_key, seq_before + 1);
            }
            HcsProxyMode::ErrorAfterAdvertise | HcsProxyMode::DisconnectAfterRead => {
                assert_eq!(
                    hcs_after_cmd, 1,
                    "advertised daemon must receive write_human_command_steps exactly once without retry"
                );
            }
        }
    }

    #[test]
    fn run_shown_legacy_hello_omitted_refuses_without_writes_and_keeps_connection() {
        run_legacy_hcs_proxy_case("hcs-leg-omit", HcsProxyMode::HelloOmitted);
    }

    #[test]
    fn run_shown_legacy_hello_false_refuses_without_writes_and_keeps_connection() {
        run_legacy_hcs_proxy_case("hcs-leg-false", HcsProxyMode::HelloFalse);
    }

    #[test]
    fn run_shown_advertised_error_sends_once_with_no_fallback_or_retry() {
        run_legacy_hcs_proxy_case("hcs-adv-err", HcsProxyMode::ErrorAfterAdvertise);
    }

    #[test]
    fn run_shown_advertised_disconnect_sends_once_with_no_fallback_or_retry() {
        run_legacy_hcs_proxy_case("hcs-adv-disc", HcsProxyMode::DisconnectAfterRead);
    }

    struct HcsProxyGuard {
        stop: Arc<AtomicBool>,
        release_tx: mpsc::SyncSender<()>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl HcsProxyGuard {
        fn stop_and_join(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = self.release_tx.try_send(());
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    impl Drop for HcsProxyGuard {
        fn drop(&mut self) {
            self.stop_and_join();
        }
    }

    struct HcsQueueHarness {
        proxy_guard: HcsProxyGuard,
        server: crate::daemon::DaemonServer,
        priv_dir: PrivateRunShownDir,
        client: Arc<crate::daemon_client::DaemonClient>,
        readers: Arc<crate::window_transport::Readers>,
        tab: Arc<crate::window_transport::WindowTransport>,
        info: crate::daemon::SessionInfo,
        live: Rc<Live>,
        seen: SeenCommand,
        counting: Arc<AtomicBool>,
        drop_next_wu: Arc<AtomicBool>,
        drop_next_hcs_reply: Arc<AtomicBool>,
        wu_count: Arc<std::sync::atomic::AtomicUsize>,
        dropped_wu_count: Arc<std::sync::atomic::AtomicUsize>,
        dropped_hcs_reply_count: Arc<std::sync::atomic::AtomicUsize>,
        wc_count: Arc<std::sync::atomic::AtomicUsize>,
        hcs_count: Arc<std::sync::atomic::AtomicUsize>,
        entered_rx: Option<mpsc::Receiver<()>>,
        release_tx: Option<mpsc::SyncSender<()>>,
    }

    impl HcsQueueHarness {
        fn start(
            label: &str,
            expect_claude: bool,
            hello_mode: HcsProxyMode,
            pause_hello: bool,
        ) -> Self {
            use crate::daemon::{DaemonServer, SpawnSessionRequest};
            use crate::daemon_client::DaemonClient;
            use crate::window_transport::{Readers, WindowTransport};
            use std::io::{BufRead, BufReader, Write};
            use std::os::unix::net::{UnixListener, UnixStream};
            use std::sync::atomic::AtomicUsize;

            let priv_dir = PrivateRunShownDir::new(label);
            let real = priv_dir.dir.join("real.sock");
            let proxy_sock = priv_dir.dir.join("proxy.sock");
            let server = DaemonServer::start(&real).expect("start private daemon");

            let banner = if expect_claude {
                "\x1b]7501;app=claude-code:state=done\x07\x1b[?2004h  ! echo run_ok\r\nREADY\r\n"
            } else {
                "  ! echo run_ok\r\nREADY\r\n"
            };
            let py = r#"
import os, select, sys, termios, time
rx_path, banner = sys.argv[1:3]
fd = 0
attrs = termios.tcgetattr(fd)
attrs[0] &= ~(termios.ICRNL)
attrs[3] &= ~(termios.ECHO | termios.ICANON | termios.ISIG)
attrs[6][termios.VMIN] = 0
attrs[6][termios.VTIME] = 0
termios.tcsetattr(fd, termios.TCSANOW, attrs)
t0 = time.monotonic()
os.write(1, banner.encode("utf-8"))
deadline = t0 + 10.0
while time.monotonic() < deadline:
    r, _, _ = select.select([fd], [], [], 0.02)
    if r:
        chunk = os.read(fd, 4096)
        if not chunk:
            break
        ms = int((time.monotonic() - t0) * 1000)
        with open(rx_path, "a") as f:
            f.write(f"{ms}:{chunk.hex()}\n")
"#;
            let mut opts = SpawnOptions::new("/bin/sh", "/tmp")
                .args([
                    "-c",
                    "set -m; /usr/bin/python3 -I -B -u -c \"$1\" \"$2\" \"$3\"; rc=$?; exit $rc",
                    "rusterm-shell",
                    py,
                    priv_dir.rx_log.to_str().expect("utf8 rx_log path"),
                    banner,
                ])
                .env("PATH", "/usr/bin:/bin")
                .size(120, 12);
            opts.alone();
            let info = server
                .state()
                .spawn_session(SpawnSessionRequest::from_options("ws".into(), opts, false))
                .expect("spawn queue harness responder");

            let direct_client = DaemonClient::connect(&real).expect("connect direct daemon");
            let daemon_ready_dl = Instant::now() + Duration::from_secs(5);
            loop {
                let snap = direct_client
                    .snapshot(info.id)
                    .expect("poll daemon snapshot");
                let st = direct_client
                    .program_status(info.id)
                    .expect("poll daemon status");
                let app = st.status.as_ref().and_then(|s| s.app.as_deref());
                let mode_ok = if expect_claude {
                    app == Some("claude-code") && snap.bracketed_paste
                } else {
                    app.is_none() && !snap.bracketed_paste
                };
                if mode_ok && snap.text().contains("READY") {
                    break;
                }
                assert!(
                    Instant::now() < daemon_ready_dl,
                    "timed out waiting for direct daemon parse (app={app:?}, bp={}, text={:?})",
                    snap.bracketed_paste,
                    snap.text()
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            drop(direct_client);

            let stop = Arc::new(AtomicBool::new(false));
            let counting = Arc::new(AtomicBool::new(false));
            let drop_next_wu = Arc::new(AtomicBool::new(false));
            let drop_next_hcs_reply = Arc::new(AtomicBool::new(false));
            let wu_count = Arc::new(AtomicUsize::new(0));
            let dropped_wu_count = Arc::new(AtomicUsize::new(0));
            let dropped_hcs_reply_count = Arc::new(AtomicUsize::new(0));
            let wc_count = Arc::new(AtomicUsize::new(0));
            let hcs_count = Arc::new(AtomicUsize::new(0));
            let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
            let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
            let release_rx = Arc::new(Mutex::new(Some(release_rx)));
            let paused_once = Arc::new(AtomicBool::new(false));

            let listener = UnixListener::bind(&proxy_sock).expect("bind private proxy");
            listener.set_nonblocking(true).expect("nonblocking proxy");

            let real_bg = real.clone();
            let stop_bg = Arc::clone(&stop);
            let counting_bg = Arc::clone(&counting);
            let drop_wu_bg = Arc::clone(&drop_next_wu);
            let drop_hcs_reply_bg = Arc::clone(&drop_next_hcs_reply);
            let wu_bg = Arc::clone(&wu_count);
            let dropped_wu_bg = Arc::clone(&dropped_wu_count);
            let dropped_hcs_reply_bg = Arc::clone(&dropped_hcs_reply_count);
            let wc_bg = Arc::clone(&wc_count);
            let hcs_bg = Arc::clone(&hcs_count);
            let entered_bg = entered_tx;
            let release_bg = Arc::clone(&release_rx);
            let paused_bg = Arc::clone(&paused_once);
            let proxy = std::thread::spawn(move || {
                let mut workers = Vec::new();
                let outer_deadline = Instant::now() + Duration::from_secs(15);
                while !stop_bg.load(Ordering::Acquire) && Instant::now() < outer_deadline {
                    match listener.accept() {
                        Ok((client_s, _)) => {
                            let Ok(server_s) = UnixStream::connect(&real_bg) else {
                                break;
                            };
                            let _ = client_s.set_nonblocking(false);
                            let _ = server_s.set_nonblocking(false);
                            let _ = client_s.set_read_timeout(Some(Duration::from_millis(250)));
                            let _ = client_s.set_write_timeout(Some(Duration::from_secs(2)));
                            let _ = server_s.set_read_timeout(Some(Duration::from_millis(250)));
                            let _ = server_s.set_write_timeout(Some(Duration::from_secs(2)));
                            let stop_w = Arc::clone(&stop_bg);
                            let counting_w = Arc::clone(&counting_bg);
                            let drop_wu_w = Arc::clone(&drop_wu_bg);
                            let drop_hcs_reply_w = Arc::clone(&drop_hcs_reply_bg);
                            let wu_w = Arc::clone(&wu_bg);
                            let dropped_wu_w = Arc::clone(&dropped_wu_bg);
                            let dropped_hcs_reply_w = Arc::clone(&dropped_hcs_reply_bg);
                            let wc_w = Arc::clone(&wc_bg);
                            let hcs_w = Arc::clone(&hcs_bg);
                            let entered_w = entered_bg.clone();
                            let release_w = Arc::clone(&release_bg);
                            let paused_w = Arc::clone(&paused_bg);
                            workers.push(std::thread::spawn(move || {
                                let Ok(req_clone) = client_s.try_clone() else {
                                    return;
                                };
                                let Ok(ans_clone) = server_s.try_clone() else {
                                    return;
                                };
                                let mut requests = BufReader::new(req_clone);
                                let mut answers = BufReader::new(ans_clone);
                                let (mut client_w, mut server_w) = (client_s, server_s);
                                let (mut request, mut answer) = (String::new(), String::new());
                                while !stop_w.load(Ordering::Acquire)
                                    && Instant::now() < outer_deadline
                                {
                                    request.clear();
                                    answer.clear();
                                    match requests.read_line(&mut request) {
                                        Ok(0) => return,
                                        Ok(_) => {}
                                        Err(e)
                                            if matches!(
                                                e.kind(),
                                                std::io::ErrorKind::WouldBlock
                                                    | std::io::ErrorKind::TimedOut
                                            ) =>
                                        {
                                            continue;
                                        }
                                        Err(_) => return,
                                    }
                                    let op =
                                        serde_json::from_str::<serde_json::Value>(request.trim())
                                            .ok()
                                            .and_then(|v| {
                                                v.get("op")
                                                    .and_then(|o| o.as_str())
                                                    .map(str::to_owned)
                                            });
                                    let active = counting_w.load(Ordering::Acquire);
                                    if active {
                                        match op.as_deref() {
                                            Some("hello") if pause_hello => {
                                                if !paused_w.swap(true, Ordering::AcqRel) {
                                                    let _ = entered_w.try_send(());
                                                    let rx = release_w
                                                        .lock()
                                                        .unwrap_or_else(PoisonError::into_inner)
                                                        .take();
                                                    if let Some(rx) = rx {
                                                        let _ =
                                                            rx.recv_timeout(Duration::from_secs(5));
                                                    }
                                                    if stop_w.load(Ordering::Acquire) {
                                                        return;
                                                    }
                                                }
                                            }
                                            Some("write_user") => {
                                                if drop_wu_w.swap(false, Ordering::AcqRel) {
                                                    dropped_wu_w.fetch_add(1, Ordering::SeqCst);
                                                    return;
                                                }
                                                wu_w.fetch_add(1, Ordering::SeqCst);
                                            }
                                            Some("write_checked_steps") => {
                                                wc_w.fetch_add(1, Ordering::SeqCst);
                                            }
                                            Some("write_human_command_steps") => {
                                                hcs_w.fetch_add(1, Ordering::SeqCst);
                                            }
                                            _ => {}
                                        }
                                    }
                                    if server_w.write_all(request.as_bytes()).is_err() {
                                        return;
                                    }
                                    let got_answer = loop {
                                        if stop_w.load(Ordering::Acquire)
                                            || Instant::now() >= outer_deadline
                                        {
                                            return;
                                        }
                                        match answers.read_line(&mut answer) {
                                            Ok(0) => return,
                                            Ok(_) => break true,
                                            Err(e)
                                                if matches!(
                                                    e.kind(),
                                                    std::io::ErrorKind::WouldBlock
                                                        | std::io::ErrorKind::TimedOut
                                                ) =>
                                            {
                                                continue;
                                            }
                                            Err(_) => return,
                                        }
                                    };
                                    if !got_answer {
                                        return;
                                    }
                                    if op.as_deref() == Some("hello") {
                                        answer = rewrite_hello_hcs(&answer, hello_mode);
                                    }
                                    if active
                                        && op.as_deref() == Some("write_human_command_steps")
                                        && drop_hcs_reply_w.swap(false, Ordering::AcqRel)
                                    {
                                        if answer.contains(r#""kind":"ok""#) {
                                            dropped_hcs_reply_w.fetch_add(1, Ordering::SeqCst);
                                        }
                                        return;
                                    }
                                    if client_w.write_all(answer.as_bytes()).is_err() {
                                        return;
                                    }
                                }
                            }));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
                stop_bg.store(true, Ordering::Release);
                for w in workers {
                    let _ = w.join();
                }
            });

            let proxy_guard = HcsProxyGuard {
                stop: Arc::clone(&stop),
                release_tx: release_tx.clone(),
                handle: Some(proxy),
            };

            let client = Arc::new(DaemonClient::connect(&proxy_sock).expect("connect proxy"));
            let readers = Readers::start(&client, || {}, |_| {}).expect("start readers");
            let tab = Arc::new(WindowTransport::attach(
                &client,
                &readers,
                &info,
                Arc::default(),
                Arc::default(),
            ));
            tab.set_shown(true);
            let transport: Arc<dyn SessionTransport> =
                Arc::clone(&tab) as Arc<dyn SessionTransport>;
            let live = Live::from_transport(
                info.id,
                Arc::new(AtomicBool::new(true)),
                Arc::new(Mutex::new(PathBuf::from("/tmp"))),
                Arc::new(Mutex::new(None)),
                transport,
                Clipboard::memory(),
            );
            let ready_dl = Instant::now() + Duration::from_secs(5);
            let seen = loop {
                live.refresh();
                let snap = live.shown.borrow().snapshot.clone();
                let block = live
                    .shown
                    .borrow()
                    .bang_blocks
                    .iter()
                    .find(|b| b.command == "echo run_ok")
                    .cloned();
                let mode_ok = if expect_claude {
                    live.is_claude_code() && snap.bracketed_paste
                } else {
                    !live.is_claude_code() && !snap.bracketed_paste
                };
                if live.transport.is_current() && mode_ok && snap.text().contains("READY") {
                    if let Some(block) = block {
                        break SeenCommand {
                            screen: snap,
                            block,
                        };
                    }
                }
                assert!(
                    Instant::now() < ready_dl,
                    "timed out waiting for queue harness live ready (current={}, mode_ok={mode_ok}, text={:?})",
                    live.transport.is_current(),
                    snap.text()
                );
                std::thread::sleep(Duration::from_millis(10));
            };
            let fresh = client
                .snapshot(info.id)
                .expect("fresh snapshot for seen verification");
            assert!(
                links::still_shown(&fresh, &seen.screen, &seen.block),
                "fresh snapshot must still show clicked echo run_ok block"
            );

            Self {
                proxy_guard,
                server,
                priv_dir,
                client,
                readers,
                tab,
                info,
                live,
                seen,
                counting,
                drop_next_wu,
                drop_next_hcs_reply,
                wu_count,
                dropped_wu_count,
                dropped_hcs_reply_count,
                wc_count,
                hcs_count,
                entered_rx: Some(entered_rx),
                release_tx: Some(release_tx),
            }
        }

        fn shutdown(mut self) {
            if let Some(tx) = self.release_tx.take() {
                let _ = tx.try_send(());
            }
            self.live.end();
            drop(self.live);
            drop(self.tab);
            drop(self.readers);
            drop(self.client);
            self.proxy_guard.stop_and_join();
            self.server.shutdown();
        }
    }

    #[test]
    fn run_shown_refused_legacy_keeps_already_queued_ordinary_key() {
        let mut h = HcsQueueHarness::start("hcs-q-leg-keep", true, HcsProxyMode::HelloFalse, true);
        let seq_before = h
            .client
            .program_status(h.info.id)
            .expect("status before")
            .user_input_seq;
        h.counting.store(true, Ordering::Release);
        h.live.run_shown("echo run_ok", Some(&h.seen));

        let entered = h
            .entered_rx
            .take()
            .expect("entered_rx")
            .recv_timeout(Duration::from_secs(3));
        assert!(entered.is_ok(), "proxy must pause pre-dispatch Hello");
        // Enqueue an ordinary human key while the command is still in flight.
        h.live
            .transport
            .write_user(b"k")
            .expect("enqueue ordinary key behind run_shown");
        h.release_tx
            .take()
            .expect("release_tx")
            .send(())
            .expect("release hello");

        let flushed = h
            .live
            .transport
            .flush(Instant::now() + Duration::from_secs(5));
        let dl = Instant::now() + Duration::from_secs(2);
        let rx_final = loop {
            let bytes = read_logged_rx_bytes(&h.priv_dir.rx_log);
            if bytes.contains(&b'k') || Instant::now() >= dl {
                break bytes;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let seq_after = h
            .client
            .program_status(h.info.id)
            .expect("status after")
            .user_input_seq;
        let hcs_count = h.hcs_count.load(Ordering::SeqCst);
        let wc_count = h.wc_count.load(Ordering::SeqCst);
        h.shutdown();

        assert!(flushed, "queue flush must complete");
        assert_eq!(hcs_count, 0, "legacy daemon must not receive HCS opcode");
        assert_eq!(wc_count, 0, "must never fall back to WriteCheckedSteps");
        assert_eq!(
            rx_final, b"k",
            "refusing legacy run_shown must NOT drop already-queued ordinary key 'k'"
        );
        assert_eq!(seq_after, seq_before + 1);
    }

    #[test]
    fn run_shown_busy_refusal_keeps_already_queued_ordinary_key() {
        let mut h = HcsQueueHarness::start(
            "hcs-q-busy-keep",
            true,
            HcsProxyMode::ErrorAfterAdvertise,
            true,
        );
        let guard = h
            .server
            .state()
            .try_acquire_loop_delivery_lock(h.info.id)
            .expect("acquire loop delivery lock");
        let seq_before = h
            .client
            .program_status(h.info.id)
            .expect("status before")
            .user_input_seq;
        h.counting.store(true, Ordering::Release);
        h.live.run_shown("echo run_ok", Some(&h.seen));

        let entered = h
            .entered_rx
            .take()
            .expect("entered_rx")
            .recv_timeout(Duration::from_secs(3));
        assert!(entered.is_ok(), "proxy must pause pre-dispatch Hello");
        h.live
            .transport
            .write_user(b"k")
            .expect("enqueue ordinary key behind busy run_shown");
        h.release_tx
            .take()
            .expect("release_tx")
            .send(())
            .expect("release hello");

        let flushed = h
            .live
            .transport
            .flush(Instant::now() + Duration::from_secs(5));
        let rx_while_locked = read_logged_rx_bytes(&h.priv_dir.rx_log);
        drop(guard);

        let dl = Instant::now() + Duration::from_secs(2);
        let rx_final = loop {
            let bytes = read_logged_rx_bytes(&h.priv_dir.rx_log);
            if bytes.contains(&b'k') || Instant::now() >= dl {
                break bytes;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let seq_after = h
            .client
            .program_status(h.info.id)
            .expect("status after")
            .user_input_seq;
        let hcs_count = h.hcs_count.load(Ordering::SeqCst);
        let wc_count = h.wc_count.load(Ordering::SeqCst);
        h.shutdown();

        assert!(flushed, "queue flush must complete");
        assert!(
            rx_while_locked.is_empty(),
            "zero bytes may reach PTY while loop lock is held"
        );
        assert_eq!(hcs_count, 1, "busy run_shown must send HCS exactly once");
        assert_eq!(wc_count, 0, "must never fall back to WriteCheckedSteps");
        assert_eq!(
            rx_final, b"k",
            "busy run_shown refusal must NOT drop already-queued ordinary key 'k'"
        );
        assert_eq!(seq_after, seq_before + 1);
    }

    #[test]
    fn run_shown_dropped_during_hello_dispatches_nothing() {
        let mut h = HcsQueueHarness::start(
            "hcs-q-drop-hello",
            true,
            HcsProxyMode::ErrorAfterAdvertise,
            true,
        );
        let seq_before = h
            .client
            .program_status(h.info.id)
            .expect("status before")
            .user_input_seq;
        h.counting.store(true, Ordering::Release);
        h.live.run_shown("echo run_ok", Some(&h.seen));

        let entered = h
            .entered_rx
            .take()
            .expect("entered_rx")
            .recv_timeout(Duration::from_secs(3));
        assert!(entered.is_ok(), "proxy must pause pre-dispatch Hello");
        h.live.transport.drop_input();
        h.release_tx
            .take()
            .expect("release_tx")
            .send(())
            .expect("release hello");

        let flushed_cmd = h
            .live
            .transport
            .flush(Instant::now() + Duration::from_secs(5));
        let hcs_after_cmd = h.hcs_count.load(Ordering::SeqCst);
        let wu_after_cmd = h.wu_count.load(Ordering::SeqCst);
        let wc_after_cmd = h.wc_count.load(Ordering::SeqCst);
        let rx_after_cmd = read_logged_rx_bytes(&h.priv_dir.rx_log);
        let seq_after_cmd = h
            .client
            .program_status(h.info.id)
            .expect("status after cmd")
            .user_input_seq;

        // Fresh ordinary input after drop must still succeed once.
        h.live
            .transport
            .write_user(b"k")
            .expect("ordinary key after drop");
        let flushed_key = h
            .live
            .transport
            .flush(Instant::now() + Duration::from_secs(5));
        let dl = Instant::now() + Duration::from_secs(2);
        let rx_final = loop {
            let bytes = read_logged_rx_bytes(&h.priv_dir.rx_log);
            if bytes.contains(&b'k') || Instant::now() >= dl {
                break bytes;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let seq_after_key = h
            .client
            .program_status(h.info.id)
            .expect("status after key")
            .user_input_seq;
        h.shutdown();

        assert!(
            flushed_cmd,
            "queue flush after cancelled command must finish"
        );
        assert!(flushed_key, "queue flush after ordinary key must finish");
        assert_eq!(
            hcs_after_cmd, 0,
            "command cancelled during pre-dispatch Hello must not dispatch HCS opcode"
        );
        assert_eq!(wu_after_cmd, 0, "must never fall back to WriteUser");
        assert_eq!(wc_after_cmd, 0, "must never fall back to WriteCheckedSteps");
        assert!(rx_after_cmd.is_empty());
        assert_eq!(seq_after_cmd, seq_before);
        assert_eq!(rx_final, b"k");
        assert_eq!(seq_after_key, seq_before + 1);
    }

    #[test]
    fn run_shown_clears_prior_half_written_after_submit() {
        let h = HcsQueueHarness::start(
            "hcs-q-half-clear",
            true,
            HcsProxyMode::ErrorAfterAdvertise,
            false,
        );
        let seq_before = h
            .client
            .program_status(h.info.id)
            .expect("status before")
            .user_input_seq;
        h.live
            .transport
            .write_user(b"abc")
            .expect("send half-written draft");
        let flushed_draft = h
            .live
            .transport
            .flush(Instant::now() + Duration::from_secs(5));
        let half_before = h.tab.half_written_for_test();
        let seq_after_draft = h
            .client
            .program_status(h.info.id)
            .expect("status after draft")
            .user_input_seq;

        h.counting.store(true, Ordering::Release);
        let expected = b"abc!\x1b[200~echo run_ok\x1b[201~\r";
        h.live.run_shown("echo run_ok", Some(&h.seen));
        let flushed_cmd = h
            .live
            .transport
            .flush(Instant::now() + Duration::from_secs(5));
        let dl = Instant::now() + Duration::from_secs(2);
        let rx_final = loop {
            let bytes = read_logged_rx_bytes(&h.priv_dir.rx_log);
            if bytes.len() >= expected.len() || Instant::now() >= dl {
                break bytes;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let half_after = h.tab.half_written_for_test();
        let seq_after = h
            .client
            .program_status(h.info.id)
            .expect("status after cmd")
            .user_input_seq;
        h.shutdown();

        assert!(flushed_draft && flushed_cmd);
        assert!(half_before, "ordinary draft must set half_written=true");
        assert_eq!(seq_after_draft, seq_before + 1);
        assert_eq!(rx_final, expected);
        assert_eq!(seq_after, seq_before + 4);
        assert!(
            !half_after,
            "submitted run_shown CR must clear WindowTransport half_written to false"
        );
    }

    #[test]
    fn run_shown_plain_advances_counted_so_dropped_next_key_retries_once() {
        let h = HcsQueueHarness::start(
            "hcs-q-stale-seq",
            false,
            HcsProxyMode::ErrorAfterAdvertise,
            false,
        );
        let seq_before = h
            .client
            .program_status(h.info.id)
            .expect("status before")
            .user_input_seq;
        h.counting.store(true, Ordering::Release);
        let cmd_expected = b"echo run_ok\r";
        h.live.run_shown("echo run_ok", Some(&h.seen));
        let flushed_cmd = h
            .live
            .transport
            .flush(Instant::now() + Duration::from_secs(5));
        let cmd_dl = Instant::now() + Duration::from_secs(2);
        while read_logged_rx_bytes(&h.priv_dir.rx_log).len() < cmd_expected.len()
            && Instant::now() < cmd_dl
        {
            std::thread::sleep(Duration::from_millis(10));
        }

        // Next ordinary WriteUser disconnects in proxy before forwarding.
        h.drop_next_wu.store(true, Ordering::Release);
        h.live
            .transport
            .write_user(b"k")
            .expect("queue ordinary key after plain run_shown");
        let flushed_key = h
            .live
            .transport
            .flush(Instant::now() + Duration::from_secs(5));
        let key_dl = Instant::now() + Duration::from_secs(2);
        let rx_final = loop {
            let bytes = read_logged_rx_bytes(&h.priv_dir.rx_log);
            if bytes.len() > cmd_expected.len() || Instant::now() >= key_dl {
                break bytes;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let seq_after = h
            .client
            .program_status(h.info.id)
            .expect("status after key")
            .user_input_seq;
        let hcs_count = h.hcs_count.load(Ordering::SeqCst);
        let dropped_wu_count = h.dropped_wu_count.load(Ordering::SeqCst);
        h.shutdown();

        assert!(flushed_cmd && flushed_key);
        assert_eq!(hcs_count, 1, "successful plain HCS must never retry");
        assert_eq!(
            dropped_wu_count, 1,
            "proxy must have intercepted and dropped the first WriteUser"
        );
        let mut expected = cmd_expected.to_vec();
        expected.push(b'k');
        assert_eq!(
            rx_final, expected,
            "stale Course::counted must not falsely acknowledge dropped ordinary key 'k'"
        );
        assert_eq!(seq_after, seq_before + 2);
    }

    #[test]
    fn run_shown_plain_lost_reply_clears_counted_and_retries_next_key_once() {
        let h = HcsQueueHarness::start(
            "hcs-q-lost-reply",
            false,
            HcsProxyMode::ErrorAfterAdvertise,
            false,
        );
        let seq_before = h
            .client
            .program_status(h.info.id)
            .expect("status before")
            .user_input_seq;
        h.counting.store(true, Ordering::Release);
        h.drop_next_hcs_reply.store(true, Ordering::Release);
        let cmd_expected = b"echo run_ok\r";
        h.live.run_shown("echo run_ok", Some(&h.seen));
        let flushed_cmd = h
            .live
            .transport
            .flush(Instant::now() + Duration::from_secs(5));
        let flushed_at = Instant::now();
        // Immediately queue a fresh ordinary key within the same Queue worker LINGER window
        // while dropping the first WriteUser before forwarding.
        h.drop_next_wu.store(true, Ordering::Release);
        h.live
            .transport
            .write_user(b"k")
            .expect("queue fresh ordinary key after lost HCS reply");
        let queued_within_linger = flushed_at.elapsed() < Duration::from_millis(500);
        let flushed_key = h
            .live
            .transport
            .flush(Instant::now() + Duration::from_secs(5));
        let key_dl = Instant::now() + Duration::from_secs(2);
        let rx_final = loop {
            let bytes = read_logged_rx_bytes(&h.priv_dir.rx_log);
            if bytes.len() > cmd_expected.len() || Instant::now() >= key_dl {
                break bytes;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let seq_after = h
            .client
            .program_status(h.info.id)
            .expect("status after key")
            .user_input_seq;
        let hcs_count = h.hcs_count.load(Ordering::SeqCst);
        let dropped_hcs_reply = h.dropped_hcs_reply_count.load(Ordering::SeqCst);
        let dropped_wu = h.dropped_wu_count.load(Ordering::SeqCst);
        h.shutdown();

        assert!(flushed_cmd && flushed_key);
        assert!(
            queued_within_linger,
            "fresh key must be queued well before LINGER expires"
        );
        assert_eq!(hcs_count, 1, "uncertain HCS must never be retried");
        assert_eq!(
            dropped_hcs_reply, 1,
            "proxy must have seen real kind:ok before dropping the HCS reply"
        );
        assert_eq!(
            dropped_wu, 1,
            "proxy must have dropped the first WriteUser before forwarding"
        );
        let mut expected = cmd_expected.to_vec();
        expected.push(b'k');
        assert_eq!(
            rx_final, expected,
            "lost HCS reply must clear Course::counted so dropped ordinary key 'k' retries once"
        );
        assert_eq!(seq_after, seq_before + 2);
    }

    #[test]
    fn run_shown_claude_records_last_keys_after_submit() {
        let h = HcsQueueHarness::start(
            "hcs-q-last-keys",
            true,
            HcsProxyMode::ErrorAfterAdvertise,
            false,
        );
        let drawn_before = h.tab.last_keys_drawn_for_test("");
        let seq_before = h
            .client
            .program_status(h.info.id)
            .expect("status before")
            .user_input_seq;
        h.counting.store(true, Ordering::Release);
        let expected = b"!\x1b[200~echo run_ok\x1b[201~\r";
        h.live.run_shown("echo run_ok", Some(&h.seen));
        let flushed = h
            .live
            .transport
            .flush(Instant::now() + Duration::from_secs(5));
        let dl = Instant::now() + Duration::from_secs(2);
        let rx_final = loop {
            let bytes = read_logged_rx_bytes(&h.priv_dir.rx_log);
            if bytes.len() >= expected.len() || Instant::now() >= dl {
                break bytes;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let seq_after = h
            .client
            .program_status(h.info.id)
            .expect("status after cmd")
            .user_input_seq;
        let drawn_after = h.tab.last_keys_drawn_for_test("");
        h.shutdown();

        assert!(flushed);
        assert_eq!(
            drawn_before,
            crate::last_keys::Drawn::Yes,
            "empty LastKeys must start as Drawn::Yes"
        );
        assert_eq!(rx_final, expected);
        assert_eq!(seq_after, seq_before + 3);
        assert_eq!(
            drawn_after,
            crate::last_keys::Drawn::NoProof,
            "confirmed Claude run_shown steps must update LastKeys so drawn(\"\") yields NoProof"
        );
    }
}
