//! The numbers that a new Surface and Weave can change (#436): the view and the
//! full layout of a window with 30 tabs with their text measures, the way from
//! a key to a finished picture, and the memory after it. A new screen of text
//! is in `tests/first_draw_time.rs`. No window is opened. It prints and checks
//! no time.
//! `cargo test --release --test surface_update_cost -- --ignored --nocapture --test-threads=1`

mod support;

use std::collections::HashMap;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use rusterm::{Launch, Program, Rusterm, Session, Status, Workspace};
use support::{sh, PATIENCE};
use surface::{
    CellMetrics, TextAlignment, TextLayout, TextMeasurer, TextSpan, TextStyle, TextWrap,
    WrappedMeasure,
};
use surface_app::{Application as _, Event, Runtime};
use surface_platform::Clipboard;
use surface_wgpu::Renderer;
use weave_desktop::WeaveApp;

const SAMPLES: usize = 30;
const TABS: usize = 30;
const SIZE: (f32, f32) = (1440., 900.);

/// A text system that counts what it is asked to measure.
struct Counting {
    renderer: Renderer,
    measures: usize,
    by_text: HashMap<String, usize>,
}

impl Counting {
    fn count(&mut self, text: &str) {
        self.measures += 1;
        *self.by_text.entry(text.to_owned()).or_default() += 1;
    }
}

impl TextMeasurer for Counting {
    fn measure(&mut self, text: &str, size: f32, width: Option<f32>) -> (f32, f32) {
        self.count(text);
        self.renderer.text.measure(text, size, width)
    }
    fn measure_text(&mut self, text: &str, style: &TextStyle, width: Option<f32>) -> (f32, f32) {
        self.count(text);
        self.renderer.text.measure_text(text, style, width)
    }
    fn measure_spans(
        &mut self,
        spans: &[TextSpan],
        style: &TextStyle,
        width: Option<f32>,
    ) -> (f32, f32) {
        self.count(
            &spans
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>(),
        );
        self.renderer.text.measure_spans(spans, style, width)
    }
    fn measure_wrapped(
        &mut self,
        text: &str,
        style: &TextStyle,
        wrap: TextWrap,
        width: Option<f32>,
    ) -> WrappedMeasure {
        self.count(text);
        self.renderer.text.measure_wrapped(text, style, wrap, width)
    }
    fn cell_metrics(&mut self, style: &TextStyle) -> CellMetrics {
        self.renderer.text.cell_metrics(style)
    }
    fn text_layout(&mut self, text: &str, size: f32, width: Option<f32>) -> TextLayout {
        self.count(text);
        self.renderer.text.text_layout(text, size, width)
    }
    fn text_layout_styled(
        &mut self,
        text: &str,
        style: &TextStyle,
        width: Option<f32>,
    ) -> TextLayout {
        self.count(text);
        self.renderer.text.text_layout_styled(text, style, width)
    }
    fn text_layout_aligned_styled(
        &mut self,
        text: &str,
        style: &TextStyle,
        width: f32,
        alignment: TextAlignment,
    ) -> TextLayout {
        self.count(text);
        self.renderer
            .text
            .text_layout_aligned_styled(text, style, width, alignment)
    }
}

/// A renderer with the fonts that the app adds itself.
fn measurer() -> Counting {
    let instance = wgpu::Instance::default();
    let adapter = pollster::block_on(Renderer::request(&instance, None)).expect("a GPU");
    let mut renderer = pollster::block_on(Renderer::new(&adapter, wgpu::TextureFormat::Rgba8Unorm))
        .expect("a renderer");
    for font in rusterm::fonts() {
        renderer.text.add_shared_font(Arc::new(font));
    }
    for path in rusterm::system_fallback_font_paths() {
        let _ = renderer.text.add_font_file(path);
    }
    Counting {
        renderer,
        measures: 0,
        by_text: HashMap::new(),
    }
}

fn thirty_tabs() -> Rusterm {
    let tabs = (0..TABS)
        .map(|t| {
            let status = [Status::Idle, Status::Running, Status::Waiting][t % 3];
            Session::new(
                &format!("~/dev/project-{t}"),
                Some("feature/a-longer-branch"),
                Program::Claude,
                status,
            )
        })
        .collect();
    Rusterm::new(vec![Workspace::new("thirty", tabs)])
}

fn load() -> f64 {
    let mut loads = [0.];
    // SAFETY: room for the one value that is asked for.
    unsafe { libc::getloadavg(loads.as_mut_ptr(), 1) };
    loads[0]
}

fn median(mut values: Vec<f64>) -> (f64, f64) {
    values.sort_by(f64::total_cmp);
    (values[0], values[values.len() / 2])
}

fn footprint_mb() -> f64 {
    // SAFETY: plain data, filled in by the call that the flavor names.
    unsafe {
        let mut info: libc::rusage_info_v2 = std::mem::zeroed();
        let status = libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V2,
            (&mut info as *mut libc::rusage_info_v2).cast(),
        );
        assert_eq!(status, 0);
        info.ri_phys_footprint as f64 / 1e6
    }
}

fn ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1e3
}

