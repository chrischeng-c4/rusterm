//! The layout of the Tab Inspector, measured with the fonts of the app.

#[path = "support/home.rs"]
mod home;

use std::time::Instant;

use rusterm::{Program, Rusterm, Session, Status, Workspace};
use surface::{Rect, TextMeasurer as _};
use surface_app::{Event, Runtime};
use surface_wgpu::TextSystem;
use weave_desktop::WeaveApp;

const TITLE: &str = "Move the session tokens to the new store";
const NAME: &str = "session-token-migration";
const MESSAGE: &str = "Allow running cargo test --locked?";

struct Window {
    runtime: Runtime<WeaveApp>,
    fonts: TextSystem,
    size: (f32, f32),
}

impl Window {
    fn open(size: (f32, f32), program: Program, fill: impl FnOnce(&mut Session)) -> Self {
        let mut session = Session::new("~/dev/app", Some("main"), program, Status::Waiting);
        fill(&mut session);
        let mut rusterm = Rusterm::new(vec![Workspace::new("home", vec![session])]);
        rusterm.inspector_open = true;
        Self::showing(size, rusterm)
    }

    fn showing(size: (f32, f32), rusterm: Rusterm) -> Self {
        let mut fonts = TextSystem::default();
        for font in rusterm::fonts() {
            fonts.add_font(font);
        }
        let runtime = Runtime::new(rusterm::app(|| {}, rusterm)).expect("a window");
        let mut window = Self {
            runtime,
            fonts,
            size,
        };
        window.draw();
        window
    }

    fn draw(&mut self) {
        for _ in 0..4 {
            self.runtime
                .render_extended(self.size.0, self.size.1, &mut self.fonts)
                .expect("a frame");
        }
    }

    fn bounds_of(&self, node: surface::NodeId) -> Rect {
        self.runtime.computed().expect("a layout").nodes[node.index()].bounds
    }

    fn bounds(&self, id: &str) -> Rect {
        let node = self.runtime.dom().by_id(id);
        self.bounds_of(node.unwrap_or_else(|| panic!("no {id}")))
    }

    /// The texts that are drawn under the node `id`, with their place.
    fn texts(&self, id: &str) -> Vec<(String, Rect, f32)> {
        let dom = self.runtime.dom();
        let mut left = vec![dom.by_id(id).unwrap_or_else(|| panic!("no {id}"))];
        let mut found = Vec::new();
        let mut fonts = TextSystem::default();
        for font in rusterm::fonts() {
            fonts.add_font(font);
        }
        while let Some(node) = left.pop() {
            let data = dom.get(node).unwrap();
            if let Some(text) = data.text_value() {
                let (natural, _) = fonts.measure_text(text, &data.style().text_style(), None);
                found.push((text.to_owned(), self.bounds_of(node), natural));
            }
            let children: Vec<_> = dom.children(node).collect();
            left.extend(children.into_iter().rev());
        }
        found
    }
}

fn agent(session: &mut Session) {
    session.reported = true;
    session.status_since = Some(Instant::now());
    session.task_title = Some(TITLE.to_owned());
    session.task_message = Some(MESSAGE.to_owned());
    session.session_name = Some(NAME.to_owned());
    session.progress = Some(72);
    session.subtasks = 2;
}

fn bottom(rect: Rect) -> f32 {
    rect.y + rect.height
}

#[test]
fn the_panel_reaches_from_the_context_row_to_the_bottom_of_the_terminal() {
    let agent_tab = Window::open((1280., 800.), Program::Claude, agent);
    let shell_tab = Window::open((1280., 800.), Program::Shell, |_| {});
    for window in [agent_tab, shell_tab] {
        let (panel, row) = (window.bounds("inspector-pane"), window.bounds("info"));
        let terminal = window.bounds("terminal");
        assert!((panel.y - row.y).abs() < 0.5, "{panel:?} {row:?}");
        assert!(
            (bottom(panel) - bottom(terminal)).abs() < 0.5,
            "{panel:?} {terminal:?}"
        );
    }
}

