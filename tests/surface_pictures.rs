//! Pictures of the window, its menus, its settings and a terminal, drawn on the
//! GPU with no window and with the fonts that Rusterm uses (#410).
//! `RUSTERM_TEST_PICTURES` is the folder for them. Run with `--ignored
//! --nocapture`. Each picture is printed with the number of its operations
//! that paint wrapped text (`ExtendedPaintOp::WrappedText`).

#[path = "support/home.rs"]
mod home;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusterm::{Program, Rusterm, Session, Status, Workspace, FONT_FAMILY};
use surface::{
    Cell, CellFlags, CellGrid, CellGridPaint, Color, ExtendedDisplayList, ExtendedPaintOp,
    FontFamily, Rect,
};
use surface_app::{Modifiers, PointerButton, PointerInput, PointerPhase, Runtime};
use surface_wgpu::Renderer;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use weave_desktop::WeaveApp;

/// The window of a picture, in points. The picture has twice as many pixels.
const SIZE: (f32, f32) = (900., 600.);
/// A narrow window for the settings.
const NARROW: (f32, f32) = (420., 600.);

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

/// A renderer with the fonts that Rusterm uses.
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

/// A window with the real fonts: its frames are drawn with them.
struct Shot {
    runtime: Runtime<WeaveApp>,
    renderer: Renderer,
    size: (f32, f32),
}

