//! What one wake of the window costs, with 100 made-up tabs (#329).
//!
//! It prints numbers and checks nothing. Nothing here opens a window, and only
//! `what_the_window_costs_*` (#432) and `what_wakes_a_small_window` (#467) use
//! the GPU, for some hundreds of pictures in one test, drawn to a texture. Run it in an optimized build and one test at a time:
//! the time of a thread is that of all threads with its name in the process.
//!
//! ```text
//! cargo test --release --test wake_cost -- --ignored --nocapture --test-threads=1
//! ```
//!
//! A name at the end runs one of them, for example `share_in_a_small_window`.
//!
//! It counts the processor time of the thread of the window, not the time on
//! the clock: on a busy Mac the thread waits for its turn, and that is not the
//! cost of a wake. What it leaves out: the GPU, the title, the input method
//! and the accessibility tree, which belong to the host.
#![cfg(target_os = "macos")]

mod support;

use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use rusterm::daemon::SpawnSessionRequest;
use rusterm::daemon_client::DaemonClient;
use rusterm::seen::{self, Seen};
use support::slow_app::empty_home;
use support::slow_daemon::SlowDaemon;
use support::{sh, PATIENCE};
use surface::{CellGridFit, ExtendedDisplayList};
use surface_app::{
    AnimationFrame, AnimationUpdate, Appearance, Application, CloseDecision, DisplayContrast,
    LayoutReport, Queue, Runtime, Shortcut, View,
};
use surface_platform::Clipboard;
use surface_wgpu::TextSystem;
use weave_desktop::{Action, WeaveApp};

const WORKSPACES: usize = 10;
const TABS: usize = 10;
const ROUNDS: usize = 5;
/// About as long as each kind of wake is measured in one round.
const SPAN: Duration = Duration::from_secs(12);
/// A window of a laptop, and one that fills a large display.
const SIZES: [(f32, f32); 2] = [(1440., 900.), (2560., 2880.)];
/// Takes a line and prints it as it is. `F` and a path print the file.
const SCRIPT: &str = "stty -echo; printf ready; while IFS= read -r x; do \
    case $x in F*) cat \"${x#F}\";; *) printf %s \"$x\";; esac; done";

/// The processor time that this thread has used.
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

/// The processor time of all threads of this process with this name.
fn time_of(name: &str) -> Duration {
    const LIST_THREADS: i32 = 6;
    let pid = std::process::id() as i32;
    let mut ids = [0_u64; 1024];
    // SAFETY: the length is that of the buffer.
    let bytes = unsafe {
        libc::proc_pidinfo(
            pid,
            LIST_THREADS,
            0,
            ids.as_mut_ptr().cast(),
            size_of_val(&ids) as i32,
        )
    };
    let count = usize::try_from(bytes).unwrap_or(0) / size_of::<u64>();
    let mut sum = 0;
    for id in &ids[..count] {
        // SAFETY: plain numbers and characters, for which zero is a value.
        let mut info: libc::proc_threadinfo = unsafe { std::mem::zeroed() };
        let size = size_of_val(&info) as i32;
        // SAFETY: as above. A thread that has ended gives 0.
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTHREADINFO,
                *id,
                (&raw mut info).cast(),
                size,
            )
        };
        let its = info.pth_name.iter().take_while(|c| **c != 0);
        if got == size && its.map(|c| *c as u8).eq(name.bytes()) {
            sum += info.pth_user_time + info.pth_system_time;
        }
    }
    Duration::from_nanos(sum)
}

fn load() -> f64 {
    let mut loads = [0.];
    // SAFETY: room for the one value that is asked for.
    unsafe { libc::getloadavg(loads.as_mut_ptr(), 1) };
    loads[0]
}

/// The app, with a clock around its `wake` and its `view`.
struct Timed {
    app: WeaveApp,
    wake: Rc<Cell<Duration>>,
    view: Rc<Cell<Duration>>,
}

impl Application for Timed {
    type Message = Action;

    fn wake(&mut self) {
        let start = thread_time();
        self.app.wake();
        self.wake.set(self.wake.get() + (thread_time() - start));
    }
    fn view(&self) -> View<Action> {
        let start = thread_time();
        let view = self.app.view();
        self.view.set(self.view.get() + (thread_time() - start));
        view
    }

