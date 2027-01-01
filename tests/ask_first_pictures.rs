//! Pictures of the #537 "Ask the agent first" and stop confirmation states,
//! drawn on the GPU with Rusterm's real fonts. Set `RUSTERM_TEST_PICTURES` to a
//! temporary folder and run with `--ignored --nocapture`.

#[path = "support/home.rs"]
mod home;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::cli::send_request;
use rusterm::terminal::SpawnOptions;
use rusterm::Launch;
use serde_json::{json, Value};
use surface_app::Runtime;
use surface_platform::Clipboard;
use surface_wgpu::Renderer;
use weave_desktop::WeaveApp;

const BIN: &str = env!("CARGO_BIN_EXE_rusterm");
const LIMIT: Duration = Duration::from_secs(20);
const WIDE: (f32, f32) = (1180., 720.);
const NARROW: (f32, f32) = (760., 720.);

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn socket_path(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = PathBuf::from(format!(
        "/tmp/rt-pic-{label}-{}-{n}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

fn gpu_renderer() -> Renderer {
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
    renderer
}

fn save_bmp(
    renderer: &mut Renderer,
    folder: &Path,
    name: &str,
    runtime: &mut Runtime<WeaveApp>,
    size: (f32, f32),
) {
    runtime.set_viewport(size.0, size.1).expect("viewport");
    let mut list = None;
    for _ in 0..8 {
        list = Some(
            runtime
                .render_extended(size.0, size.1, &mut renderer.text)
                .expect("frame"),
        );
        if !runtime.needs_frame() {
            break;
        }
    }
    let list = list.expect("list");
    let px = (size.0 as u32 * 2, size.1 as u32 * 2);
    let shot = renderer
        .capture_extended(&list, px.0, px.1, 2.)
        .expect("capture");
    let mut file = b"BM".to_vec();
    let length = 54 + shot.rgba.len() as u32;
    for word in [length, 0, 54, 40, shot.width, shot.height] {
        file.extend(word.to_le_bytes());
    }
    file.extend([1, 0, 32, 0]);
    file.extend([0; 24]);
    for row in shot.rgba.chunks(shot.width as usize * 4).rev() {
        for pixel in row.chunks(4) {
            file.extend([pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    std::fs::write(folder.join(format!("{name}.bmp")), file).unwrap();
    println!("wrote {name}.bmp ({}x{})", shot.width, shot.height);
}

#[derive(Clone)]
struct Caller {
    socket: PathBuf,
    session: u64,
    profile: String,
}

impl Caller {
    fn ask(&self, question: &Value) -> Child {
        let mut cmd = Command::new(BIN);
        cmd.alone()
            .env("RUSTERM_SOCKET", &self.socket)
            .env("RUSTERM_SESSION_ID", self.session.to_string())
            .env("RUSTERM_PROFILE_ID", &self.profile)
            .arg("ask")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("rusterm ask");
        let _ = child
            .stdin
            .take()
            .unwrap()
            .write_all(question.to_string().as_bytes());
        child
    }
}

struct ShotWindow {
    harness: weave_desktop::testing::Harness,
    renderer: Renderer,
    socket: PathBuf,
}

impl ShotWindow {
    fn open(size: (f32, f32)) -> Self {
        let socket = socket_path("win");
        let daemon = socket_path("daemon");
        let for_app = socket.clone();
        let clipboard = Clipboard::memory();
        let notifier: Arc<dyn rusterm::notify::Notifier> = Arc::new(rusterm::notify::NoopNotifier);
        let harness = weave_desktop::testing::Harness::open(size.0, size.1, move |wake| {
            rusterm::sign_in_env_of_the_next_window(vec![], Duration::from_secs(1));
            rusterm::live_app_with_daemon_and_control(
                move || wake.wake(),
                || {
                    let mut options = SpawnOptions::new("/bin/sh", "/tmp")
                        .env("PATH", "/usr/bin:/bin")
                        .env("PS1", "$ ");
                    options.alone();
                    Ok(Launch {
                        options,
                        fallback: false,
                    })
                },
                clipboard.clone(),
                None,
                Arc::clone(&notifier),
                daemon.clone(),
                Some(for_app.clone()),
            )
        });
        Self {
            harness,
            renderer: gpu_renderer(),
            socket,
        }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let socket = self.socket.clone();
        let name = method.to_owned();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || tx.send(send_request(&socket, &name, params)));
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Ok(result) = rx.try_recv() {
                return result.unwrap_or_else(|why| panic!("{method}: {why}"));
            }
            assert!(Instant::now() < deadline, "no answer to {method}");
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn first_caller(&mut self) -> Caller {
        let deadline = Instant::now() + LIMIT;
        loop {
            let tabs = self.rpc("tab.list", json!({}));
            let tab = &tabs["tabs"][0];
            if let Some(session) = tab["session_id"].as_u64() {
                return Caller {
                    socket: self.socket.clone(),
                    session,
                    profile: tab["profile_id"].as_str().expect("profile").to_owned(),
                };
            }
            assert!(Instant::now() < deadline, "shell did not start");
            self.harness.take_wake(Duration::from_millis(20));
        }
    }

    fn open_tab(&mut self, name: &str, focus: bool) -> Caller {
        let before: Vec<u64> = self.rpc("tab.list", json!({}))["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["session_id"].as_u64())
            .collect();
        self.rpc("tab.open", json!({"focus": focus, "session_name": name}));
        let deadline = Instant::now() + LIMIT;
        loop {
            let tabs = self.rpc("tab.list", json!({}));
            if let Some(tab) = tabs["tabs"].as_array().unwrap().iter().find(|t| {
                t["session_id"]
                    .as_u64()
                    .is_some_and(|id| !before.contains(&id))
            }) {
                return Caller {
                    socket: self.socket.clone(),
                    session: tab["session_id"].as_u64().unwrap(),
                    profile: tab["profile_id"].as_str().unwrap().to_owned(),
                };
            }
            assert!(Instant::now() < deadline, "new tab did not start");
            self.harness.take_wake(Duration::from_millis(20));
        }
    }

    fn shows(&mut self, id: &str) {
        let deadline = Instant::now() + LIMIT;
        loop {
            self.harness.draw();
            if self.harness.runtime().dom().by_id(id).is_some() {
                return;
            }
            assert!(Instant::now() < deadline, "missing {id}");
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn press(&mut self, id: &str) {
        self.shows(id);
        let deadline = Instant::now() + LIMIT;
        while self.harness.runtime_mut().activate(id).is_err() {
            assert!(Instant::now() < deadline, "cannot press {id}");
            self.harness.take_wake(Duration::from_millis(20));
            self.harness.draw();
        }
        self.harness.draw();
    }

    fn open_questions(&mut self) {
        if self
            .harness
            .runtime()
            .dom()
            .by_id("inspector-pane")
            .is_none()
        {
            self.press("inspector-toggle-btn");
        }
        self.shows("inspector-pane");
        self.shows("inspector-section-questions");
        if self
            .harness
            .runtime()
            .dom()
            .by_id("inspector-questions")
            .is_none()
        {
            self.press("inspector-section-questions");
        }
        self.shows("inspector-questions");
    }

    fn capture(&mut self, folder: &Path, name: &str, size: (f32, f32)) {
        self.harness.resize(size.0, size.1);
        self.harness.draw();
        self.open_questions();
        save_bmp(
            &mut self.renderer,
            folder,
            name,
            self.harness.runtime_mut(),
            size,
        );
    }

    fn finish_child(&mut self, mut child: Child) {
        let deadline = Instant::now() + LIMIT;
        loop {
            if child.try_wait().expect("wait").is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "child hung");
            self.harness.take_wake(Duration::from_millis(10));
            self.harness.draw();
        }
        let mut s = String::new();
        let _ = child.stdout.take().unwrap().read_to_string(&mut s);
    }
}

fn delete_q() -> Value {
    json!({"questions": [{
        "name": "Old data",
        "question": "Delete the 14 old test records, or archive them first?",
        "options": [
            {"label": "Archive them first", "description": "Can be restored at any time.", "recommended": true},
            {"label": "Delete them", "description": "Cannot be undone."}
        ]
    }]})
}

fn many_q() -> Value {
    json!({"questions": [
        {
            "name": "Old data",
            "question": "Delete the 14 old test records, or archive them first?",
            "options": [
                {"label": "Archive them first", "description": "Can be restored at any time.", "recommended": true},
                {"label": "Delete them", "description": "Cannot be undone."}
            ]
        },
        {
            "name": "Name",
            "question": "Which branch name?",
            "options": [{"label": "clean-data"}, {"label": "archive-old"}]
        },
        {
            "name": "Tests",
            "question": "Run slow tests too?",
            "options": [{"label": "Yes"}, {"label": "Skip"}]
        }
    ]})
}

#[test]
#[ignore = "draws on a GPU and writes pictures"]
fn ask_first_and_stop_pictures() {
    let folder = PathBuf::from(std::env::var_os("RUSTERM_TEST_PICTURES").expect("folder"));
    std::fs::create_dir_all(&folder).expect("mkdir");

    let mut win = ShotWindow::open(WIDE);
    let console = win.first_caller();
    win.rpc(
        "tab.rename",
        json!({"session_id": console.session, "session_name": "console"}),
    );

    // 1. must (with Ask the agent first button) + ask-first + close (wide & narrow)
    let q = console.ask(&delete_q());
    win.shows("inspector-waiting-dot");
    win.open_questions();
    win.shows("ask-first");
    win.capture(&folder, "must-wide", WIDE);

    win.press("ask-first");
    win.shows("ask-back-input");
    win.capture(&folder, "ask-first-wide", WIDE);
    win.capture(&folder, "ask-first-narrow", NARROW);

    win.harness.resize(WIDE.0, WIDE.1);
    win.open_questions();
    win.press("ask-close");
    win.shows("ask-stop-bar");
    win.capture(&folder, "close-wide", WIDE);
    win.capture(&folder, "close-narrow", NARROW);

    // Outcome: stopped
    win.press("ask-stop-confirm");
    win.finish_child(q);
    win.harness.resize(WIDE.0, WIDE.1);
    win.open_questions();
    win.shows("ask-outcome");
    win.capture(&folder, "outcome-stopped", WIDE);

    // 2. Outcome: asked_back
    let q2 = console.ask(&delete_q());
    win.shows("ask-first");
    win.press("ask-first");
    win.press("ask-back-input");
    win.harness
        .runtime_mut()
        .dispatch(surface_app::Event::Text("What counts as old?".into()))
        .expect("text");
    win.harness.draw();
    win.press("ask-back-send");
    win.finish_child(q2);
    win.open_questions();
    win.shows("ask-outcome");
    win.capture(&folder, "outcome-asked-back", WIDE);

    // 3. many (3 questions, Pending 1 / 2) wide & narrow
    let m1 = console.ask(&many_q());
    let m2 = console.ask(&delete_q());
    win.shows("ask-first");
    win.capture(&folder, "many-wide", WIDE);
    win.capture(&folder, "many-narrow", NARROW);
    win.harness.resize(WIDE.0, WIDE.1);
    win.open_questions();
    win.press("ask-close");
    win.press("ask-stop-confirm");
    win.finish_child(m1);
    win.press("ask-close");
    win.press("ask-stop-confirm");
    win.finish_child(m2);

    // 4. console (forwarded from two workers) wide & narrow
    let w1 = win.open_tab("checkout:login", false);
    let w2 = win.open_tab("checkout:tests", false);
    let f1 = w1.ask(&delete_q());
    let f2 = w2.ask(&delete_q());
    win.open_questions();
    win.shows("ask-source");
    win.capture(&folder, "console-wide", WIDE);
    win.capture(&folder, "console-narrow", NARROW);
    win.press("ask-close");
    win.press("ask-stop-confirm");
    win.finish_child(f1);
    win.press("ask-close");
    win.press("ask-stop-confirm");
    win.finish_child(f2);
}