impl Shot {
    fn open(size: (f32, f32), rusterm: Rusterm) -> Self {
        let renderer = gpu_renderer();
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

    /// Activates a node by its id, and draws the frames that follow.
    fn act(&mut self, id: &str) {
        self.runtime
            .activate(id)
            .unwrap_or_else(|error| panic!("{id}: {error:?}"));
        self.frame();
    }

    /// Activates a node that is shown, and says so when it is not.
    fn act_if_shown(&mut self, id: &str) -> bool {
        if self.runtime.dom().by_id(id).is_none() {
            println!("{id}: not shown");
            return false;
        }
        self.act(id);
        true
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

    /// Scrolls `id` vertically by `dy` pixels (positive scrolls down to lower content).
    fn scroll(&mut self, id: &str, dy: f32) {
        let b = self.bounds(id);
        self.runtime
            .dispatch(surface_app::Event::Scroll {
                x: b.x + b.width * 0.5,
                y: b.y + b.height * 0.5,
                delta_x: 0.,
                delta_y: dy,
            })
            .unwrap();
        self.frame();
    }
    /// Writes the picture of the frame, and prints its wrapped operations.
    fn write(&mut self, folder: &Path, name: &str) {
        let list = self.frame();
        let size = (self.size.0 as u32 * 2, self.size.1 as u32 * 2);
        save(&mut self.renderer, folder, name, &list, size);
    }
}

/// Writes the picture of `list` as a bitmap with twice the pixels of `size`,
/// and prints how many of its operations paint wrapped text.
fn save(
    renderer: &mut Renderer,
    folder: &Path,
    name: &str,
    list: &ExtendedDisplayList,
    size: (u32, u32),
) {
    let wrapped = list
        .ops()
        .iter()
        .filter(|op| format!("{op:?}").starts_with("WrappedText"))
        .count();
    println!("{name}: {wrapped} WrappedText operations");
    let shot = renderer
        .capture_extended(list, size.0, size.1, 2.)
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
    shot.act("profile-menu-button");
    shot.write(&folder, "profile-menu");

    let mut shot = Shot::open(SIZE, sample(1, 3));
    shot.act("tab-count");
    shot.write(&folder, "tab-list");

    // A low window: the menu of a tab stays in view and its focus ring shows.
    let mut shot = Shot::open((SIZE.0, 260.), sample(1, 3));
    shot.right_click("session-0", 0.5, 0.5);
    shot.write(&folder, "tab-menu-low");
}

/// The inspector, with its panel open, on an agent tab that waits. The
/// panel is laid out in a wide window only, as `tests/inspector_layout.rs`
/// uses it.
fn inspecting() -> Rusterm {
    let session = |status| Session::new("~/dev/repo", Some("main"), Program::Claude, status);
    let mut rusterm = Rusterm::new(vec![
        Workspace::new(
            "alpha",
            vec![session(Status::Running), session(Status::Waiting)],
        ),
        Workspace::new("beta", vec![session(Status::Done)]),
    ]);
    rusterm.inspector_open = true;
    rusterm
}

/// The settings, each of their dialogs and tabs, at the usual size and at a
/// narrow one. The inspector and the tab settings are shown at the wide size.
#[test]
#[ignore = "draws on a GPU and writes pictures"]
fn the_settings_with_their_tabs_in_pictures() {
    let folder = picture_folder();
    for (prefix, size) in [("", SIZE), ("narrow-", NARROW)] {
        let mut shot = Shot::open(size, sample(1, 3));
        shot.act("app-settings-button");
        shot.write(&folder, &format!("{prefix}app-settings"));
        shot.act("app-settings-close");

        let mut shot = Shot::open(size, sample(1, 3));
        shot.act("profile-menu-button");
        shot.act("profile-manage");
        shot.write(&folder, &format!("{prefix}profile-settings"));
    }

    // The pill of the tab settings belongs to the overview page, so the
    // processes page is opened in a window of its own.
    let mut shot = Shot::open((1280., 800.), inspecting());
    shot.write(&folder, "wide-inspector-overview");
    shot.act("info-auto-nudge");
    shot.write(&folder, "wide-tab-settings");

    let mut shot = Shot::open((1280., 800.), inspecting());
    if shot.act_if_shown("inspector-section-processes") {
        shot.write(&folder, "wide-inspector-processes");
    }
}

fn preview_catalogs(
    agy_stale: bool,
    agy_date: Option<&str>,
    codex_stale: bool,
    codex_date: Option<&str>,
    codex_unavailable: bool,
) -> Vec<rusterm::agent_catalog::AgentCatalog> {
    use rusterm::agent_catalog::{AgentCatalog, AgentKind, CatalogSource, ModelEntry};
    let entry = |id: &str, display: &str, efforts: &[&str], default: Option<&str>| ModelEntry {
        id: id.to_owned(),
        display_name: display.to_owned(),
        efforts: efforts.iter().map(|s| (*s).to_owned()).collect(),
        default_effort: default.map(str::to_owned),
        hidden: false,
        efforts_known: true,
    };
    let agy = AgentCatalog {
        agent: AgentKind::Agy,
        source: CatalogSource::Cache,
        fetched_at: Some(1_700_000_000),
        fetched_date: agy_date.map(str::to_owned),
        stale: agy_stale,
        warnings: if agy_stale {
            vec!["offline".into()]
        } else {
            Vec::new()
        },
        program_path: Some("/bin/agy".into()),
        models: vec![
            entry(
                "gemini-helium",
                "Gemini Helium",
                &["low", "medium", "high", "xhigh"],
                None,
            ),
            entry(
                "gemini-4-neon",
                "Gemini Neon",
                &["low", "medium", "high", "xhigh"],
                None,
            ),
            entry(
                "gemini-4-carbon",
                "Gemini Carbon",
                &["low", "medium", "high"],
                None,
            ),
            entry("orchestrator-neon", "Orchestrator (Neon)", &[], None),
        ],
    };
    let codex = if codex_unavailable {
        AgentCatalog {
            agent: AgentKind::Codex,
            source: CatalogSource::Unavailable,
            fetched_at: None,
            fetched_date: None,
            stale: false,
            warnings: vec!["unavailable".into()],
            program_path: None,
            models: Vec::new(),
        }
    } else {
        AgentCatalog {
            agent: AgentKind::Codex,
            source: CatalogSource::Cache,
            fetched_at: Some(1_700_000_000),
            fetched_date: codex_date.map(str::to_owned),
            stale: codex_stale,
            warnings: if codex_stale {
                vec!["offline".into()]
            } else {
                Vec::new()
            },
            program_path: Some("/bin/codex".into()),
            models: vec![
                entry(
                    "gpt-6.3-astra",
                    "GPT-6.3-Astra",
                    &[
                        "low",
                        "medium",
                        "high",
                        "xhigh",
                        "max",
                        "ultra",
                        "persistent",
                    ],
                    Some("high"),
                ),
                entry(
                    "gpt-6.2-sol",
                    "GPT-6.2-Sol",
                    &["low", "medium", "high", "xhigh", "max", "ultra"],
                    Some("medium"),
                ),
            ],
        }
    };
    vec![agy, codex]
}

fn custom_sample() -> Rusterm {
    let mut h = sample(1, 2);
    h.add_profile("Work").unwrap();
    h.select_profile(1);
    h.copy_workspaces(0, &[0]);
    h.profile.configured = true;
    h
}

/// Profile settings (#518 PR 1 & PR 2) at 420/448, 570/598 and 720 px, plus
/// role states and un-drawn edge states, drawn on the GPU with real fonts.
#[test]
#[ignore = "draws on a GPU and writes pictures"]
fn profile_settings_518_in_pictures() {
    use rusterm::agent_signin::{CheckOutcome, SignInState};
    use rusterm::roles::{AgentRole, RoleDefaults};
    let folder = picture_folder();
    let fresh_cats =
        || preview_catalogs(false, Some("2026-12-30"), false, Some("2026-12-30"), false);
    let checking = CheckOutcome {
        state: SignInState::Checking,
        reason: None,
    };

    // Core heights for custom, default (2 profiles), and default (only profile).
    for (win_h, label) in [(448., "448"), (598., "598"), (720., "720")] {
        let mut h = custom_sample();
        rusterm::seed_profile_roles_preview(
            &mut h,
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::SIGNED_IN),
            Some(true),
            fresh_cats(),
        );
        let mut shot = Shot::open((640., win_h), h);
        shot.act("profile-menu-button");
        shot.act("profile-manage");
        shot.write(&folder, &format!("profile-518-custom-{label}"));

        let mut h = sample(1, 2);
        h.add_profile("Work").unwrap();
        h.select_profile(0);
        rusterm::seed_profile_roles_preview(
            &mut h,
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::SIGNED_IN),
            None,
            fresh_cats(),
        );
        let mut shot = Shot::open((640., win_h), h);
        shot.act("profile-menu-button");
        shot.act("profile-manage");
        shot.write(&folder, &format!("profile-518-default-{label}"));
    }
    let mut h = sample(1, 2);
    rusterm::seed_profile_roles_preview(
        &mut h,
        Some(CheckOutcome::SIGNED_IN),
        Some(CheckOutcome::SIGNED_IN),
        Some(CheckOutcome::SIGNED_IN),
        None,
        fresh_cats(),
    );
    let mut shot = Shot::open((640., 598.), h);
    shot.act("profile-menu-button");
    shot.act("profile-manage");
    shot.write(&folder, "profile-518-only-598");