    fn title(&self) -> &str {
        self.app.title()
    }
    /// Counted with `wake`: it is what runs before the view.
    fn update(&mut self, action: Action) {
        let start = thread_time();
        self.app.update(action);
        self.wake.set(self.wake.get() + (thread_time() - start));
    }
    fn attach_queue(&mut self, queue: Queue<Action>) {
        self.app.attach_queue(queue);
    }
    fn wake_on_redraw(&self) -> bool {
        self.app.wake_on_redraw()
    }
    fn close_requested(&mut self) -> CloseDecision {
        self.app.close_requested()
    }
    fn text_scale(&self) -> f32 {
        self.app.text_scale()
    }
    fn viewport_changed(&mut self, width: f32, height: f32) -> bool {
        let start = thread_time();
        let changed = self.app.viewport_changed(width, height);
        self.wake.set(self.wake.get() + (thread_time() - start));
        changed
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

/// The parts of one wake.
#[derive(Clone, Copy, Default)]
struct Cost {
    wake: Duration,
    /// The part of `build` that is code of Rusterm.
    view: Duration,
    build: Duration,
    layout: Duration,
    frames: usize,
}

struct Window {
    runtime: Runtime<Timed>,
    fonts: TextSystem,
    size: (f32, f32),
    pending: Arc<AtomicBool>,
    wakes: mpsc::Receiver<()>,
    wake: Rc<Cell<Duration>>,
    view: Rc<Cell<Duration>>,
    /// What the last layout made, for a picture of it.
    list: ExtendedDisplayList,
}

impl Window {
    fn open(daemon: &SlowDaemon, size: (f32, f32)) -> Self {
        Self::open_with_data(daemon, size, None)
    }

    /// With `file`, the window keeps its data there, and with it the count of
    /// its turns (#467). It opens no control socket.
    fn open_with_data(daemon: &SlowDaemon, size: (f32, f32), file: Option<PathBuf>) -> Self {
        let pending = Arc::new(AtomicBool::new(false));
        let (notify, wakes) = mpsc::channel();
        let mark = Arc::clone(&pending);
        // As the handle of Surface: many calls give one wake.
        let app = rusterm::live_app_with_daemon_and_control(
            move || {
                if !mark.swap(true, Ordering::AcqRel) {
                    let _ = notify.send(());
                }
            },
            || Err("no tab starts here".to_owned()),
            Clipboard::memory(),
            file,
            Arc::new(rusterm::notify::NoopNotifier),
            daemon.socket.clone(),
            None,
        );
        let mut fonts = TextSystem::default();
        for font in rusterm::fonts() {
            fonts.add_font(font);
        }
        let (wake, view) = (Rc::default(), Rc::default());
        let app = Timed {
            app,
            wake: Rc::clone(&wake),
            view: Rc::clone(&view),
        };
        let mut window = Self {
            runtime: Runtime::new(app).expect("a window"),
            fonts,
            size,
            pending,
            wakes,
            wake,
            view,
            list: ExtendedDisplayList::new(Default::default(), Vec::new()),
        };
        window.draw();
        window
    }

    /// Lays out as the host does, again while the app asks for it.
    fn draw(&mut self) -> usize {
        for frames in 1..=8 {
            let (width, height) = self.size;
            self.list = self
                .runtime
                .render_extended(width, height, &mut self.fonts)
                .expect("a frame");
            if !self.runtime.needs_frame() {
                return frames;
            }
        }
        8
    }

    fn run(&mut self) -> Cost {
        self.pending.swap(false, Ordering::AcqRel);
        self.wake.take();
        self.view.take();
        let start = thread_time();
        self.runtime.wake().expect("a view");
        let built = thread_time();
        let (wake, view) = (self.wake.get(), self.view.get());
        let frames = self.draw();
        Cost {
            wake,
            view,
            build: built - start - wake,
            layout: thread_time() - built,
            frames,
        }
    }

    /// Runs the wake that comes in `span`.
    fn next(&mut self, span: Duration) -> Option<Cost> {
        self.wakes.recv_timeout(span).ok()?;
        Some(self.run())
    }

    fn settle(&mut self, quiet: Duration) {
        while self.next(quiet).is_some() {}
    }

    fn shown_text(&self, id: u64) -> String {
        let dom = self.runtime.dom();
        dom.by_id(&format!("terminal-grid-{id}"))
            .and_then(|id| dom.get(id).ok()?.cell_grid_value())
            .map(|grid| grid.text())
            .unwrap_or_default()
    }
}

/// 100 tabs in 10 workspaces, each a shell that only prints what it is sent.
fn made_up_tabs(client: &DaemonClient) -> Vec<u64> {
    let mut ids = Vec::new();
    for n in 0..WORKSPACES * TABS {
        let mut options = sh(SCRIPT)
            .env("HOME", std::env::var_os("HOME").expect("a home"))
            .env("HISTFILE", "/dev/null");
        options.cwd = "/tmp".into();
        let name = format!("work-{:02}", n / TABS);
        let request = SpawnSessionRequest::from_options(name, options, false);
        ids.push(client.spawn_session(request).expect("a tab").id);
    }
    let end = Instant::now() + PATIENCE;
    for &id in &ids {
        while client.tail_lines(id, 1).expect("tail").concat() != "ready" {
            assert!(Instant::now() < end, "the tab {id} does not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        client
            .write_user(
                id,
                format!("{}\r", report("working", id as usize)).as_bytes(),
            )
            .expect("write");
    }
    ids
}

fn report(state: &str, n: usize) -> String {
    format!(
        "\x1b]7501;state={state}:app=claude-code:progress={}\x07",
        n % 100
    )
}

/// A screen full of text in many colors, as an agent prints it.
fn full_screen(columns: usize, rows: usize) -> String {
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
    text
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Nothing,
    Metrics,
    HiddenStatus,
    ShownScreen,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Nothing => "nothing changed",
            Self::Metrics => "system metrics",
            Self::HiddenStatus => "status of a hidden tab",
            Self::ShownScreen => "new screen of the tab in view",
        }
    }
}

fn line(name: &str, mut times: Vec<Duration>) -> String {
    times.sort();
    let ms = |at: usize| times[at].as_secs_f64() * 1000.;
    format!("{name} {:.2}/{:.2}", ms(0), ms(times.len() / 2))
}

fn tell(what: &str, costs: &[Cost]) {
    if costs.is_empty() {
        println!("{what}: none");
        return;
    }
    let of = |part: fn(&Cost) -> Duration| costs.iter().map(part).collect::<Vec<_>>();
    let frames: usize = costs.iter().map(|cost| cost.frames).sum();
    println!(
        "{what}: {} wakes, {:.2} layouts each, ms least/median: {}, {} (view {}), {}, {}",
        costs.len(),
        frames as f64 / costs.len() as f64,
        line("wake", of(|cost| cost.wake)),
        line("build", of(|cost| cost.build)),
        line("", of(|cost| cost.view)).trim(),
        line("layout", of(|cost| cost.layout)),
        line("all", of(|cost| cost.wake + cost.build + cost.layout)),
    );
}

#[test]
#[ignore = "a measurement, run in an optimized build"]
fn cost_of_one_wake() {
    empty_home();
    if cfg!(debug_assertions) {
        println!("not an optimized build: the numbers mean little");
    }
    let daemon = SlowDaemon::start("wake-cost");
    let client = DaemonClient::connect(&daemon.direct).expect("connect");
    let tabs = made_up_tabs(&client);
    let (shown, hidden) = (tabs[0], tabs[TABS * 5 + 3]);
    let file = std::env::temp_dir().join(format!("wake-cost-{}", std::process::id()));
    for size in SIZES {
        let mut window = Window::open(&daemon, size);
        window.settle(Duration::from_millis(1500));
        let screen = client.snapshot(shown).expect("a screen");
        std::fs::write(
            &file,
            full_screen(screen.size.columns.into(), screen.size.rows.into()),
        )
        .expect("a file");
        let send = |id: u64, text: &str| {
            client
                .write_user(id, format!("{text}\r").as_bytes())
                .expect("write");
        };
        send(shown, &format!("F{}", file.display()));
        window.settle(Duration::from_millis(500));
        assert!(window.shown_text(shown).contains("a_longer_name"));
        println!(
            "\n{} tabs, window {}x{}, screen {}x{}, {} nodes",
            tabs.len(),
            size.0,
            size.1,
            screen.size.columns,
            screen.size.rows,
            window.runtime.dom().len(),
        );
        let mut all: BTreeMap<Kind, Vec<Cost>> = BTreeMap::new();
        let mut n = 0;
        for round in 1..=ROUNDS {
            for kind in [
                Kind::Nothing,
                Kind::Metrics,
                Kind::HiddenStatus,
                Kind::ShownScreen,
            ] {
                let (mut costs, end) = (Vec::new(), Instant::now() + SPAN);
                let (load_before, screens) = (load(), time_of("tab-screens"));
                while Instant::now() < end {
                    n += 1;
                    match kind {
                        Kind::Nothing => {
                            costs.push(window.run());
                            std::thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                        // Nobody else wakes a window whose tabs are quiet.
                        Kind::Metrics => {
                            costs.extend(window.next(SPAN));
                            continue;
                        }
                        Kind::HiddenStatus => {
                            send(hidden, &report(["working", "blocked"][n % 2], n));
                        }
                        Kind::ShownScreen => {
                            send(shown, &format!("\x1b7\x1b[3;1H* Working {n}s\x1b8"));
                        }
                    }
                    costs.extend(window.next(Duration::from_secs(2)));
                    // What is left of this change is not measured.
                    window.settle(Duration::from_millis(40));
                }
                let screens = time_of("tab-screens") - screens;
                tell(
                    &format!("round {round}, load {load_before:.0}, {}", kind.name()),
                    &costs,
                );
                if kind == Kind::ShownScreen {
                    println!(
                        "    the threads that fetch screens: {:.2} ms for each",
                        screens.as_secs_f64() * 1000. / costs.len() as f64
                    );
                }
                all.entry(kind).or_default().extend(costs);
            }
        }
        for (kind, costs) in &all {
            tell(&format!("ALL {}", kind.name()), costs);
        }
    }
    let _ = std::fs::remove_file(file);
}

/// What the made-up agents do. Each one that works draws its spinner, reports
/// another progress every 3 s and another state every 30 s, which is often:
/// an agent mostly goes on for minutes. `rustermd` tells the counts of the
/// running commands 2 times in a second, the most that it does.
fn agents(
    daemon: &SlowDaemon,
    client: &DaemonClient,
    working: &[u64],
    spins: Option<u64>,
    end: Instant,
) {
    const TICK: Duration = Duration::from_millis(100);
    for tick in 0_usize.. {
        let start = Instant::now();
        if start >= end {
            return;
        }
        for (at, &id) in working.iter().enumerate() {
            let n = tick + at * 7;
            let mut text = String::new();
            // Nobody hears of more output of a tab that is not in view.
            if spins == Some(id) || n.is_multiple_of(10) {
                text += &format!("\x1b7\x1b[3;1H* Working {tick}\x1b8");
            }
            if n.is_multiple_of(30) {
                let state = if n / 300 % 2 == 0 {
                    "working"
                } else {
                    "blocked"
                };
                text += &report(state, n / 30);
            }
            if !text.is_empty() {
                let text = format!("{text}\r");
                client.write_user(id, text.as_bytes()).expect("write");
            }
        }
        if !working.is_empty() && tick.is_multiple_of(5) {
            let snapshot = serde_json::json!({
                "sync_state": "ready",
                "gate_limit": 8,
                "gate_active": tick / 5 % 4,
                "sessions": [{ "id": "made-up", "active_cmds": tick / 5 % 4 }],
            });
            daemon.push(&serde_json::json!({ "event": "telemetry", "snapshot": snapshot }));
        }
        std::thread::sleep(TICK.saturating_sub(start.elapsed()));
    }
}

/// A window with the made-up tabs, and a full screen in the one in view.
fn filled(tag: &str, size: (f32, f32)) -> (SlowDaemon, DaemonClient, Vec<u64>, Seen, Window) {
    empty_home();
    let daemon = SlowDaemon::start(tag);
    let client = DaemonClient::connect(&daemon.direct).expect("connect");
    let tabs = made_up_tabs(&client);
    let shown = tabs[0];
    let seen = Seen::default();
    seen::tell_next_window(&seen);
    let mut window = Window::open(&daemon, size);
    window.settle(Duration::from_millis(1500));
    let screen = client.snapshot(shown).expect("a screen").size;
    let file = std::env::temp_dir().join(format!("{tag}-{}", std::process::id()));
    std::fs::write(
        &file,
        full_screen(screen.columns.into(), screen.rows.into()),
    )
    .expect("a file");
    let line = format!("F{}\r", file.display());
    client.write_user(shown, line.as_bytes()).expect("write");
    window.settle(Duration::from_millis(500));
    let _ = std::fs::remove_file(file);
    println!(
        "\n{} tabs, window {}x{}, screen {}x{}",
        tabs.len(),
        size.0,
        size.1,
        screen.columns,
        screen.rows
    );
    (daemon, client, tabs, seen, window)
}

/// How often the window is woken, and what its threads use, while 0, 10 and
/// 50 tabs work, and what is left when macOS says that nobody sees it. The wakes are held together as Surface does for a window that
/// nobody sees.
fn share(tag: &str, size: (f32, f32)) {
    const SPAN: Duration = Duration::from_secs(15);
    const APART: Duration = Duration::from_micros(16_667);
    let (daemon, client, tabs, seen, mut window) = filled(tag, size);
    let shown = tabs[0];
    let cases = [
        (0, false, true),
        (10, false, true),
        (50, false, true),
        (1, true, true),
        (1, true, false),
        (50, true, true),
        (50, true, false),
    ];
    for (count, in_view, is_seen) in cases {
        seen.set(is_seen);
        // The tab in view is the first one.
        let working: Vec<u64> = tabs
            .iter()
            .copied()
            .filter(|id| in_view || *id != shown)
            .take(count)
            .collect();
        let threads = ["tab-screens", "tab-states", "rustermd-sub", "rustermd-conn"];
        let before = threads.map(time_of);
        let (start, mut costs, mut last) = (Instant::now(), Vec::new(), None::<Instant>);
        let end = start + SPAN;
        let load_before = load();
        std::thread::scope(|scope| {
            let spins = in_view.then_some(shown);
            let (daemon, client, working) = (&daemon, &client, &working);
            scope.spawn(move || agents(daemon, client, working, spins, end));
            while Instant::now() < end {
                if let Some(last) = last {
                    std::thread::sleep((last + APART).saturating_duration_since(Instant::now()));
                }
                last = Some(Instant::now());
                costs.extend(window.next(end.saturating_duration_since(Instant::now())));
            }
        });
        let seconds = start.elapsed().as_secs_f64();
        let each = |part: fn(&Cost) -> Duration| {
            let sum: Duration = costs.iter().map(part).sum();
            sum.as_secs_f64() * 1000. / seconds
        };
        println!(
            "load {load_before:.0}, {count} tabs work, the one in view {}, {}: {:.1} wakes/s; \
             ms in a second: wake {:.1}, build {:.1}, layout {:.1}",
            if in_view { "too" } else { "is quiet" },
            if is_seen { "seen" } else { "not seen" },
            costs.len() as f64 / seconds,
            each(|cost| cost.wake),
            each(|cost| cost.build),
            each(|cost| cost.layout),
        );
        for (name, before) in threads.iter().zip(before) {
            let used = (time_of(name).saturating_sub(before)).as_secs_f64() * 1000. / seconds;
            print!("    {name} {used:.1}");
        }
        println!();
        window.settle(Duration::from_millis(500));
    }
}

#[test]
#[ignore = "a measurement, run in an optimized build and alone"]
fn share_in_a_small_window() {
    share("share-small", SIZES[0]);
}

#[test]
#[ignore = "a measurement, run in an optimized build and alone"]
fn share_in_a_large_window() {
    share("share-large", SIZES[1]);
}

/// How long the old screen stays when somebody looks at the window again.
#[test]
#[ignore = "a measurement, run in an optimized build and alone"]
fn time_until_a_window_that_is_seen_again_is_current() {
    for (tag, size) in [("again-small", SIZES[0]), ("again-large", SIZES[1])] {
        let (_daemon, client, tabs, seen, mut window) = filled(tag, size);
        let shown = tabs[0];
        let mut times: Vec<Duration> = (0..15)
            .map(|n| {
                seen.set(false);
                // The first text is read at once, so the second one has to
                // wait. They have a place of their own: the end of a row would
                // break them.
                for word in ["first", "second"] {
                    let text = format!("\x1b[H{word}-{n:02} \r");
                    client.write_user(shown, text.as_bytes()).expect("write");
                    window.next(Duration::from_millis(150));
                }
                let newest = format!("second-{n:02}");
                let start = Instant::now();
                seen.set(true);
                while !window.shown_text(shown).contains(&newest) {
                    if start.elapsed() > PATIENCE {
                        let text = client.snapshot(shown).expect("a screen").text();
                        panic!("no {newest}; rustermd has it: {}", text.contains(&newest));
                    }
                    window.next(Duration::from_millis(100));
                }
                start.elapsed()
            })
            .collect();
        times.sort_unstable();
        println!(
            "load {:.0}, seen again until the newest screen is laid out: \
             least {:.1?}, median {:.1?}, most {:.1?}",
            load(),
            times[0],
            times[7],
            times[14]
        );
    }
}

// What a person does in a window with many tabs (#432).

/// The tabs of each workspace.
const MANY: [usize; 8] = [4, 4, 4, 4, 4, 4, 3, 3];
/// The tabs that have a program which reports. The others are quiet shells.
const PROGRAMS: usize = 16;
/// How often each thing is done, and for how many of them a picture is drawn.
const TIMES: usize = 100;
const PICTURES: usize = 40;
/// As `SCRIPT`, and after a file it echoes what is typed.
const TYPED: &str = "stty -echo; printf ready; IFS= read -r x; cat \"${x#F}\"; stty echo; exec cat";

/// The GPU, which draws to a texture that nobody shows.
struct Picture {
    renderer: surface_wgpu::Renderer,
    target: wgpu::TextureView,
    size: (u32, u32),
    scale: f32,
}

impl Picture {
    fn new(window: &mut Window, scale: f32) -> Self {
        let instance = wgpu::Instance::default();
        let adapter =
            pollster::block_on(surface_wgpu::Renderer::request(&instance, None)).expect("a GPU");
        let format = wgpu::TextureFormat::Bgra8UnormSrgb;
        let mut renderer =
            pollster::block_on(surface_wgpu::Renderer::new(&adapter, format)).expect("a renderer");
        for font in rusterm::fonts() {
            renderer.text.add_font(font);
        }
        let size = (
            (window.size.0 * scale) as u32,
            (window.size.1 * scale) as u32,
        );
        let target = renderer
            .device
            .create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: size.0,
                    height: size.1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
            .create_view(&Default::default());
        let mut picture = Self {
            renderer,
            target,
            size,
            scale,
        };
        // The first one makes the pipelines and fills the caches.
        picture.draw(window);
        picture
    }

    /// The time of the thread, and on the clock until the GPU is done.
    fn draw(&mut self, window: &Window) -> (Duration, Duration) {
        let (clock, start) = (Instant::now(), thread_time());
        self.renderer
            .render_extended(
                &window.list,
                &self.target,
                self.size.0,
                self.size.1,
                self.scale,
            )
            .expect("drawn");
        self.renderer.device.poll(wgpu::Maintain::Wait);
        (thread_time() - start, clock.elapsed())
    }
}

/// One thing that was done: the time of the thread in each part of it, and the
/// time on the clock until it was all done.
#[derive(Clone, Copy, Default)]
struct Parts {
    before: Duration,
    view: Duration,
    diff: Duration,
    layout: Duration,
    picture: Option<(Duration, Duration)>,
    clock: Duration,
    wakes: usize,
}

impl Parts {
    fn add(&mut self, cost: Cost) {
        self.before += cost.wake;
        self.view += cost.view;
        self.diff += cost.build.saturating_sub(cost.view);
        self.layout += cost.layout;
        self.wakes += 1;
    }

    fn picture(&mut self, (thread, clock): (Duration, Duration)) {
        let before = self.picture.unwrap_or_default();
        self.picture = Some((before.0 + thread, before.1 + clock));
    }
}

impl Window {
    /// Does `act`, which builds the view itself, and lays out.
    fn acted(&mut self, parts: &mut Parts, act: impl FnOnce(&mut Runtime<Timed>)) {
        self.wake.take();
        self.view.take();
        let start = thread_time();
        act(&mut self.runtime);
        let built = thread_time();
        let (wake, view) = (self.wake.get(), self.view.get());
        let frames = self.draw();
        parts.add(Cost {
            wake,
            view,
            build: (built - start).saturating_sub(wake),
            layout: thread_time() - built,
            frames,
        });
    }

    /// Takes wakes until the tab shows `text`, with a picture of the last one.
    fn until_shown(&mut self, id: u64, text: &str, parts: &mut Parts, gpu: Option<&mut Picture>) {
        let end = Instant::now() + PATIENCE;
        while !self.shown_text(id).contains(text) {
            assert!(Instant::now() < end, "the tab {id} does not show {text}");
            if let Some(cost) = self.next(Duration::from_millis(100)) {
                parts.add(cost);
            }
        }
        if let Some(gpu) = gpu {
            parts.picture(gpu.draw(self));
        }
    }
}

/// The median and the slowest 1 % of `times`, in ms.
fn spread(mut times: Vec<Duration>) -> String {
    if times.is_empty() {
        return "-".to_owned();
    }
    times.sort_unstable();
    let ms = |at: usize| times[at].as_secs_f64() * 1000.;
    format!(
        "{:.2}/{:.2}",
        ms(times.len() / 2),
        ms((times.len() * 99).div_ceil(100) - 1)
    )
}

fn table(what: &str, load_before: f64, all: &[Parts]) {
    let of = |part: fn(&Parts) -> Duration| spread(all.iter().map(part).collect());
    let pictured = |part: fn((Duration, Duration)) -> Duration| {
        spread(all.iter().filter_map(|p| p.picture).map(part).collect())
    };
    println!(
        "| {what} | {:.0}-{:.0} | {} | {} | {} | {} | {} | {} | {} | {:.1} |",
        load_before,
        load(),
        of(|p| p.before),
        of(|p| p.view),
        of(|p| p.diff),
        of(|p| p.layout),
        pictured(|p| p.0),
        pictured(|p| p.1),
        of(|p| p.clock),
        all.iter().map(|p| p.wakes).sum::<usize>() as f64 / all.len() as f64,
    );
}

fn head() {
    println!(
        "| what | load | before view | view | diff | layout | picture (thread) \
         | picture (clock) | all (clock) | builds |\n|---|---|---|---|---|---|---|---|---|---|"
    );
}

/// Shells in 8 workspaces. The first tab of the first one echoes.
fn many_tabs(client: &DaemonClient) -> Vec<Vec<u64>> {
    let mut all = Vec::new();
    let mut n = 0;
    for (workspace, count) in MANY.into_iter().enumerate() {
        let mut ids = Vec::new();
        for _ in 0..count {
            let script = if n == 0 { TYPED } else { SCRIPT };
            let mut options = sh(script)
                .env("HOME", std::env::var_os("HOME").expect("a home"))
                .env("HISTFILE", "/dev/null");
            options.cwd = "/tmp".into();
            let name = format!("work-{workspace:02}");
            let request = SpawnSessionRequest::from_options(name, options, false);
            ids.push(client.spawn_session(request).expect("a tab").id);
            n += 1;
        }
        all.push(ids);
    }
    let end = Instant::now() + PATIENCE;
    for (at, &id) in all.iter().flatten().enumerate() {
        while client.tail_lines(id, 1).expect("tail").concat() != "ready" {
            assert!(Instant::now() < end, "the tab {id} does not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        if at > 0 && at <= PROGRAMS {
            let line = format!("{}\r", report("working", at));
            client.write_user(id, line.as_bytes()).expect("write");
        }
    }
    all
}

fn what_the_window_costs(tag: &str, size: (f32, f32), scale: f32) {
    empty_home();
    let daemon = SlowDaemon::start(tag);
    let client = DaemonClient::connect(&daemon.direct).expect("connect");
    let tabs = many_tabs(&client);
    let shown = tabs[0][0];
    let mut window = Window::open(&daemon, size);
    window.settle(Duration::from_millis(1500));
    let send = |id: u64, text: &str| {
        client
            .write_user(id, format!("{text}\r").as_bytes())
            .expect("write");
    };
    let printed = |id: u64, text: &str| {
        let end = Instant::now() + PATIENCE;
        while !client.snapshot(id).expect("a screen").text().contains(text) {
            assert!(Instant::now() < end, "the tab {id} does not print {text}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    // Every tab of the first two workspaces has a full screen.
    let screen = client.snapshot(shown).expect("a screen").size;
    let (columns, rows) = (screen.columns.into(), screen.rows.into());
    let file = std::env::temp_dir().join(format!("{tag}-{}", std::process::id()));
    std::fs::write(&file, full_screen(columns, rows) + "\x1b[3;1H\x1b[2K").expect("a file");
    let filled = format!("F{}", file.display());
    for workspace in [1, 0] {
        for at in (0..tabs[workspace].len()).rev() {
            let id = tabs[workspace][at];
            if workspace == 1 {
                window.acted(&mut Parts::default(), |r| {
                    r.activate("workspace-1").expect("a workspace");
                });
            }
            window.acted(&mut Parts::default(), |r| {
                r.activate(&format!("session-{at}")).expect("a tab");
            });
            window.settle(Duration::from_millis(300));
            send(id, &filled);
            window.until_shown(id, "a_longer_name", &mut Parts::default(), None);
        }
        window.acted(&mut Parts::default(), |r| {
            r.activate("workspace-0").expect("a workspace");
        });
        window.settle(Duration::from_millis(300));
    }
    let _ = std::fs::remove_file(&file);
    let mut gpu = Picture::new(&mut window, scale);
    println!(
        "\n30 tabs in 8 workspaces, window {}x{} at scale {scale}, screen {columns}x{rows}, \
         ms median/slowest 1 % of {TIMES} ({PICTURES} pictures)\n",
        size.0, size.1
    );
    head();

    // To a tab and to a workspace that printed while it was not shown.
    for (what, ids, targets) in [
        (
            "change of tab",
            ["session-1", "session-0"],
            [tabs[0][1], tabs[0][0]],
        ),
        (
            "change of workspace",
            ["workspace-1", "workspace-0"],
            [tabs[1][0], tabs[0][0]],
        ),
    ] {
        let (mut first, mut newest) = (Vec::new(), Vec::new());
        let load_before = load();
        for n in 0..TIMES {
            let (id, target) = (ids[n % 2], targets[n % 2]);
            let text = format!("new-{n:03}");
            // The echoing tab prints what it is sent by itself.
            send(target, &format!("\x1b[4;1H{text} "));
            printed(target, &text);
            window.settle(Duration::from_millis(40));
            let clock = Instant::now();
            let mut parts = Parts::default();
            window.acted(&mut parts, |r| {
                r.activate(id).expect("a change");
            });
            if n < PICTURES / 2 {
                parts.picture(gpu.draw(&window));
            }
            parts.clock = clock.elapsed();
            first.push(parts);
            let gpu = (n < PICTURES / 2).then_some(&mut gpu);
            window.until_shown(target, &text, &mut parts, gpu);
            parts.clock = clock.elapsed();
            newest.push(parts);
            window.settle(Duration::from_millis(60));
        }
        table(&format!("{what}, first picture"), load_before, &first);
        table(
            &format!("{what}, until the new screen"),
            load_before,
            &newest,
        );
    }

    // A key in the shown tab while 5 others print.
    let printing: Vec<u64> = tabs.iter().flatten().copied().skip(1).take(5).collect();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for tick in 0_usize.. {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                for &id in &printing {
                    send(id, &format!("\x1b7\x1b[5;1H* Working {tick}\x1b8"));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        window.settle(Duration::from_millis(40));
        let (mut keys, mut typed) = (Vec::new(), String::new());
        let load_before = load();
        for n in 0..TIMES {
            if n % 40 == 0 {
                typed.clear();
                send(shown, "\x1b[3;1H\x1b[2K\x1b[3;1H");
                window.settle(Duration::from_millis(100));
            }
            let letter = char::from(b'a' + (n % 26) as u8).to_string();
            typed.push_str(&letter);
            let clock = Instant::now();
            let mut parts = Parts::default();
            window.acted(&mut parts, |r| {
                r.dispatch(surface_app::Event::Text(letter)).expect("a key");
            });
            let gpu = (n < PICTURES).then_some(&mut gpu);
            window.until_shown(shown, &typed, &mut parts, gpu);
            parts.clock = clock.elapsed();
            keys.push(parts);
            std::thread::sleep(Duration::from_millis(30));
        }
        table("a key, 5 other tabs print", load_before, &keys);
        stop.store(true, Ordering::Relaxed);
    });
    window.settle(Duration::from_millis(500));

    // Steps of a resize, as a drag of the corner makes them.
    let mut steps = Vec::new();
    let load_before = load();
    for n in 0..TIMES {
        let out = (n % 20).min(20 - n % 20) as f32 * 12.;
        let (width, height) = (size.0 - out, size.1 - out / 2.);
        let clock = Instant::now();
        let mut parts = Parts::default();
        window.size = (width, height);
        window.acted(&mut parts, |r| {
            r.set_viewport(width, height).expect("a size");
        });
        // The wait for a wake that does not come is not part of the step.
        let done = clock.elapsed();
        // What the step before asked for comes in the same frame time.
        while let Some(cost) = window.next(Duration::from_millis(16)) {
            parts.add(cost);
        }
        parts.clock = done;
        if n < PICTURES {
            let picture = gpu.draw(&window);
            parts.picture(picture);
            parts.clock += picture.1;
        }
        steps.push(parts);
    }
    table("a step of a resize", load_before, &steps);
    window.size = size;
    window.acted(&mut Parts::default(), |r| {
        r.set_viewport(size.0, size.1).expect("a size");
    });
    window.settle(Duration::from_millis(500));

    // Wakes with no change, and with a change of a tab that is not shown.
    for hidden in [false, true] {
        let mut wakes = Vec::new();
        // `rustermd` tells a status at most once in 100 ms. A change that is
        // taken back within that time is no change and wakes nobody.
        window.settle(Duration::from_millis(300));
        let load_before = load();
        for n in 0..TIMES {
            let clock = Instant::now();
            let mut parts = Parts::default();
            if hidden {
                let id = tabs[5][0];
                send(id, &report(["working", "blocked"][n % 2], n));
                let cost = window.next(Duration::from_secs(5));
                parts.add(cost.unwrap_or_else(|| {
                    let screen = client.snapshot(id).expect("a screen").text();
                    panic!("no wake for change {n}: {screen:?}")
                }));
            } else {
                parts.add(window.run());
            }
            if n < PICTURES / 2 {
                parts.picture(gpu.draw(&window));
            }
            parts.clock = clock.elapsed();
            wakes.push(parts);
            if hidden {
                window.settle(Duration::from_millis(150));
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let what = if hidden {
            "a wake, only a hidden tab changed"
        } else {
            "a wake, nothing changed"
        };
        table(what, load_before, &wakes);
    }
    println!("\n{} nodes", window.runtime.dom().len());
}

#[test]
#[ignore = "a measurement, run in an optimized build and alone"]
fn what_the_window_costs_on_a_laptop() {
    what_the_window_costs("costs-small", SIZES[0], 2.);
}

#[test]
#[ignore = "a measurement, run in an optimized build and alone"]
fn what_the_window_costs_on_a_large_display() {
    what_the_window_costs("costs-large", SIZES[1], 1.);
}

// What makes the thread of the window work (#467).

/// Every this many wakes, one picture is drawn, for what it costs.
const SAMPLE: usize = 10;

fn what_wakes_the_window(tag: &str, size: (f32, f32), scale: f32) {
    const APART: Duration = Duration::from_micros(16_667);
    empty_home();
    let daemon = SlowDaemon::start(tag);
    let client = DaemonClient::connect(&daemon.direct).expect("connect");
    let tabs = many_tabs(&client);
    let shown = tabs[0][0];
    let others: Vec<u64> = tabs.iter().flatten().copied().skip(1).collect();
    let folder = std::env::temp_dir().join(format!("{tag}-{}", std::process::id()));
    // Each case: how many of the other tabs work, and whether the one in view does.
    for (at, (working, prints)) in [(0, false), (5, false), (5, true), (16, true)]
        .into_iter()
        .enumerate()
    {
        let data = folder.join(at.to_string());
        std::fs::create_dir_all(&data).expect("a folder");
        let counts = data.join("turns.jsonl");
        let mut window = Window::open_with_data(&daemon, size, Some(data.join("workspaces.json")));
        rusterm::slow_record::count_every(Duration::from_secs(60));
        window.settle(Duration::from_millis(1500));
        let mut gpu = Picture::new(&mut window, scale);
        let lines = || {
            let text = std::fs::read_to_string(&counts).unwrap_or_default();
            text.lines().map(str::to_owned).collect::<Vec<_>>()
        };
        let (mut pictures, mut costs) = (Vec::new(), Vec::<Cost>::new());
        let working = &others[..working];
        let spins = prints.then_some(shown);
        let mut all = working.to_vec();
        all.extend(spins);
        let load_before = load();
        // The first line has the start of the window. The second one counts.
        let end = Instant::now() + Duration::from_secs(150);
        std::thread::scope(|scope| {
            let (daemon, client, all) = (&daemon, &client, &all);
            scope.spawn(move || agents(daemon, client, all, spins, end));
            let (mut wakes, mut last) = (0, Instant::now());
            while lines().len() < 2 && Instant::now() < end {
                std::thread::sleep((last + APART).saturating_duration_since(Instant::now()));
                if window
                    .wakes
                    .recv_timeout(Duration::from_millis(250))
                    .is_err()
                {
                    // A turn that ends writes the line when its time is over.
                    continue;
                }
                last = Instant::now();
                wakes += 1;
                rusterm::slow_record::turn(|| costs.push(window.run()));
                if wakes % SAMPLE == 0 {
                    pictures.push(gpu.draw(&window).0);
                }
            }
        });
        let line = lines().pop().expect("a count");
        // All the wakes, those of the first line too.
        let each = |part: fn(&Cost) -> Duration| {
            let sum: Duration = costs.iter().map(part).sum();
            sum.as_secs_f64() * 1000. / costs.len().max(1) as f64
        };
        println!(
            "\neach of {} wakes, ms mean: before view {:.2}, view {:.2}, diff {:.2}, layout {:.2}",
            costs.len(),
            each(|cost| cost.wake),
            each(|cost| cost.view),
            each(|cost| cost.build.saturating_sub(cost.view)),
            each(|cost| cost.layout),
        );
        println!(
            "\nwindow {}x{} at scale {scale}: {} other tabs work, the one in view {}, \
             load {load_before:.0}-{:.0}, picture (thread, ms median/slowest) {}\n{line}",
            size.0,
            size.1,
            working.len(),
            if prints { "prints" } else { "is quiet" },
            load(),
            spread(pictures),
        );
        window.settle(Duration::from_millis(500));
    }
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
#[ignore = "a measurement, run in an optimized build and alone"]
fn what_wakes_a_small_window() {
    what_wakes_the_window("wakes-small", SIZES[0], 2.);
}
