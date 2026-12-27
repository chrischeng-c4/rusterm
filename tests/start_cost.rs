//! What the first seconds after a start of the window cost (#435). A real
//! `rustermd` of the test's own is behind a stand-in that can be late; no
//! window is opened.
//!
//! ```text
//! cargo test --release --test start_cost -- --ignored --nocapture --test-threads=1
//! ```
//!
//! A turn is one wake of the window, or one key, with all that the host does
//! before it waits again: the view, its layout and the measure of its text.
//! The drawing on the GPU and what macOS does around it are not in here.

mod support;

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use rusterm::daemon::SpawnSessionRequest;
use rusterm::daemon_client::{requests_of_this_thread, DaemonClient};
use rusterm::terminal::SpawnOptions;
use rusterm::{Launch, StartWindow};
use serde_json::{json, Value};
use support::sh;
use support::slow_app::empty_home;
use support::slow_daemon::SlowDaemon;
use surface::{CellGridFit, TextMeasurer};
use surface_app::{
    AnimationFrame, AnimationUpdate, Appearance, Application, CloseDecision, DisplayContrast,
    Event, Key, KeyPress, LayoutReport, Modifiers, Queue, Shortcut, View,
};
use surface_platform::Clipboard;
use surface_wgpu::TextSystem;
use weave_desktop::Action;

const WORKSPACES: usize = 12;
const TABS: usize = 33;
/// Tabs with a program before the window starts.
const RUNNING: usize = 25;
/// A window that fills a large display: its terminal is about 287x158.
const SIZE: (f32, f32) = (2560., 2880.);
const SCREEN: (u16, u16) = (287, 158);
/// As long as the owner calls the first seconds.
const WATCHED: Duration = Duration::from_secs(10);
const PATIENCE: Duration = Duration::from_secs(60);
/// What one frame has at 60 Hz.
const LONG: Duration = Duration::from_millis(16);

fn thread_time() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the clock exists, and `time` is a valid place for its answer.
    let done = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut time) };
    assert_eq!(done, 0);
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

fn load() -> f64 {
    let mut loads = [0.];
    // SAFETY: room for the one value that is asked for.
    unsafe { libc::getloadavg(loads.as_mut_ptr(), 1) };
    loads[0]
}

/// Where the time of one step went, in processor time of this thread.
#[derive(Clone, Copy, Default)]
struct Parts {
    wake: Duration,
    view: Duration,
}

/// The window of a start, with a clock around its `wake` and its `view`.
struct Timed {
    app: StartWindow,
    parts: Rc<Cell<Parts>>,
}

impl Application for Timed {
    type Message = Action;

    fn wake(&mut self) {
        let start = thread_time();
        self.app.wake();
        let mut parts = self.parts.get();
        parts.wake += thread_time() - start;
        self.parts.set(parts);
    }
    fn view(&self) -> View<Action> {
        let start = thread_time();
        let view = self.app.view();
        let mut parts = self.parts.get();
        parts.view += thread_time() - start;
        self.parts.set(parts);
        view
    }

    fn title(&self) -> &str {
        self.app.title()
    }
    fn update(&mut self, action: Action) {
        self.app.update(action);
    }
    fn attach_queue(&mut self, queue: Queue<Action>) {
        self.app.attach_queue(queue);
    }
    fn wake_on_redraw(&self) -> bool {
        self.app.wake_on_redraw()
    }
    fn wake_is_urgent(&self) -> bool {
        self.app.wake_is_urgent()
    }
    fn close_requested(&mut self) -> CloseDecision {
        self.app.close_requested()
    }
    fn text_scale(&self) -> f32 {
        self.app.text_scale()
    }
    fn viewport_changed(&mut self, width: f32, height: f32) -> bool {
        self.app.viewport_changed(width, height)
    }
    fn cell_grid_fit_changed(&mut self, id: &str, fit: CellGridFit) -> bool {
        self.app.cell_grid_fit_changed(id, fit)
    }
    fn layout_changed(&mut self, layout: LayoutReport<'_>) -> bool {
        self.app.layout_changed(layout)
    }
    fn animation_frame(&mut self, frame: AnimationFrame<'_>) -> AnimationUpdate {
        self.app.animation_frame(frame)
    }
    fn appearance_changed(&mut self, appearance: Appearance) -> bool {
        self.app.appearance_changed(appearance)
    }
    fn display_contrast_changed(&mut self, contrast: DisplayContrast) -> bool {
        self.app.display_contrast_changed(contrast)
    }
    fn cancel_transient(&mut self) -> bool {
        self.app.cancel_transient()
    }
    fn shortcuts(&self) -> Vec<Shortcut<Action>> {
        self.app.shortcuts()
    }
}