    // Narrow window (width 420) — top and scrolled (showing persistent + long model ellipsis)
    let mut h = custom_sample();
    h.profile
        .roles
        .set(
            AgentRole::Worker,
            "claude",
            Some("claude-sonnet-4-9-custom"),
            Some("high"),
        )
        .unwrap();
    rusterm::seed_profile_roles_preview(
        &mut h,
        Some(CheckOutcome::SIGNED_IN),
        Some(CheckOutcome::SIGNED_IN),
        Some(CheckOutcome::SIGNED_IN),
        Some(true),
        fresh_cats(),
    );
    let mut shot = Shot::open((420., 598.), h);
    shot.act("profile-menu-button");
    shot.act("profile-manage");
    shot.write(&folder, "profile-518-narrow-420");
    shot.scroll("profile-content", 420.);
    shot.write(&folder, "profile-518-narrow-420-scrolled");

    // Dropdown open (worker model list)
    let mut h = custom_sample();
    rusterm::seed_profile_roles_preview(
        &mut h,
        Some(CheckOutcome::SIGNED_IN),
        Some(CheckOutcome::SIGNED_IN),
        Some(CheckOutcome::SIGNED_IN),
        Some(true),
        fresh_cats(),
    );
    let mut shot = Shot::open((640., 720.), h);
    shot.act("profile-menu-button");
    shot.act("profile-manage");
    shot.act("role-worker-model");
    shot.scroll("profile-content", 420.);
    shot.write(&folder, "profile-518-dropdown-open");

