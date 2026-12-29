//! No entry of a menu is cut off (issue 141). The texts are measured with the
//! fonts of the app: the cells of the test harness never need a second line.

use rusterm::{Program, Rusterm, Session, Status, Workspace};
use surface::{NodeId, Rect, TextMeasurer as _};
use surface_app::{Event, Modifiers, PointerButton, PointerInput, PointerPhase, Runtime};
use surface_wgpu::TextSystem;
use weave_desktop::WeaveApp;

mod support;
use support::slow_app::empty_home;

const WORKSPACE: &str = "workspace-menu";
const TAB: &str = "tab-context-menu";
const PROFILE: &str = "profile-menu";

struct Window {
    runtime: Runtime<WeaveApp>,
    fonts: TextSystem,
    size: (f32, f32),
}

impl Window {
    /// Two workspaces, the first with three tabs, and two profiles. The first
    /// workspace and its first tab are pinned or not.
    fn open(size: (f32, f32), pinned: bool) -> Self {
        empty_home();
        let tabs = (0..3)
            .map(|i| {
                let folder = format!("/tmp/p{i}");
                let mut tab = Session::new(&folder, None, Program::Claude, Status::Idle);
                tab.pinned = pinned && i == 0;
                tab
            })
            .collect();
        let mut first = Workspace::new("alpha", tabs);
        first.pinned = pinned;
        let mut rusterm = Rusterm::new(vec![first, Workspace::new("beta", vec![])]);
        rusterm.add_profile("Second").unwrap();
        rusterm.select_profile(0);

        let mut fonts = TextSystem::default();
        for font in rusterm::fonts() {
            fonts.add_font(font);
        }
        let mut runtime = Runtime::new(rusterm::app(|| {}, rusterm)).expect("a window");
        runtime.set_viewport(size.0, size.1).expect("a size");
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

    fn node(&self, id: &str) -> NodeId {
        let node = self.runtime.dom().by_id(id);
        node.unwrap_or_else(|| panic!("no {id}"))
    }

    fn bounds_of(&self, node: NodeId) -> Rect {
        self.runtime.computed().expect("a layout").nodes[node.index()].bounds
    }

    fn bounds(&self, id: &str) -> Rect {
        self.bounds_of(self.node(id))
    }

    fn show(&mut self, menu: &str) {
        match menu {
            WORKSPACE => self.right_click("workspace-0"),
            TAB => self.right_click("session-0"),
            _ => {
                self.runtime.activate("profile-menu-button").unwrap();
            }
        }
        self.draw();
    }

    /// Near the left end, which a narrow window shows too.
    fn right_click(&mut self, id: &str) {
        let at = self.bounds(id);
        for phase in [PointerPhase::Down, PointerPhase::Up] {
            self.runtime
                .dispatch_pointer_input(PointerInput {
                    phase,
                    button: Some(PointerButton::Secondary),
                    position: (at.x + 20., at.y + at.height / 2.),
                    bounds: Rect::default(),
                    modifiers: Modifiers::default(),
                    click_count: 1,
                })
                .unwrap();
        }
    }

    fn scroll_to_end(&mut self, menu: &str) {
        let at = self.bounds(menu);
        self.runtime
            .dispatch(Event::Scroll {
                x: at.x + at.width / 2.,
                y: at.y + at.height / 2.,
                delta_x: 0.,
                delta_y: 100_000.,
            })
            .unwrap();
        self.draw();
    }

    /// The texts of the menu: each with its place, and the height of one line.
    fn texts(&mut self, menu: &str) -> Vec<(String, Rect, f32)> {
        let mut left = vec![self.node(menu)];
        let mut found = Vec::new();
        while let Some(node) = left.pop() {
            let dom = self.runtime.dom();
            let children: Vec<_> = dom.children(node).collect();
            left.extend(children.into_iter().rev());
            let data = dom.get(node).unwrap();
            if let Some(text) = data.text_value().filter(|text| !text.is_empty()) {
                let (_, line) = self
                    .fonts
                    .measure_text(text, &data.style().text_style(), None);
                found.push((text.to_owned(), self.bounds_of(node), line));
            }
        }
        found
    }
}

/// The entries of a menu, from the first to the last.
fn entries(menu: &str, pinned: bool) -> Vec<&'static str> {
    let mut entries = match menu {
        WORKSPACE => vec![
            "workspace-menu-pin",
            "workspace-menu-settings",
            "workspace-menu-move-up",
            "workspace-menu-move-down",
        ],
        TAB => vec![
            "tab-menu-pin",
            "tab-menu-move-left",
            "tab-menu-move-right",
            "tab-menu-console",
        ],
        _ => vec![
            "profile-pick-0",
            "profile-pick-1",
            "profile-add",
            "profile-manage",
        ],
    };
    if !pinned {
        match menu {
            WORKSPACE => entries.push("workspace-menu-close"),
            TAB => entries.push("tab-menu-close"),
            _ => {}
        }
    }
    entries
}

