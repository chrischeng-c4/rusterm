//! The window with a running program, for the tests: `/bin/sh` with fixed
//! commands, in the `Harness` of Weave, which drives the Surface runtime.
//! No window is opened.

// Each test binary uses its own part of this.
#![allow(dead_code)]

pub mod fake_agy;
pub mod fake_claude;
pub mod fake_codex;
pub mod held;
pub mod home;
pub mod slow_app;
pub mod slow_daemon;
pub mod start_host;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::terminal::SpawnOptions;
use rusterm::{Launch, Reading};
use surface::{CellGrid, ExtendedPaintOp, Rect, TextMeasurer};
use surface_app::{
    Event, ImeEvent, Key, KeyPress, Modifiers, PointerButton, PointerInput, PointerPhase, Runtime,
};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;
use weave_desktop::WeaveApp;

/// The longest any wait takes before its test fails.
pub const PATIENCE: Duration = Duration::from_secs(20);

/// Who took a key press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Routed {
    /// The field composes, so the input method owns the key.
    Composing,
    /// The handler of the focused node.
    Handler,
    /// A shortcut of the app.
    Shortcut,
    /// None of them: the key is for the field.
    Field,
}

/// The window in the [`Harness`] of Weave. Its cells are 8 by 16 pixels.
pub struct Window {
    harness: Harness,
    pub clipboard: Clipboard,
}

impl Window {
    pub fn open(shell: Result<SpawnOptions, String>) -> Self {
        Self::launching(move || {
            shell.clone().map(|options| Launch {
                options,
                fallback: false,
            })
        })
    }

    /// A window whose tabs run these scripts, in the order they are opened.
    /// The last one serves all further tabs.
    pub fn tabs(scripts: &[&str]) -> Self {
        let options: Vec<SpawnOptions> = scripts.iter().map(|script| sh(script)).collect();
        let next = AtomicUsize::new(0);
        Self::launching(move || {
            let index = next.fetch_add(1, Ordering::Relaxed).min(options.len() - 1);
            Ok(Launch {
                options: options[index].clone(),
                fallback: false,
            })
        })
    }

    /// Like [`Window::tabs`] with an explicit soft-close `undo_grace`.
    pub fn tabs_with_undo_grace(scripts: &[&str], undo_grace: Duration) -> Self {
        let options: Vec<SpawnOptions> = scripts.iter().map(|script| sh(script)).collect();
        let next = AtomicUsize::new(0);
        Self::launching_with_undo_grace(
            move || {
                let index = next.fetch_add(1, Ordering::Relaxed).min(options.len() - 1);
                Ok(Launch {
                    options: options[index].clone(),
                    fallback: false,
                })
            },
            undo_grace,
        )
    }

    pub fn launching(launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static) -> Self {
        let clipboard = Clipboard::memory();
        let held = clipboard.clone();
        let harness = Harness::open(1000., 600., move |wake| {
            rusterm::live_app(move || wake.wake(), launch, held)
        });
        Self { harness, clipboard }
    }

    /// Like [`Window::launching`] with an explicit soft-close `undo_grace`.
    pub fn launching_with_undo_grace(
        launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
        undo_grace: Duration,
    ) -> Self {
        let clipboard = Clipboard::memory();
        let held = clipboard.clone();
        let harness = Harness::open(1000., 600., move |wake| {
            rusterm::live_app_with_undo_grace(
                move || wake.wake(),
                launch,
                held,
                None,
                None,
                undo_grace,
            )
        });
        Self { harness, clipboard }
    }

    /// A window that keeps its workspaces in `file`.
    pub fn keeping(
        launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
        file: PathBuf,
    ) -> Self {
        let clipboard = Clipboard::memory();
        let held = clipboard.clone();
        let harness = Harness::open(1000., 600., move |wake| {
            rusterm::live_app_at(move || wake.wake(), launch, held, file)
        });
        Self { harness, clipboard }
    }

    /// Like [`Window::keeping`] with an explicit soft-close `undo_grace`.
    pub fn keeping_with_undo_grace(
        launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
        file: PathBuf,
        undo_grace: Duration,
    ) -> Self {
        let clipboard = Clipboard::memory();
        let held = clipboard.clone();
        let harness = Harness::open(1000., 600., move |wake| {
            rusterm::live_app_with_undo_grace(
                move || wake.wake(),
                launch,
                held,
                Some(file),
                None,
                undo_grace,
            )
        });
        Self { harness, clipboard }
    }