    // Unlisted custom model
    let mut h = custom_sample();
    h.profile
        .roles
        .set(
            AgentRole::Worker,
            "claude",
            Some("claude-sonnet-4-9-custom"),
            Some("high"),
        )
        .unwrap();
    rusterm::seed_profile_roles_preview(
        &mut h,
        Some(CheckOutcome::SIGNED_IN),
        Some(CheckOutcome::SIGNED_IN),
        Some(CheckOutcome::SIGNED_IN),
        Some(true),
        fresh_cats(),
    );
    let mut shot = Shot::open((640., 598.), h);
    shot.act("profile-menu-button");
    shot.act("profile-manage");
    shot.scroll("profile-content", 420.);
    shot.write(&folder, "profile-518-custom-unverified");

    // Unsupported combo
    let mut h = custom_sample();
    h.profile
        .roles
        .set(
            AgentRole::Reviewer,
            "codex",
            Some("gpt-6.2-sol"),
            Some("persistent"),
        )
        .unwrap();
    rusterm::seed_profile_roles_preview(
        &mut h,
        Some(CheckOutcome::SIGNED_IN),
        Some(CheckOutcome::SIGNED_IN),
        Some(CheckOutcome::SIGNED_IN),
        Some(true),
        fresh_cats(),
    );
    let mut shot = Shot::open((640., 598.), h);
    shot.act("profile-menu-button");
    shot.act("profile-manage");
    shot.scroll("profile-content", 420.);
    shot.write(&folder, "profile-518-unsupported-combo");