#[test]
fn a_title_a_name_and_a_message_that_fit_are_not_cut() {
    let window = Window::open((1280., 800.), Program::Claude, agent);
    for (id, whole) in [
        ("info-task-summary", TITLE),
        ("info-session-name", NAME),
        ("inspector-status-detail", MESSAGE),
    ] {
        let texts = window.texts(id);
        assert_eq!(texts[0].0, whole, "{id}");
        assert!(texts[0].2 <= texts[0].1.width + 0.5, "{id}: {texts:?}");
    }
}

#[test]
fn wide_text_is_cut_inside_the_panel() {
    for letter in ["W", "M", "@", "長", "😀", "m"] {
        let long = letter.repeat(100);
        let window = Window::open((1280., 800.), Program::Claude, |session| {
            agent(session);
            session.task_title = Some(long.clone());
            session.task_message = Some(long.clone());
            session.session_name = Some(long.clone());
        });
        let panel = window.bounds("inspector-pane");
        for id in [
            "info-task-summary",
            "info-session-name",
            "inspector-status-detail",
        ] {
            let (text, at, natural) = window.texts(id).remove(0);
            assert!(text.ends_with('…'), "{id} {letter}: {text}");
            assert!(
                at.x + natural <= panel.x + panel.width - 16. + 0.5,
                "{id} {letter}: {natural} from {at:?} in {panel:?}"
            );
            assert!(at.height <= 24., "{id} {letter} wraps: {at:?}");
        }
    }
}

#[test]
fn the_percentage_ends_at_the_edge_of_the_content() {
    for percent in [0, 72, 100] {
        let window = Window::open((1280., 800.), Program::Claude, |session| {
            agent(session);
            session.progress = Some(percent);
        });
        let panel = window.bounds("inspector-pane");
        let (text, at, natural) = window.texts("osc7501-progress").remove(0);
        assert_eq!(text, format!("{percent}%"));
        // #539 section layout: 8px outer column padding + 10px card body padding = 18px.
        let edge = panel.x + panel.width - 18.;
        assert!((at.x + at.width - edge).abs() < 0.5, "{at:?} {edge}");
        // The words are at the right of their box.
        assert!(at.width <= natural + 1., "{natural} {at:?}");
    }
}

#[test]
fn every_control_of_a_low_window_can_be_reached() {
    // #539: header and status line stay fixed at the top; scrolling inside the
    // visible sections column brings every control into view.
    for over in ["inspector-scroll", "inspector-section-overview"] {
        let mut window = Window::open((1120., 300.), Program::Claude, agent);
        let panel = window.bounds("inspector-pane");
        assert!(
            bottom(window.bounds("status-bar")) <= 300.5,
            "stays on screen"
        );
        assert!((bottom(panel) - bottom(window.bounds("terminal"))).abs() < 0.5);
        let close = window.bounds("inspector-close-btn");
        let status = window.bounds("inspector-status");
        assert!(bottom(window.bounds("info-auto-nudge")) > bottom(panel));
        let at = window.bounds(over);
        window
            .runtime
            .dispatch(Event::Scroll {
                x: at.x + at.width / 2.,
                y: at.y + at.height / 2.,
                delta_x: 0.,
                delta_y: 1000.,
            })
            .expect("a scroll");
        window.draw();
        let pill = window.bounds("info-auto-nudge");
        assert!(
            bottom(pill) <= bottom(panel) + 0.5,
            "{over}: {pill:?} {panel:?}"
        );
        assert_eq!(window.bounds("inspector-close-btn"), close, "stays");
        assert_eq!(window.bounds("inspector-status"), status, "stays");
    }
}

/// The columns of the terminal, as the shortcut bar says them.
fn columns(runtime: &Runtime<WeaveApp>) -> Option<u32> {
    let dom = runtime.dom();
    let mut left = vec![dom.by_id("status-bar")?];
    while let Some(node) = left.pop() {
        let name = dom.get(node).unwrap().name();
        if let Some((columns, _)) = name.split_once(" × ") {
            return columns.parse().ok();
        }
        left.extend(dom.children(node));
    }
    None
}

