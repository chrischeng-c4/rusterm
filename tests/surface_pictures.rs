//! Pictures of the window and of its menus, drawn on the GPU with no window
//! and with the fonts that Rusterm uses (#410). `RUSTERM_TEST_PICTURES` is the
//! folder for them. Run with `--ignored --nocapture`.

#[path = "support/home.rs"]
mod home;

use std::path::{Path, PathBuf};

use rusterm::{Program, Rusterm, Session, Status, Workspace};
use surface::{ExtendedDisplayList, Rect};
use surface_app::{Modifiers, PointerButton, PointerInput, PointerPhase, Runtime};
use surface_wgpu::Renderer;
use weave_desktop::WeaveApp;

/// The window of a picture, in points. The picture has twice as many pixels.
const SIZE: (f32, f32) = (900., 600.);

fn sample(workspaces: usize, tabs: usize) -> Rusterm {
    Rusterm::new(
        (0..workspaces)
            .map(|w| {
                let tabs = (0..tabs)
                    .map(|t| {
                        Session::new(&format!("/tmp/p{t}"), None, Program::Claude, Status::Idle)
                    })
                    .collect();
                Workspace::new(&format!("workspace-{w}"), tabs)
            })
            .collect(),
    )
}

/// A window with the real fonts: its frames are drawn with them.
struct Shot {
    runtime: Runtime<WeaveApp>,
    renderer: Renderer,
    size: (f32, f32),
}

impl Shot {
    fn open(size: (f32, f32), rusterm: Rusterm) -> Self {
        let instance = wgpu::Instance::default();
        let adapter = pollster::block_on(Renderer::request(&instance, None)).expect("a GPU");
        let mut renderer =
            pollster::block_on(Renderer::new(&adapter, wgpu::TextureFormat::Rgba8Unorm))
                .expect("a renderer");
        for font in rusterm::fonts() {
            renderer.text.add_shared_font(std::sync::Arc::new(font));
        }
        for path in rusterm::system_fallback_font_paths() {
            let _ = renderer.text.add_font_file(path);
        }
        let mut runtime = Runtime::new(rusterm::app(|| {}, rusterm)).expect("a view");
        runtime.set_viewport(size.0, size.1).expect("a size");
        let mut shot = Self {
            runtime,
            renderer,
            size,
        };
        shot.frame();
        shot
    }

    /// Draws frames until the view has settled, and returns the last one.
    fn frame(&mut self) -> ExtendedDisplayList {
        let mut list = None;
        for _ in 0..8 {
            let (width, height) = self.size;
            list = Some(
                self.runtime
                    .render_extended(width, height, &mut self.renderer.text)
                    .expect("a frame"),
            );
            if !self.runtime.needs_frame() {
                break;
            }
        }
        list.expect("a frame")
    }

    fn bounds(&self, id: &str) -> Rect {
        let node = self
            .runtime
            .dom()
            .by_id(id)
            .unwrap_or_else(|| panic!("no node {id} is shown"));
        self.runtime.computed().expect("a layout").nodes[node.index()].bounds
    }

    /// Right-clicks the node at a point given as fractions of its box.
    fn right_click(&mut self, id: &str, fx: f32, fy: f32) {
        let b = self.bounds(id);
        let position = (b.x + b.width * fx, b.y + b.height * fy);
        for phase in [PointerPhase::Down, PointerPhase::Up] {
            self.runtime
                .dispatch_pointer_input(PointerInput {
                    phase,
                    button: Some(PointerButton::Secondary),
                    position,
                    bounds: Rect::default(),
                    modifiers: Modifiers::default(),
                    click_count: 1,
                })
                .unwrap();
        }
    }

    /// Writes the picture of the frame as a bitmap, with twice the pixels.
    fn write(&mut self, folder: &Path, name: &str) {
        let list = self.frame();
        let (width, height) = (self.size.0 as u32 * 2, self.size.1 as u32 * 2);
        let shot = self
            .renderer
            .capture_extended(&list, width, height, 2.)
            .expect("a picture");
        // A bitmap needs no library: the size, then the rows from the bottom.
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
    }
}

fn picture_folder() -> PathBuf {
    PathBuf::from(std::env::var_os("RUSTERM_TEST_PICTURES").expect("a folder"))
}

#[test]
#[ignore = "draws on a GPU and writes pictures"]
fn the_window_and_its_menus_in_pictures() {
    let folder = picture_folder();

    let mut shot = Shot::open(SIZE, sample(1, 3));
    shot.write(&folder, "main");

    let mut shot = Shot::open(SIZE, sample(1, 3));
    shot.right_click("session-0", 0.5, 0.5);
    shot.write(&folder, "tab-menu");

    let mut shot = Shot::open(SIZE, sample(2, 1));
    shot.right_click("workspace-0", 0.01, 0.5);
    shot.write(&folder, "workspace-menu");

    let mut shot = Shot::open(SIZE, sample(1, 1));
    shot.runtime
        .activate("profile-menu-button")
        .expect("a profile menu");
    shot.write(&folder, "profile-menu");

    let mut shot = Shot::open(SIZE, sample(1, 3));
    shot.runtime
        .activate("tab-count")
        .expect("the list of tabs");
    shot.write(&folder, "tab-list");

    // A low window: the menu of a tab stays in view and its focus ring shows.
    let mut shot = Shot::open((SIZE.0, 260.), sample(1, 3));
    shot.right_click("session-0", 0.5, 0.5);
    shot.write(&folder, "tab-menu-low");
}