    // Sign-in and catalog states
    type PreviewState = (
        &'static str,
        Option<CheckOutcome>,
        Option<CheckOutcome>,
        Option<CheckOutcome>,
        Option<bool>,
        Vec<rusterm::agent_catalog::AgentCatalog>,
    );
    let states: Vec<PreviewState> = vec![
        (
            "stale-offline",
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::SIGNED_IN),
            Some(true),
            preview_catalogs(true, Some("2026-12-28"), true, Some("2026-12-28"), false),
        ),
        (
            "checking",
            Some(checking),
            Some(checking),
            Some(checking),
            None,
            Vec::new(),
        ),
        (
            "role-signed-out",
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::SIGNED_OUT),
            Some(true),
            fresh_cats(),
        ),
        (
            "missing-cli",
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::MISSING_CLI),
            Some(true),
            fresh_cats(),
        ),
        (
            "not-known",
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::NOT_KNOWN),
            Some(CheckOutcome::SIGNED_IN),
            Some(true),
            fresh_cats(),
        ),
        (
            "signed-out",
            Some(CheckOutcome::SIGNED_OUT),
            Some(CheckOutcome::SIGNED_OUT),
            Some(CheckOutcome::SIGNED_OUT),
            Some(false),
            fresh_cats(),
        ),
        (
            "one-offline",
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::SIGNED_IN),
            Some(true),
            preview_catalogs(true, Some("2026-12-20"), false, Some("2026-12-30"), false),
        ),
        (
            "two-dates",
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::SIGNED_IN),
            Some(true),
            preview_catalogs(true, Some("2026-12-20"), true, Some("2026-12-28"), false),
        ),
        (
            "no-list",
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::SIGNED_IN),
            Some(CheckOutcome::SIGNED_IN),
            Some(true),
            preview_catalogs(false, Some("2026-12-30"), false, None, true),
        ),
    ];
    for (name, claude, agy, codex, key, cats) in states {
        let mut h = custom_sample();
        rusterm::seed_profile_roles_preview(&mut h, claude, agy, codex, key, cats);
        let mut shot = Shot::open((640., 598.), h);
        shot.act("profile-menu-button");
        shot.act("profile-manage");
        if matches!(name, "role-signed-out" | "missing-cli" | "not-known") {
            shot.scroll("profile-content", 420.);
        }
        shot.write(&folder, &format!("profile-518-{name}"));
    }

    // Broken role (unknown agent)
    let mut h = custom_sample();
    h.profile.roles = serde_json::from_value(serde_json::json!({
        "worker": { "agent": "bogus", "model": "x" }
    }))
    .unwrap();
    rusterm::seed_profile_roles_preview(
        &mut h,
        Some(CheckOutcome::SIGNED_IN),
        Some(CheckOutcome::SIGNED_IN),
        Some(CheckOutcome::SIGNED_IN),
        Some(true),
        fresh_cats(),
    );
    let mut shot = Shot::open((640., 598.), h);
    shot.act("profile-menu-button");
    shot.act("profile-manage");
    shot.scroll("profile-content", 420.);
    shot.write(&folder, "profile-518-broken-role");

    // Malformed roles object
    let mut h = custom_sample();
    h.profile.roles = RoleDefaults::Malformed(serde_json::json!("corrupt"));
    rusterm::seed_profile_roles_preview(
        &mut h,
        Some(CheckOutcome::SIGNED_IN),
        Some(CheckOutcome::SIGNED_IN),
        Some(CheckOutcome::SIGNED_IN),
        Some(true),
        fresh_cats(),
    );
    let mut shot = Shot::open((640., 598.), h);
    shot.act("profile-menu-button");
    shot.act("profile-manage");
    shot.write(&folder, "profile-518-malformed-roles");
}

/// One terminal screen: Chinese in halves and in full, emoji with a joiner
/// and a skin tone, bold and italic Chinese, wide characters beside box
/// lines, and a composed letter.
fn terminal_grid(columns: usize, rows: usize) -> CellGrid {
    const FG: Color = Color::rgb(220, 226, 232);
    const BG: Color = Color::rgb(10, 14, 18);
    let mut cells = vec![Cell::new(' ', FG, BG); columns * rows];
    let lines: [(&str, CellFlags); 10] = [
        (
            "half:  终端机 ab 测试 cd 文字 ef 排版 gh 中文 ij 字元",
            CellFlags::NONE,
        ),
        (
            "all:   中文字元全部都是宽字元的一行内容测试用文字来看排版",
            CellFlags::NONE,
        ),
        ("emoji: 😀 🙂 🚀 ✅ 🔥 ⭐ 🌏 🎉 test", CellFlags::NONE),
        (
            "joiner: 👨\u{200d}👩\u{200d}👧 and 👩\u{200d}💻 coder",
            CellFlags::NONE,
        ),
        ("skin:  👍🏽 👋🏿 ✋🏻 ok", CellFlags::NONE),
        ("bold:  粗体中文字元 and bold text", CellFlags::BOLD),
        ("italic: 斜体中文字元 and italic text", CellFlags::ITALIC),
        ("box:   ┌──────┐中文字│ 字 │", CellFlags::NONE),
        ("        └──────┘ 中文 │ 字元 └", CellFlags::NONE),
        (
            "composed: e\u{301} a\u{308} 中\u{20dd} done",
            CellFlags::NONE,
        ),
    ];
    for (row, (text, flags)) in lines.iter().enumerate() {
        put(&mut cells, columns, row, text, *flags);
    }
    CellGrid::new(columns as u32, rows as u32, cells)
        .expect("a grid")
        .font_family(FontFamily::Named(FONT_FAMILY.to_owned()))
        .ligatures(false)
}