    /// [`Window::launching`] with a say before the dialog reads a folder.
    pub fn reading(
        launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
        before_read: impl Fn(Reading, &str) + Send + Sync + 'static,
    ) -> Self {
        let clipboard = Clipboard::memory();
        let held = clipboard.clone();
        let harness = Harness::open(1000., 600., move |wake| {
            rusterm::live_app_reading(move || wake.wake(), launch, held, before_read)
        });
        Self { harness, clipboard }
    }

    pub fn sh(script: &str) -> Self {
        Self::open(Ok(sh(script)))
    }

    pub fn runtime(&self) -> &Runtime<WeaveApp> {
        self.harness.runtime()
    }

    pub fn runtime_mut(&mut self) -> &mut Runtime<WeaveApp> {
        self.harness.runtime_mut()
    }

    /// Changes the size of the window for good: later wakes draw at it too.
    pub fn resize(&mut self, width: f32, height: f32) {
        self.harness.resize(width, height);
    }

    /// Opens the Inspector in a window with room for it: the program of a tab
    /// and what it reports are there.
    pub fn inspect(&mut self) {
        self.resize(1280., 800.);
        self.press("inspector-toggle-btn");
    }

    pub fn has(&self, id: &str) -> bool {
        self.runtime().dom().by_id(id).is_some()
    }

    pub fn name(&self, id: &str) -> String {
        let dom = self.runtime().dom();
        let node = dom
            .by_id(id)
            .unwrap_or_else(|| panic!("no node {id} is shown"));
        dom.get(node).unwrap().name().to_owned()
    }

    /// Every text in the window, one on each line.
    pub fn texts(&self) -> String {
        let dom = self.runtime().dom();
        let mut left = vec![dom.by_id("window").unwrap()];
        let mut texts = String::new();
        while let Some(node) = left.pop() {
            texts.push_str(dom.get(node).unwrap().name());
            texts.push('\n');
            left.extend(dom.children(node));
        }
        texts
    }