#[test]
fn a_terminal_beside_the_panel_has_60_columns_or_more() {
    let launch = || {
        Ok(rusterm::Launch {
            options: rusterm::terminal::SpawnOptions::new("/bin/sh", "/").args(["-c", "read x"]),
            fallback: false,
        })
    };
    let app = rusterm::live_app(|| {}, launch, surface_platform::Clipboard::memory());
    let mut runtime = Runtime::new(app).expect("a window");
    let mut fonts = TextSystem::default();
    for font in rusterm::fonts() {
        fonts.add_font(font);
    }
    let mut settle = |runtime: &mut Runtime<WeaveApp>, width: f32| {
        for _ in 0..20 {
            runtime.wake().expect("a wake");
            runtime
                .render_extended(width, 800., &mut fonts)
                .expect("a frame");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    settle(&mut runtime, 1280.);
    runtime
        .activate("inspector-toggle-btn")
        .expect("the button");
    let mut shown = Vec::new();
    for width in [1280., 1140., 1116., 1115., 1100., 1084.] {
        settle(&mut runtime, width);
        if runtime.dom().by_id("inspector-pane").is_some() {
            let columns = columns(&runtime).expect("the size of the terminal");
            assert!(columns >= 60, "{columns} columns at {width}");
            shown.push(width);
        }
    }
    assert_eq!(shown, [1280., 1140., 1116.]);
}

/// The header is as wide as the panel, so its button is at the right edge.
fn assert_close_button_in_place(panel: Rect, close: Rect, what: &str) {
    let edge = panel.x + panel.width - 16.;
    assert!(
        (close.x + close.width - edge).abs() < 0.5,
        "{what}: {close:?} in {panel:?}"
    );
}

#[test]
fn a_name_of_any_letter_leaves_the_close_button_in_place() {
    let one = ('!'..='~').chain(['é', 'Ш', '—', '長']);
    let pairs = ["a/", "a\"", "a'", "f\\", "k/"].map(str::to_owned);
    for letter in one.map(String::from).chain(pairs) {
        let long = letter.repeat(100);
        // The name of the session, and the name of the folder without one.
        for name in [Some(long.clone()), None] {
            let mut session = Session::new(&long, Some(&long), Program::Claude, Status::Waiting);
            // The folder of a path is its last part.
            session.session_name = name;
            let mut rusterm = Rusterm::new(vec![Workspace::new("home", vec![session])]);
            rusterm.inspector_open = true;
            let window = Window::showing((1280., 800.), rusterm);
            assert_close_button_in_place(
                window.bounds("inspector-pane"),
                window.bounds("inspector-close-btn"),
                &letter,
            );
        }
    }
}

#[test]
fn a_long_name_of_the_shell_leaves_the_close_button_in_place() {
    let folder = std::env::temp_dir().join(format!("rusterm-shell-name-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let shell = folder.join("customer-checkout-platform-development-shell");
    let _ = std::fs::remove_file(&shell);
    std::os::unix::fs::symlink("/bin/sh", &shell).unwrap();
    let launch = move || {
        Ok(rusterm::Launch {
            options: rusterm::terminal::SpawnOptions::new(&shell, "/").args(["-c", "read x"]),
            fallback: true,
        })
    };
    let app = rusterm::live_app(|| {}, launch, surface_platform::Clipboard::memory());
    let mut fonts = TextSystem::default();
    for font in rusterm::fonts() {
        fonts.add_font(font);
    }
    let mut window = Window {
        runtime: Runtime::new(app).expect("a window"),
        fonts,
        size: (1280., 800.),
    };
    window.draw();
    window
        .runtime
        .activate("inspector-toggle-btn")
        .expect("the button");
    window.draw();
    let (words, _, _) = window.texts("info-agent").remove(0);
    assert!(words.starts_with("Shell · customer-"), "{words}");
    assert_close_button_in_place(
        window.bounds("inspector-pane"),
        window.bounds("inspector-close-btn"),
        &words,
    );
    let _ = std::fs::remove_dir_all(&folder);
}