fn view_and_layout(measure: &mut Counting) {
    let app: WeaveApp = rusterm::app(|| {}, thirty_tabs());
    let mut view = Vec::new();
    for _ in 0..SAMPLES {
        let start = Instant::now();
        let made = app.view();
        view.push(ms(start));
        drop(made);
    }
    let (mut layout, mut counts) = (Vec::new(), Vec::new());
    let mut last = None;
    for _ in 0..SAMPLES {
        // A new runtime has no layout from before.
        let mut runtime = Runtime::new(rusterm::app(|| {}, thirty_tabs())).expect("a window");
        measure.measures = 0;
        measure.by_text.clear();
        let start = Instant::now();
        runtime
            .render_extended(SIZE.0, SIZE.1, measure)
            .expect("a frame");
        layout.push(ms(start));
        counts.push(measure.measures);
        last = Some(runtime);
    }
    most_measured(measure, &last.expect("a window"));
    let (low, mid) = median(view);
    println!("view of {TABS} tabs: lowest {low:.3} median {mid:.3} ms, text measures 0");
    let (low, mid) = median(layout);
    counts.sort_unstable();
    println!(
        "first layout and paint list of {TABS} tabs: lowest {low:.3} median {mid:.3} ms, \
         text measures median {}",
        counts[counts.len() / 2]
    );
}

/// The ten texts of the window that one layout measured most, each with the
/// depth of the first node in the tree that has it.
fn most_measured(measure: &Counting, runtime: &Runtime<WeaveApp>) {
    let dom = runtime.dom();
    let mut depths: HashMap<String, usize> = HashMap::new();
    let mut left = vec![(dom.by_id("window").expect("the window"), 0)];
    while let Some((id, depth)) = left.pop() {
        if let Some(text) = dom.get(id).expect("a node").text_value() {
            depths.entry(text.to_owned()).or_insert(depth);
        }
        let children: Vec<_> = dom.children(id).collect();
        left.extend(children.into_iter().rev().map(|child| (child, depth + 1)));
    }
    let mut most: Vec<_> = measure.by_text.iter().collect();
    most.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    println!(
        "measured in the last layout: {} different texts",
        most.len()
    );
    for (text, times) in most.iter().take(10) {
        let depth = depths.get(*text).map_or("-".to_owned(), usize::to_string);
        let short: String = text.chars().take(40).collect();
        println!("  {times:>3} times, depth {depth:>2}: {short:?}");
    }
}

/// From a key to the picture that shows it: through the program in the tab,
/// the view, the layout, the GPU and the copy of the picture back.
fn key_to_picture(measure: &mut Counting) {
    let (wake, woken) = mpsc::channel();
    let app = rusterm::live_app(
        move || {
            let _ = wake.send(());
        },
        || {
            Ok(Launch {
                options: sh("stty -echo -icanon; echo ready; exec cat"),
                fallback: false,
            })
        },
        Clipboard::memory(),
    );
    let mut runtime = Runtime::new(app).expect("a window");
    let mut frame = |runtime: &mut Runtime<WeaveApp>, measure: &mut Counting| {
        runtime
            .render_extended(SIZE.0, SIZE.1, measure)
            .expect("a frame")
    };
    let shown = |runtime: &Runtime<WeaveApp>| {
        let dom = runtime.dom();
        dom.by_id("terminal-grid-0")
            .and_then(|id| dom.get(id).ok())
            .and_then(|node| node.cell_grid_value())
            .map(|grid| grid.text())
            .unwrap_or_default()
    };
    let mut until = |runtime: &mut Runtime<WeaveApp>, measure: &mut Counting, want: &str| {
        let end = Instant::now() + PATIENCE;
        while !shown(runtime).contains(want) {
            assert!(Instant::now() < end, "no {want:?} on the screen");
            if woken.recv_timeout(Duration::from_millis(100)).is_ok() {
                runtime.wake().expect("a view");
                // The window draws after each wake, and learns its size there.
                frame(runtime, measure);
            }
        }
    };
    frame(&mut runtime, measure);
    until(&mut runtime, measure, "ready");

    let (mut seen, mut whole) = (Vec::new(), Vec::new());
    let mut typed = String::new();
    for sample in 0..SAMPLES {
        std::thread::sleep(Duration::from_millis(50));
        let letter = char::from(b'a' + (sample % 26) as u8);
        typed.push(letter);
        let start = Instant::now();
        runtime
            .dispatch(Event::Text(letter.to_string()))
            .expect("the text is taken");
        until(&mut runtime, measure, &typed);
        seen.push(ms(start));
        let list = frame(&mut runtime, measure);
        let size = (SIZE.0 as u32 * 2, SIZE.1 as u32 * 2);
        measure
            .renderer
            .capture_extended(&list, size.0, size.1, 2.)
            .expect("a picture");
        whole.push(ms(start));
    }
    let (low, mid) = median(seen);
    println!("key to the screen in the view: lowest {low:.2} median {mid:.2} ms");
    let (low, mid) = median(whole);
    println!("key to the finished picture:   lowest {low:.2} median {mid:.2} ms");
}

#[test]
#[ignore = "prints numbers, checks nothing"]
fn what_the_window_costs() {
    let mut measure = measurer();
    println!("{SAMPLES} samples each, load {:.1}", load());
    view_and_layout(&mut measure);
    key_to_picture(&mut measure);
    println!("memory of this process: {:.1} MB", footprint_mb());
    println!("load at the end {:.1}", load());
}