    /// Takes wakes until `done`.
    pub fn wait(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !done(self) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(self.harness.take_wake(left), "no {what}:\n{}", self.texts());
        }
    }

    /// Takes the wakes of the next `span` and counts them.
    pub fn wakes_within(&mut self, span: Duration) -> usize {
        let deadline = Instant::now() + span;
        let mut wakes = 0;
        while self
            .harness
            .take_wake(deadline.saturating_duration_since(Instant::now()))
            && Instant::now() < deadline
        {
            wakes += 1;
        }
        wakes
    }

    /// Takes wakes until none has come for `quiet`.
    pub fn settle(&mut self, quiet: Duration) {
        self.harness.settle(quiet, PATIENCE);
    }

    /// No wake comes for `span`.
    pub fn assert_quiet(&mut self, span: Duration, why: &str) {
        self.harness.assert_quiet(span, why);
    }

    pub fn press(&mut self, id: &str) {
        self.runtime_mut().activate(id).unwrap();
        self.draw();
        self.draw();
    }

    pub fn chord(&mut self, letter: &str) {
        let meta = Modifiers {
            meta: true,
            ..Modifiers::default()
        };
        assert_eq!(
            self.key(Key::Character(letter.into()), meta),
            Routed::Shortcut
        );
        self.draw();
        self.draw();
    }

    pub fn chord_shift(&mut self, letter: &str) {
        let meta_shift = Modifiers {
            meta: true,
            shift: true,
            ..Modifiers::default()
        };
        assert_eq!(
            self.key(Key::Character(letter.into()), meta_shift),
            Routed::Shortcut
        );
        self.draw();
        self.draw();
    }

    pub fn draw(&mut self) {
        self.harness.draw();
    }

    /// Draws at another size of the window. The harness keeps the size it
    /// was opened with and draws at that size after a wake, so a test of a
    /// resize draws with this and takes no wake through the harness.
    pub fn draw_at(&mut self, width: f32, height: f32) {
        // The first layout fits the grid; the second shows the new size.
        for _ in 0..2 {
            self.runtime_mut()
                .render_extended(width, height, &mut Metrics)
                .expect("the view is valid");
        }
    }

    /// The same as [`Window::until`] for a window of another size. It asks
    /// the runtime for new output without waiting for a wake.
    pub fn see_at(&mut self, (width, height): (f32, f32), text: &str) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            self.runtime_mut().wake().expect("the view is valid");
            self.draw_at(width, height);
            let grid = self.grid();
            if grid.text().contains(text) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "no {text}; screen:\n{}",
                grid.text()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn grid(&self) -> CellGrid {
        self.grid_of(0)
    }

    pub fn grid_of(&self, session: u64) -> CellGrid {
        let dom = self.runtime().dom();
        let id = dom
            .by_id(&format!("terminal-grid-{session}"))
            .expect("a terminal is shown");
        dom.get(id)
            .unwrap()
            .cell_grid_value()
            .expect("the node has a grid")
            .clone()
    }

    /// Takes wakes until the screen of the first tab is as `done` wants it.
    pub fn until(&mut self, what: &str, done: impl Fn(&CellGrid) -> bool) -> CellGrid {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let grid = self.grid();
            if done(&grid) {
                return grid;
            }
            assert!(
                self.harness
                    .take_wake(deadline.saturating_duration_since(Instant::now())),
                "no {what}; screen:\n{}",
                grid.text()
            );
        }
    }

    pub fn see(&mut self, text: &str) -> CellGrid {
        self.until(text, |grid| grid.text().contains(text))
    }

    /// Routes a key press in the order of the macOS host (`native_key` in
    /// `surface-platform`, which is private). The composition check is a
    /// copy of the host rule, not a proof of the host. The last step, the
    /// field, is not done here.
    pub fn key(&mut self, key: Key, modifiers: Modifiers) -> Routed {
        if self.composing() {
            return Routed::Composing;
        }
        let press = KeyPress::new(key, modifiers);
        if self.runtime_mut().key(&press).expect("the key is handled") {
            Routed::Handler
        } else if self
            .runtime_mut()
            .shortcut(&press)
            .expect("a shortcut runs")
        {
            Routed::Shortcut
        } else {
            Routed::Field
        }
    }

    pub fn type_text(&mut self, text: &str) {
        self.runtime_mut()
            .dispatch(Event::Text(text.into()))
            .expect("the text is taken");
    }

    pub fn enter(&mut self) {
        assert_eq!(self.key(Key::Enter, Modifiers::default()), Routed::Handler);
    }

    pub fn command(&mut self, letter: &str) {
        let meta = Modifiers {
            meta: true,
            ..Modifiers::default()
        };
        assert_eq!(
            self.key(Key::Character(letter.into()), meta),
            Routed::Handler
        );
    }

    /// The top left of the grid of a tab in window pixels.
    pub fn origin_of(&self, session: u64) -> (f32, f32) {
        let id = self
            .runtime()
            .dom()
            .by_id(&format!("terminal-grid-{session}"))
            .expect("a terminal is shown");
        let bounds = self.runtime().computed().expect("a layout").nodes[id.index()].bounds;
        (bounds.x, bounds.y)
    }

    pub fn pointer(&mut self, event: fn(f32, f32) -> Event, column: f32, row: f32) {
        self.draw();
        let (x, y) = self.origin_of(0);
        let pos = (x + column * 8. + 1., y + row * 16. + 1.);
        let input = match event(pos.0, pos.1) {
            Event::PointerDown { x, y } => PointerInput {
                phase: PointerPhase::Down,
                button: Some(PointerButton::Primary),
                position: (x, y),
                bounds: Rect::default(),
                modifiers: Modifiers::default(),
                click_count: 1,
            },
            Event::PointerMove { x, y } => PointerInput {
                phase: PointerPhase::Move,
                button: Some(PointerButton::Primary),
                position: (x, y),
                bounds: Rect::default(),
                modifiers: Modifiers::default(),
                click_count: 0,
            },
            Event::PointerUp { x, y } => PointerInput {
                phase: PointerPhase::Up,
                button: Some(PointerButton::Primary),
                position: (x, y),
                bounds: Rect::default(),
                modifiers: Modifiers::default(),
                click_count: 0,
            },
            other => {
                self.runtime_mut()
                    .dispatch(other)
                    .expect("the pointer is taken");
                return;
            }
        };
        self.runtime_mut()
            .dispatch_pointer_input(input)
            .expect("the pointer is taken");
    }

    /// Dispatches a raw [`PointerInput`] at terminal cell `(column, row)` on
    /// session 0, matching how `surface-platform` delivers pointer events.
    pub fn pointer_raw(
        &mut self,
        phase: PointerPhase,
        button: Option<PointerButton>,
        column: f32,
        row: f32,
        modifiers: Modifiers,
        click_count: u8,
    ) {
        self.draw();
        let (x, y) = self.origin_of(0);
        self.runtime_mut()
            .dispatch_pointer_input(PointerInput {
                phase,
                button,
                position: (x + column * 8. + 1., y + row * 16. + 1.),
                bounds: Rect::default(),
                modifiers,
                click_count,
            })
            .expect("the raw pointer event is taken");
    }

    /// Sends an input method event as the native host does, to the field
    /// that has the focus, and draws. False when the runtime ignored it.
    pub fn ime(&mut self, event: ImeEvent) -> bool {
        let id = self
            .runtime()
            .focused()
            .expect("a focused field")
            .to_owned();
        self.ime_for(&id, event)
    }

    /// The same for the field `id`, which may have lost the focus.
    pub fn ime_for(&mut self, id: &str, event: ImeEvent) -> bool {
        let taken = self
            .runtime_mut()
            .dispatch(Event::ImeFor {
                id: id.to_owned(),
                event,
            })
            .expect("the event is taken");
        self.draw();
        taken
    }

    /// The text an input method composes, with its cursor at its end.
    pub fn preedit(&mut self, text: &str) {
        self.ime(ImeEvent::Preedit {
            text: text.to_owned(),
            selection: Some((text.len(), text.len())),
        });
    }

    /// Whether the focused field composes, as the host asks before a key.
    pub fn composing(&self) -> bool {
        self.runtime().input_snapshot().is_some_and(|i| i.composing)
    }

    /// Where the host is told to open the candidate window.
    pub fn caret(&self) -> Rect {
        self.runtime()
            .input_snapshot()
            .expect("a focused field")
            .caret
            .expect("a caret area")
    }

    /// Whether the last frame draws `text` as part of one run of text.
    pub fn draws(&self, text: &str) -> bool {
        self.harness
            .frame()
            .ops()
            .iter()
            .any(|op| match painted(op) {
                Some(
                    surface::PaintOp::Text { text: run, .. }
                    | surface::PaintOp::StyledText { text: run, .. }
                    | surface::PaintOp::EditableText { text: run, .. },
                ) => run.contains(text),
                _ => false,
            })
    }
}