/// One turn of the window's thread.
struct Turn {
    /// From the start of the window to the start of the turn.
    at: Duration,
    what: &'static str,
    wall: Duration,
    cpu: Duration,
    parts: Parts,
    frames: usize,
    requests: usize,
}

struct Window {
    runtime: Runtime,
    fonts: TextSystem,
    pending: Arc<AtomicBool>,
    wakes: mpsc::Receiver<()>,
    parts: Rc<Cell<Parts>>,
    start: Instant,
    turns: Vec<Turn>,
}

type Runtime = surface_app::Runtime<Timed>;

impl Window {
    fn open(socket: PathBuf, file: PathBuf, shell: SpawnOptions, mut fonts: TextSystem) -> Self {
        let pending = Arc::new(AtomicBool::new(false));
        let (notify, wakes) = mpsc::channel();
        let mark = Arc::clone(&pending);
        let control = socket.with_extension("ctl");
        let parts: Rc<Cell<Parts>> = Rc::default();
        let start = Instant::now();
        let (cpu, requests) = (thread_time(), requests_of_this_thread().len());
        let app = rusterm::open_window_with_control(
            // As the handle of Surface: many calls give one wake.
            move || {
                if !mark.swap(true, Ordering::AcqRel) {
                    let _ = notify.send(());
                }
            },
            move || {
                Ok(Launch {
                    options: shell.clone(),
                    fallback: false,
                })
            },
            Clipboard::memory(),
            Some(file),
            Arc::new(rusterm::notify::NoopNotifier),
            socket,
            None,
            Some(control),
        );
        let app = Timed {
            app,
            parts: Rc::clone(&parts),
        };
        let runtime = surface_app::Runtime::new(app).expect("the first view");
        let mut window = Self {
            runtime,
            fonts: std::mem::take(&mut fonts),
            pending,
            wakes,
            parts,
            start,
            turns: Vec::new(),
        };
        let frames = window.draw();
        window.note(
            Duration::ZERO,
            "first picture",
            start,
            cpu,
            frames,
            requests,
        );
        window
    }

    fn note(
        &mut self,
        at: Duration,
        what: &'static str,
        began: Instant,
        cpu: Duration,
        frames: usize,
        requests: usize,
    ) {
        let parts = self.parts.take();
        self.turns.push(Turn {
            at,
            what,
            wall: began.elapsed(),
            cpu: thread_time() - cpu,
            parts,
            frames,
            requests: requests_of_this_thread().len() - requests,
        });
    }

    /// Lays out as the host does, again while the app asks for it.
    fn draw(&mut self) -> usize {
        for frames in 1..=8 {
            self.runtime
                .render_extended(SIZE.0, SIZE.1, &mut self.fonts)
                .expect("a frame");
            if !self.runtime.needs_frame() {
                return frames;
            }
        }
        8
    }

    fn turn(&mut self, what: &'static str, step: impl FnOnce(&mut Runtime)) {
        let (at, began, cpu) = (self.start.elapsed(), Instant::now(), thread_time());
        let requests = requests_of_this_thread().len();
        self.parts.take();
        step(&mut self.runtime);
        let frames = self.draw();
        self.note(at, what, began, cpu, frames, requests);
    }

    /// Takes the next wake, if one comes in this time.
    fn serve(&mut self, limit: Duration) -> bool {
        if self.wakes.recv_timeout(limit).is_err() {
            return false;
        }
        while self.wakes.try_recv().is_ok() {}
        self.pending.store(false, Ordering::Release);
        self.turn("wake", |runtime| runtime.wake().expect("a view"));
        true
    }

    /// The text of the terminal that is in view.
    fn shown_text(&self) -> String {
        let dom = self.runtime.dom();
        (0..64)
            .filter_map(|id| dom.by_id(&format!("terminal-grid-{id}")))
            .filter_map(|node| Some(dom.get(node).ok()?.cell_grid_value()?.text()))
            .collect()
    }
}

/// The text of the screen of an agent at work, as a file.
fn screen_file(dir: &std::path::Path) -> PathBuf {
    let (columns, rows) = (usize::from(SCREEN.0), usize::from(SCREEN.1));
    let mut text = "\x1b[2J\x1b[H".to_owned();
    for row in 0..rows {
        let mut column = 0;
        for word in 0.. {
            let word = ["let", "window", "=", "a_longer_name", "->", "Result"][(row + word) % 6];
            if column + word.len() + 1 > columns * (40 + row * 7 % 60) / 100 {
                break;
            }
            text += &format!("\x1b[38;5;{}m{word}\x1b[0m ", 20 + (row * 5 + column) % 200);
            column += word.len() + 1;
        }
        if row + 1 < rows {
            text += "\r\n";
        }
    }
    let file = dir.join("screen");
    std::fs::write(&file, text).expect("a screen");
    file
}