/// Writes the graphemes of `text` into a row. A wide grapheme takes two
/// columns, and a grapheme of several characters is kept as one cell.
fn put(cells: &mut [Cell], columns: usize, row: usize, text: &str, flags: CellFlags) {
    const FG: Color = Color::rgb(220, 226, 232);
    const BG: Color = Color::rgb(10, 14, 18);
    let mut column = 0;
    for grapheme in text.graphemes(true) {
        let width = UnicodeWidthStr::width(grapheme).clamp(1, 2);
        if column + width > columns {
            break;
        }
        let base = grapheme.chars().next().expect("a character");
        let mut cell = Cell::new(base, FG, BG);
        if grapheme.chars().count() > 1 {
            cell = cell.with_extra(grapheme);
        }
        if width == 2 {
            cell = cell.flags(flags | CellFlags::WIDE);
        } else {
            cell = cell.flags(flags);
        }
        cells[row * columns + column] = cell;
        if width == 2 {
            cells[row * columns + column + 1] = Cell::new(' ', FG, BG);
        }
        column += width;
    }
}

#[test]
#[ignore = "draws on a GPU and writes pictures"]
fn a_terminal_with_chinese_and_emoji_in_pictures() {
    let folder = picture_folder();
    let mut renderer = gpu_renderer();
    let (columns, rows) = (100, 12);
    let grid = terminal_grid(columns, rows);
    let rect = Rect {
        x: 0.,
        y: 0.,
        width: 900.,
        height: 260.,
    };
    let paint = CellGridPaint::new(grid, rect, rect).expect("a paint");
    let list = ExtendedDisplayList::new(rect, vec![ExtendedPaintOp::CellGrid(paint)]);
    save(
        &mut renderer,
        &folder,
        "terminal-chinese-emoji",
        &list,
        (1800, 520),
    );
}

#[test]
#[ignore = "draws on a GPU and writes pictures"]
fn the_page_of_auto_ask_in_pictures() {
    let folder = picture_folder();
    for (name, size) in [("judge", SIZE), ("judge-narrow", NARROW)] {
        let mut shot = Shot::open(size, sample(1, 1));
        shot.act("app-settings-button");
        shot.act("app-auto-judge-more");
        shot.write(&folder, name);
        shot.act("judge-haiku");
        shot.write(&folder, &format!("{name}-haiku"));
    }
}