/// The paint operation behind one of the frame, if there is one.
fn painted(op: &ExtendedPaintOp) -> Option<&surface::PaintOp> {
    match op {
        ExtendedPaintOp::Legacy(op) => Some(op),
        ExtendedPaintOp::AlignedText(aligned) => Some(aligned.run()),
        // Static text that wraps at words (v0.24.0). No screen of Rusterm has one: the settings, the inspector and the tabs were looked at (#410).
        ExtendedPaintOp::WrappedText(_) => None,
        _ => None,
    }
}

/// Cells of 8 by 16 pixels, as the harness measures them.
pub struct Metrics;

impl TextMeasurer for Metrics {
    fn measure(&mut self, text: &str, _: f32, _: Option<f32>) -> (f32, f32) {
        (text.chars().count() as f32 * 8., 16.)
    }
}

pub fn sh(script: &str) -> SpawnOptions {
    let mut options = SpawnOptions::new("/bin/sh", "/")
        .args(["-c", script])
        .env("PATH", "/usr/bin:/bin")
        .env("PS1", "$ ");
    options.alone();
    options
}

/// Whether the process is there, as `kill -0` says.
pub fn alive(pid: &str) -> bool {
    std::process::Command::new("/bin/kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// Waits until the process is gone. It is not a child of the test, so there
/// is nothing to block on.
pub fn wait_until_gone(pid: &str) {
    let deadline = Instant::now() + PATIENCE;
    while alive(pid) {
        assert!(Instant::now() < deadline, "process {pid} still runs");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The process id in a line `pid:<number>` of the screen.
pub fn pid_on(grid: &CellGrid) -> String {
    let text = grid.text();
    let after = text.split("pid:").nth(1).expect("a pid on the screen");
    after.chars().take_while(char::is_ascii_digit).collect()
}

pub fn down(x: f32, y: f32) -> Event {
    Event::PointerDown { x, y }
}

pub fn moved(x: f32, y: f32) -> Event {
    Event::PointerMove { x, y }
}

pub fn up(x: f32, y: f32) -> Event {
    Event::PointerUp { x, y }
}

/// An empty folder of its own for one test, removed again at its end.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(test: &str) -> Self {
        let path = std::env::temp_dir().join(format!("rusterm-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&path).expect("a temporary folder");
        Self(std::fs::canonicalize(path).expect("it is there"))
    }

    pub fn folder(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::create_dir(&path).expect("a folder");
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