/// Prints a full screen, says that it is ready, and echoes what it is sent.
fn shell(screen: &std::path::Path) -> SpawnOptions {
    let script = format!(
        "stty -echo; cat '{}'; printf ready; while IFS= read -r x; do printf %s \"$x\"; done",
        screen.display()
    );
    let mut options = sh(&script)
        .env("HOME", std::env::var_os("HOME").expect("a home"))
        .env("HISTFILE", "/dev/null");
    (options.columns, options.rows) = SCREEN;
    options
}

fn tab_id(n: usize) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

/// 33 tabs in 12 workspaces. The first tab of each workspace is pinned.
fn saved(folder: &std::path::Path) -> Value {
    let mut workspaces = vec![Vec::new(); WORKSPACES];
    for n in 0..TABS {
        let tabs: &mut Vec<Value> = &mut workspaces[n % WORKSPACES];
        let pinned = tabs.is_empty();
        tabs.push(json!({ "tab_id": tab_id(n), "folder": folder, "pinned": pinned }));
    }
    let workspaces: Vec<Value> = workspaces
        .into_iter()
        .enumerate()
        .map(|(n, tabs)| {
            json!({ "name": format!("work-{n:02}"), "folder": folder, "selected": 0, "tabs": tabs })
        })
        .collect();
    json!({ "version": 1, "selected": 0, "workspaces": workspaces })
}

struct Desk {
    daemon: SlowDaemon,
    file: PathBuf,
    shell: SpawnOptions,
    dir: PathBuf,
}

impl Desk {
    fn new(tag: &str) -> Self {
        empty_home();
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("start-cost-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a folder");
        let file = dir.join("workspaces.json");
        std::fs::write(&file, saved(&dir).to_string()).expect("a file");
        let shell = shell(&screen_file(&dir));
        Self {
            daemon: SlowDaemon::start(tag),
            file,
            shell,
            dir,
        }
    }