/// Pictures of the #539 PR 1 foldable Inspector sections: `open`, `folded`,
/// `question`, and `shell`, wide (`1280x800`) and narrow (`760x720`).
#[test]
#[ignore = "draws on a GPU and writes pictures"]
fn inspector_sections_539_in_pictures() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use home::Alone;
    use rusterm::cli::send_request;
    use rusterm::terminal::SpawnOptions;
    use rusterm::Launch;
    use serde_json::json;
    use surface_platform::Clipboard;
    use weave_desktop::testing::Harness;

    let folder = picture_folder();
    std::fs::create_dir_all(&folder).unwrap();

    let agent = |status| {
        let mut s = Session::new("~/checkout", Some("main"), Program::Claude, status);
        s.reported = true;
        s.status_since = Some(Instant::now() - Duration::from_secs(240));
        s.session_name = Some("checkout:login".to_owned());
        s.task_title = Some("Refactor the checkout form".to_owned());
        s
    };
    let agent_app = || {
        let mut r = Rusterm::new(vec![Workspace::new(
            "checkout",
            vec![agent(Status::Running)],
        )]);
        r.inspector_open = true;
        r
    };
    let shell_app = || {
        let mut s = Session::new("~/checkout", Some("main"), Program::Shell, Status::Idle);
        s.branch = Some("main".to_owned());
        let mut r = Rusterm::new(vec![Workspace::new("checkout", vec![s])]);
        r.inspector_open = true;
        r
    };
    let open_panel = |shot: &mut Shot| {
        if shot.runtime.dom().by_id("inspector-pane").is_none() {
            shot.act("inspector-toggle-btn");
        }
    };

    for (prefix, size) in [("wide", (1280., 800.)), ("narrow", (760., 720.))] {
        let mut shot = Shot::open(size, agent_app());
        open_panel(&mut shot);
        shot.write(&folder, &format!("539-{prefix}-open"));

        shot.act("inspector-section-overview");
        shot.write(&folder, &format!("539-{prefix}-folded"));

        let mut shot = Shot::open(size, shell_app());
        open_panel(&mut shot);
        shot.write(&folder, &format!("539-{prefix}-shell"));

        // Live question pinned at the top with amber border.
        let sock =
            std::env::temp_dir().join(format!("rt-pic-539-{prefix}-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let for_app = sock.clone();
        let mut harness = Harness::open(size.0, size.1, move |wake| {
            rusterm::live_app_with_control(
                move || wake.wake(),
                || {
                    let mut opts = SpawnOptions::new("/bin/sh", "/tmp")
                        .args(["-c", "stty -echo; printf '\\033]7501;state=working:app=claude-code\\033\\\\'; read a"])
                        .env("PATH", "/usr/bin:/bin");
                    opts.alone();
                    Ok(Launch {
                        options: opts,
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                None,
                for_app.clone(),
            )
        });
        let wait_dom = |h: &mut Harness, id: &str| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while h.runtime().dom().by_id(id).is_none() {
                assert!(Instant::now() < deadline, "timeout waiting for {id}");
                let _ = h.take_wake(Duration::from_millis(20));
                h.draw();
            }
        };
        let (tx, rx) = mpsc::channel();
        let s = sock.clone();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Ok(resp) = send_request(&s, "tab.list", json!({})) {
                    let tab = &resp["tabs"][0];
                    if let (Some(id), Some(p)) =
                        (tab["session_id"].as_u64(), tab["profile_id"].as_str())
                    {
                        let _ = tx.send((id, p.to_owned()));
                        return;
                    }
                }
                if Instant::now() >= deadline {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let (session_id, profile) = {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                if let Ok(pair) = rx.try_recv() {
                    break pair;
                }
                assert!(Instant::now() < deadline, "no tab.list");
                let _ = harness.take_wake(Duration::from_millis(20));
                harness.draw();
            }
        };
        let body = json!({
            "questions": [{
                "name": "Old data",
                "question": "Delete the 14 old test records, or archive them first?",
                "options": [
                    { "label": "Archive them first", "description": "Can be restored at any time." },
                    { "label": "Delete them", "description": "Cannot be undone." }
                ]
            }]
        });
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rusterm"));
        cmd.alone();
        cmd.env("RUSTERM_SOCKET", &sock)
            .env("RUSTERM_SESSION_ID", session_id.to_string())
            .env("RUSTERM_PROFILE_ID", &profile)
            .arg("ask")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().expect("rusterm ask");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.to_string().as_bytes())
            .unwrap();
        wait_dom(&mut harness, "inspector-waiting-dot");
        harness
            .runtime_mut()
            .activate("inspector-toggle-btn")
            .unwrap();
        harness.draw();
        wait_dom(&mut harness, "ask-panel");
        let mut renderer = gpu_renderer();
        let mut list = None;
        for _ in 0..8 {
            list = Some(
                harness
                    .runtime_mut()
                    .render_extended(size.0, size.1, &mut renderer.text)
                    .expect("frame"),
            );
            if !harness.runtime().needs_frame() {
                break;
            }
        }
        let px = (size.0 as u32 * 2, size.1 as u32 * 2);
        save(
            &mut renderer,
            &folder,
            &format!("539-{prefix}-question"),
            &list.unwrap(),
            px,
        );
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(&sock);
    }
}