fn is_inside(entry: Rect, menu: Rect) -> bool {
    entry.height > 0.
        && entry.y >= menu.y - 0.5
        && entry.y + entry.height <= menu.y + menu.height + 0.5
}

#[test]
fn every_entry_of_a_menu_has_one_line_and_is_completely_visible() {
    for size in [(1280., 800.), (640., 400.)] {
        for pinned in [false, true] {
            for menu in [WORKSPACE, TAB, PROFILE] {
                let what = format!("{menu}, pinned {pinned}, {size:?}");
                let mut window = Window::open(size, pinned);
                window.show(menu);
                let entries = entries(menu, pinned);
                let texts = window.texts(menu);
                // With two profiles, each one also shows its key (#218).
                let keys = if menu == PROFILE { 2 } else { 0 };
                let expected = entries.len() + keys;
                assert_eq!(texts.len(), expected, "{what}: {texts:?}");
                for (text, at, line) in texts {
                    assert!(
                        at.height < 1.5 * line,
                        "{what}: {text:?} needs more than one line: {at:?}"
                    );
                }
                let shown = window.bounds(menu);
                for entry in entries {
                    let at = window.bounds(entry);
                    assert!(
                        is_inside(at, shown),
                        "{what}: {entry} at {at:?} is cut off by {shown:?}"
                    );
                }
            }
        }
    }
}

/// The window is too narrow for the texts, so an entry needs two lines.
#[test]
fn a_menu_with_an_entry_of_two_lines_scrolls_to_its_last_entry() {
    for pinned in [false, true] {
        let mut window = Window::open((200., 400.), pinned);
        window.show(WORKSPACE);
        let texts = window.texts(WORKSPACE);
        assert!(
            texts.iter().any(|(_, at, line)| at.height > 1.5 * line),
            "no entry needs two lines: {texts:?}"
        );
        window.scroll_to_end(WORKSPACE);
        let shown = window.bounds(WORKSPACE);
        let last = entries(WORKSPACE, pinned).pop().unwrap();
        let at = window.bounds(last);
        assert!(
            is_inside(at, shown),
            "pinned {pinned}: {last} at {at:?} is not in view in {shown:?}"
        );
    }
}

/// A menu is as high as its rows, so with an entry of two lines the last one is
/// completely inside, without scrolling (#382).
#[test]
fn a_menu_with_an_entry_of_two_lines_shows_its_last_entry() {
    for pinned in [false, true] {
        // 200 wide, so that an entry needs two lines. 600 high, so that all
        // its rows fit below the point of the menu (y 168). In a window of 400
        // there are 224 below the point and 160 above, too few for the rows,
        // and the menu scrolls.
        let mut window = Window::open((200., 600.), pinned);
        window.show(WORKSPACE);
        let texts = window.texts(WORKSPACE);
        assert!(
            texts.iter().any(|(_, at, line)| at.height > 1.5 * line),
            "no entry needs two lines: {texts:?}"
        );
        let shown = window.bounds(WORKSPACE);
        for entry in entries(WORKSPACE, pinned) {
            let at = window.bounds(entry);
            assert!(
                is_inside(at, shown),
                "pinned {pinned}: {entry} at {at:?} is cut off by {shown:?}"
            );
        }
    }
}