    /// The tabs that a `rustermd` has from the window before this one.
    fn run_tabs(&self) {
        let client = DaemonClient::connect(&self.daemon.direct).expect("connect");
        let ids: Vec<u64> = (0..RUNNING)
            .map(|n| {
                let options = self.shell.clone().env("RUSTERM_TAB_ID", tab_id(n));
                let name = format!("work-{:02}", n % WORKSPACES);
                let request = SpawnSessionRequest::from_options(name, options, false);
                client.spawn_session(request).expect("a tab").id
            })
            .collect();
        let end = Instant::now() + PATIENCE;
        for id in ids {
            while !client
                .tail_lines(id, 1)
                .expect("tail")
                .concat()
                .ends_with("ready")
            {
                assert!(Instant::now() < end, "the tab {id} does not get ready");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    fn open(&self, fonts: TextSystem) -> Window {
        Window::open(
            self.daemon.socket.clone(),
            self.file.clone(),
            self.shell.clone(),
            fonts,
        )
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fonts() -> TextSystem {
    let mut fonts = TextSystem::default();
    for font in rusterm::fonts() {
        fonts.add_font(font);
    }
    // Loads the fonts of macOS, as the start of the app does before its window.
    let _ = fonts.measure("a", 13., None);
    fonts
}

/// Runs the first seconds of a window and says what they cost.
fn first_seconds(what: &str, desk: &Desk) {
    let load_before = load();
    let asked_before = desk.daemon.order().len();
    let mut window = desk.open(fonts());
    let (mut tabs, mut text, mut sent, mut answered) = (None, None, None, None);
    while window.start.elapsed() < WATCHED {
        window.serve(Duration::from_millis(5));
        let dom = window.runtime.dom();
        if tabs.is_none() && dom.by_id("workspace-0").is_some() {
            tabs = Some(window.start.elapsed());
        }
        if tabs.is_none() {
            continue;
        }
        let shown = window.shown_text();
        if text.is_none() && shown.contains("a_longer_name") {
            text = Some(window.start.elapsed());
        }
        if text.is_some() && sent.is_none() && shown.contains("ready") {
            sent = Some(window.start.elapsed());
            window.turn("key", |runtime| {
                runtime
                    .dispatch(Event::Text("echoed".to_owned()))
                    .expect("text");
                let enter = KeyPress::new(Key::Enter, Modifiers::default());
                runtime.key(&enter).expect("a key");
            });
        }
        if sent.is_some() && answered.is_none() && window.shown_text().contains("echoed") {
            answered = Some(window.start.elapsed());
        }
    }
    let dom = window.runtime.dom();
    let grid = (0..64)
        .filter_map(|id| dom.by_id(&format!("terminal-grid-{id}")))
        .find_map(|node| {
            dom.get(node)
                .ok()?
                .cell_grid_value()
                .map(|g| (g.columns(), g.rows()))
        });
    println!("shown terminal {grid:?}, {} nodes", dom.len());
    report(what, load_before, &window, (tabs, text, sent, answered));
    let mut longest: Vec<&Turn> = window.turns.iter().collect();
    longest.sort_by_key(|turn| std::cmp::Reverse(turn.wall));
    let longest: Vec<String> = longest
        .iter()
        .take(3)
        .map(|t| format!("{} at {:.0} ms: {:.1} ms", t.what, ms(t.at), ms(t.wall)))
        .collect();
    println!("longest: {}", longest.join(", "));
    let mut asked = std::collections::BTreeMap::<String, usize>::new();
    for op in desk.daemon.order().split_off(asked_before) {
        *asked.entry(op).or_default() += 1;
    }
    println!("rustermd was asked: {asked:?}");
}

type Moments = (
    Option<Duration>,
    Option<Duration>,
    Option<Duration>,
    Option<Duration>,
);

fn ms(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.
}

fn report(what: &str, load_before: f64, window: &Window, moments: Moments) {
    let (tabs, text, sent, answered) = moments;
    let at = |time: Option<Duration>| match time {
        Some(time) => format!("{:.0} ms", ms(time)),
        None => "never".to_owned(),
    };
    println!(
        "\n== {what} (load {load_before:.0} before, {:.0} after)",
        load()
    );
    println!(
        "first picture {:.0} ms, tabs {}, text of the shown tab {}, \
         first key sent {}, its echo in view {}",
        ms(window.turns[0].wall),
        at(tabs),
        at(text),
        at(sent),
        at(answered),
    );
    let turns = &window.turns;
    let wall: Duration = turns.iter().map(|t| t.wall).sum();
    let cpu: Duration = turns.iter().map(|t| t.cpu).sum();
    println!(
        "{} turns in {} s: {:.0} ms in all, {:.0} ms of processor; {} over 16 ms",
        turns.len(),
        WATCHED.as_secs(),
        ms(wall),
        ms(cpu),
        turns.iter().filter(|t| t.wall > LONG).count(),
    );
    println!("     at ms  what           wall   cpu  waited | wake view rest  frames requests");
    for turn in turns.iter().filter(|t| t.wall > LONG) {
        let rest = turn.cpu.saturating_sub(turn.parts.wake + turn.parts.view);
        println!(
            "  {:8.0}  {:13} {:5.0} {:5.0} {:6.0}  | {:4.0} {:4.0} {:4.0}  {} {}",
            ms(turn.at),
            turn.what,
            ms(turn.wall),
            ms(turn.cpu),
            ms(turn.wall.saturating_sub(turn.cpu)),
            ms(turn.parts.wake),
            ms(turn.parts.view),
            ms(rest),
            turn.frames,
            turn.requests,
        );
    }
}

/// As after "Restart Rusterm": `rustermd` has the tabs and their layout.
fn restart(what: &str, delays: &[(&str, Duration)]) {
    let desk = Desk::new("restart");
    desk.run_tabs();
    // The window before this one, which leaves its layout in `rustermd`.
    let mut before = desk.open(fonts());
    let end = Instant::now() + PATIENCE;
    while desk.daemon.last("save_layout").is_none() || !before.shown_text().contains("ready") {
        assert!(Instant::now() < end, "the window before does not get ready");
        before.serve(Duration::from_millis(10));
    }
    drop(before);
    for &(op, delay) in delays {
        desk.daemon.hold(&[op], delay);
    }
    first_seconds(what, &desk);
}

/// As after a restart of the Mac: `rustermd` starts the tabs.
fn fresh(what: &str, delays: &[(&str, Duration)]) {
    let desk = Desk::new("fresh");
    for &(op, delay) in delays {
        desk.daemon.hold(&[op], delay);
    }
    first_seconds(what, &desk);
}

/// A `git` that takes 3 s and notes each call, first on `PATH` of this test
/// program; the folder of the tabs is a checkout. Returns the notes.
fn late_git(folder: &std::path::Path) -> PathBuf {
    let made = std::process::Command::new("/usr/bin/git")
        .args(["init", "-q"])
        .arg(folder)
        .status()
        .expect("git");
    assert!(made.success());
    let (stand_in, notes) = (folder.join("bin"), folder.join("git-calls"));
    std::fs::create_dir_all(&stand_in).expect("a folder");
    let script = format!(
        "#!/bin/sh\necho \"$@\" >> '{}'\nsleep 3\nexec /usr/bin/git \"$@\"\n",
        notes.display()
    );
    std::fs::write(stand_in.join("git"), script).expect("a script");
    let run = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(stand_in.join("git"), run).expect("a program");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![stand_in];
    paths.extend(std::env::split_paths(&path));
    std::env::set_var("PATH", std::env::join_paths(paths).expect("a path"));
    notes
}

#[test]
#[ignore = "a measurement, run in an optimized build and alone"]
fn measure_a_restart_with_a_late_git() {
    let desk = Desk::new("git");
    let notes = late_git(&desk.dir);
    desk.run_tabs();
    first_seconds("rustermd has the tabs and git takes 3 s", &desk);
    let calls = std::fs::read_to_string(notes).unwrap_or_default();
    println!("git was called {} times", calls.lines().count());
}

#[test]
#[ignore = "a measurement, run in an optimized build and alone"]
fn measure_a_restart() {
    restart("rustermd has the tabs", &[]);
}

#[test]
#[ignore = "a measurement, run in an optimized build and alone"]
fn measure_a_fresh_start() {
    fresh("rustermd starts the tabs", &[]);
}

/// Each answer of `rustermd` that a start needs, 300 ms late.
const LATE: &[&str] = &[
    "hello",
    "status",
    "snapshot",
    "acknowledge_status",
    "write_user",
    "resize",
    "spawn_session",
    "save_layout",
];

#[test]
#[ignore = "a measurement, run in an optimized build and alone"]
fn measure_a_restart_with_a_late_rustermd() {
    let delays: Vec<_> = LATE
        .iter()
        .map(|&op| (op, Duration::from_millis(300)))
        .collect();
    restart("rustermd has the tabs and answers 300 ms late", &delays);
}

#[test]
#[ignore = "a measurement, run in an optimized build and alone"]
fn measure_a_fresh_start_with_a_late_rustermd() {
    let delays: Vec<_> = LATE
        .iter()
        .map(|&op| (op, Duration::from_millis(300)))
        .collect();
    fresh("rustermd starts the tabs and answers 300 ms late", &delays);
}

/// What the window thread does before its first picture and what the first
/// picture with the tabs costs the GPU. One frame at a time, off screen.
#[test]
#[ignore = "a measurement, draws on a GPU"]
fn measure_the_fonts_and_the_first_frame() {
    let desk = Desk::new("frame");
    let load_before = load();
    let start = Instant::now();
    let paths = rusterm::system_fallback_font_paths();
    let found = start.elapsed();
    let mut fonts = fonts();
    let loaded = start.elapsed();
    for path in &paths {
        let bytes = std::fs::read(path).expect("a font");
        fonts.add_font(bytes);
    }
    println!(
        "\n== fonts (load {load_before:.0}): {} fallback files found in {:.1} ms, \
         the fonts of the app and macOS in {:.1} ms, the fallback files read in {:.1} ms",
        paths.len(),
        ms(found),
        ms(loaded - found),
        ms(start.elapsed() - loaded),
    );
    desk.run_tabs();
    let mut window = desk.open(fonts);
    let end = Instant::now() + PATIENCE;
    while !window.shown_text().contains("ready") {
        assert!(Instant::now() < end, "no tab");
        window.serve(Duration::from_millis(10));
    }
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        ..Default::default()
    });
    let start = Instant::now();
    let adapter = pollster::block_on(surface_wgpu::Renderer::request(&instance, None)).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut gpu = pollster::block_on(surface_wgpu::Renderer::new(&adapter, format)).unwrap();
    println!("the GPU and its pipelines: {:.0} ms", ms(start.elapsed()));
    let frame = window
        .runtime
        .render_extended(SIZE.0, SIZE.1, &mut window.fonts)
        .expect("a frame");
    std::mem::swap(&mut gpu.text, &mut window.fonts);
    let times: Vec<String> = (0..4)
        .map(|_| {
            let start = Instant::now();
            gpu.capture_extended(&frame, SIZE.0 as u32, SIZE.1 as u32, 1.)
                .expect("a picture");
            format!("{:.0}", ms(start.elapsed()))
        })
        .collect();
    println!(
        "the same frame with the tabs, drawn and read back four times: {} ms (load {:.0})",
        times.join(", "),
        load()
    );
}
