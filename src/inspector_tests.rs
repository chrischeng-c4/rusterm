//! Unit tests of the Tab Inspector (#63): the clock of the status line, the
//! width rule and the text of the lines.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::inspector::{
    count_by, elapsed, fits, next_change, one_line, width_of, Changes, ChangesWorker, Ticker,
};
use crate::process_page::InspectorSection;
use crate::seen::Seen;
use crate::terminal::{ProgramStatus, State};
use crate::worktree_diff::tests::{Scratch, PLENTY};
use crate::{Program, Rusterm, Session, Status, Workspace};

const SECOND: Duration = Duration::from_secs(1);

fn report(state: State, app: &str) -> ProgramStatus {
    ProgramStatus {
        state,
        app: Some(app.to_owned()),
        kind: None,
        title: None,
        message: None,
        progress: None,
        subtasks: 0,
        job: None,
    }
}

/// A window with one shell tab, and the clock that the test moves.
fn clocked() -> (Rusterm, Rc<Cell<Instant>>) {
    let mut session = Session::new("~/dev/a", None, Program::Shell, Status::Idle);
    session.live = Some(0);
    let mut rusterm = Rusterm::new(vec![Workspace::new("w", vec![session])]);
    let now = Rc::new(Cell::new(Instant::now()));
    let read = Rc::clone(&now);
    rusterm.clock = Rc::new(move || read.get());
    (rusterm, now)
}

fn shown(rusterm: &Rusterm) -> &Session {
    &rusterm.workspaces[0].sessions[0]
}

#[test]
fn status_since_changes_only_on_status_change() {
    let (mut rusterm, now) = clocked();
    let start = now.get();
    assert!(!shown(&rusterm).reported);
    assert_eq!(shown(&rusterm).status_since, None);

    let working = report(State::Working, "claude-code");
    rusterm.session_changed(0, None, Some(&working), None, false);
    assert!(shown(&rusterm).reported);
    assert_eq!(shown(&rusterm).status_since, Some(start));

    // The same state again, with other words, keeps the time.
    now.set(start + 90 * SECOND);
    let mut again = working.clone();
    again.title = Some("Other words".to_owned());
    rusterm.session_changed(0, None, Some(&again), None, false);
    assert_eq!(shown(&rusterm).status_since, Some(start));

    rusterm.session_changed(
        0,
        None,
        Some(&report(State::Blocked, "claude-code")),
        None,
        false,
    );
    assert_eq!(shown(&rusterm).status_since, Some(start + 90 * SECOND));

    // Without a report there is no state and no time.
    rusterm.session_changed(0, None, None, None, false);
    assert!(!shown(&rusterm).reported);
    assert_eq!(shown(&rusterm).status_since, None);
}

#[test]
fn a_first_report_of_idle_is_a_change_of_the_window() {
    // Idle is also what a shell without a report has, so the report itself
    // has to count.
    let (rusterm, _now) = clocked();
    let idle = report(State::Idle, "");
    assert!(rusterm.is_outdated(0, None, Some(&idle), None));
}

#[test]
fn elapsed_time_is_in_words() {
    let since = Instant::now();
    let after = |seconds: u64| elapsed(since, since + Duration::from_secs(seconds));
    assert_eq!(after(0), "now");
    assert_eq!(after(59), "now");
    assert_eq!(after(60), "1 min");
    assert_eq!(after(3599), "59 min");
    assert_eq!(after(3600), "1 h");
    assert_eq!(after(86_399), "23 h");
    assert_eq!(after(86_400), "1 d");
}

#[test]
fn the_next_redraw_is_when_the_words_change() {
    let since = Instant::now();
    let next = |seconds: u64| next_change(since, since + Duration::from_secs(seconds)) - since;
    assert_eq!(next(0), Duration::from_secs(60));
    assert_eq!(next(61), Duration::from_secs(120));
    assert_eq!(next(3601), Duration::from_secs(7200));
}

#[test]
fn the_ticker_wakes_at_the_time_asked_and_not_without_one() {
    let (send, ticks) = std::sync::mpsc::channel();
    let ticker = Ticker::start(move || {
        let _ = send.send(());
    });
    assert!(ticks.recv_timeout(Duration::from_millis(100)).is_err());
    ticker.at(Some(Instant::now() + Duration::from_millis(30)));
    ticks.recv_timeout(5 * SECOND).expect("a tick");
    assert!(
        ticks.recv_timeout(Duration::from_millis(200)).is_err(),
        "one tick for one time"
    );
    ticker.at(Some(Instant::now() + Duration::from_millis(200)));
    ticker.at(None);
    assert!(ticks.recv_timeout(Duration::from_millis(400)).is_err());
}

#[test]
fn the_panel_needs_sixty_columns_beside_it() {
    assert!(fits(1280., 13.), "the default font at 1280 px");
    assert!(!fits(900., 13.));
    assert!(!fits(1280., 28.), "a large font");
    // 264 sidebar, 8 margin, 16 inset, 320 panel, 8 gap and 60 cells of 7.8.
    assert!(fits(1116., 13.));
    assert!(!fits(1115., 13.));
}

#[test]
fn a_line_has_no_line_breaks_or_control_characters_and_is_cut() {
    assert_eq!(one_line("a\nb\r\n\tc\u{1b}[0m\u{7}", 40), "a b c [0m");
    assert_eq!(one_line("  spaced  ", 40), "spaced");
    assert_eq!(one_line("abcdefgh", 4), "abcd…");
    assert_eq!(one_line("長長長", 4), "長長…");
    // Characters that change the direction of the text are left out.
    assert_eq!(one_line("a\u{202e}b", 40), "ab");
}

#[test]
fn an_old_file_means_a_closed_inspector() {
    let saved: crate::store::Saved =
        serde_json::from_value(serde_json::json!({ "selected": 0, "workspaces": [] })).unwrap();
    assert!(!saved.inspector_open);
    assert!(!serde_json::to_string(&saved)
        .unwrap()
        .contains("inspector_open"));
}

/// The letters of Latin, Greek and Cyrillic, one by one and in a run, in both
/// weights of the UI font.
#[test]
fn no_letter_is_wider_than_its_estimate() {
    use surface::{FontFamily, Style, TextMeasurer as _};
    let mut fonts = surface_wgpu::TextSystem::default();
    for font in crate::fonts() {
        fonts.add_font(font);
    }
    let letters = [
        '\u{c0}'..='\u{1c3}',
        '\u{370}'..='\u{45f}',
        '\u{1ea0}'..='\u{1eff}',
    ];
    let letters = letters.into_iter().flatten().filter(|c| c.is_alphabetic());
    let mut wrong = Vec::new();
    for letter in (' '..='~').chain(letters) {
        for weight in [400, 500] {
            let style = Style::default()
                .font_family(FontFamily::Named(crate::look::UI_FONT_FAMILY.to_owned()))
                .font_size(1000.)
                .line_height(1400.)
                .font_weight(weight)
                .text_style();
            for text in [letter.to_string(), letter.to_string().repeat(10)] {
                let (real, _) = fonts.measure_text(&text, &style, None);
                let estimate = width_of(&text, 1000.);
                if real > estimate + 1. {
                    wrong.push(format!("{text} {weight}: {real} > {estimate}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The worker of the changes line, which counts only when the test says so.
/// Between two counts nothing reads the folders.
struct Counts {
    worker: ChangesWorker,
    /// Lets one count go on.
    go: mpsc::Sender<()>,
    /// The worker is about to count.
    ready: mpsc::Receiver<()>,
    found: mpsc::Receiver<(PathBuf, Option<Changes>)>,
}

impl Counts {
    fn of(scratch: &Scratch, folder: &Path) -> Self {
        let git = scratch.git();
        let (go, may_go) = mpsc::channel();
        let (is_ready, ready) = mpsc::channel();
        let (tell, found) = mpsc::channel();
        let worker = ChangesWorker::start_with(
            Duration::ZERO,
            move |folder| {
                let _ = is_ready.send(());
                let _ = may_go.recv();
                count_by(&git, folder, PLENTY)
            },
            move |folder, changes| {
                let _ = tell.send((folder, changes));
            },
        );
        worker.want(Some(folder.to_owned()));
        let counts = Self {
            worker,
            go,
            ready,
            found,
        };
        counts.wait();
        counts
    }

    fn wait(&self) {
        self.ready.recv_timeout(2 * PLENTY).expect("a next count");
    }

    /// Counts once, and gives what the window is told: nothing when the line
    /// stays as it is.
    fn next(&self) -> Option<(PathBuf, Option<Changes>)> {
        self.go.send(()).expect("the worker runs");
        self.wait();
        self.found.try_recv().ok()
    }
}

fn changes(files: usize, additions: usize, deletions: usize) -> Option<Changes> {
    Some(Changes {
        files,
        additions,
        deletions,
    })
}

#[test]
fn a_failed_count_keeps_the_last_good_one_until_the_next() {
    let scratch = Scratch::new("keeps");
    let repo = scratch.changed_repo("repo");
    let counts = Counts::of(&scratch, &repo);
    assert_eq!(counts.next(), Some((repo.clone(), changes(2, 3, 1))));

    // With a damaged index each of the three steps fails.
    let index = repo.join(".git/index");
    let good = std::fs::read(&index).unwrap();
    std::fs::write(&index, "damaged").unwrap();
    std::fs::write(repo.join("new.txt"), "new\nand more\n").unwrap();
    assert_eq!(counts.next(), None, "a failed count changed the line");
    assert_eq!(
        counts.next(),
        None,
        "a second failed count changed the line"
    );

    std::fs::write(&index, good).unwrap();
    assert_eq!(counts.next(), Some((repo.clone(), changes(2, 4, 1))));
}

#[test]
fn a_repository_that_git_cannot_read_keeps_its_count() {
    let scratch = Scratch::new("bad-config");
    let repo = scratch.changed_repo("repo");
    let counts = Counts::of(&scratch, &repo);
    assert_eq!(counts.next(), Some((repo.clone(), changes(2, 3, 1))));

    // The first call of git fails already, in a folder that is a repository.
    std::fs::write(repo.join(".git/config"), "[damaged").unwrap();
    assert_eq!(counts.next(), None, "a failed count changed the line");
}

#[test]
fn a_folder_that_is_no_repository_any_more_loses_its_count() {
    let scratch = Scratch::new("no-repo");
    let repo = scratch.changed_repo("repo");
    let counts = Counts::of(&scratch, &repo);
    assert_eq!(counts.next(), Some((repo.clone(), changes(2, 3, 1))));

    let away = scratch.0.join("away");
    std::fs::rename(repo.join(".git"), &away).unwrap();
    assert_eq!(counts.next(), Some((repo.clone(), None)));

    std::fs::rename(&away, repo.join(".git")).unwrap();
    assert_eq!(counts.next(), Some((repo.clone(), changes(2, 3, 1))));

    // The folder itself is gone.
    std::fs::rename(&repo, scratch.0.join("moved")).unwrap();
    assert_eq!(counts.next(), Some((repo.clone(), None)));
}

#[test]
fn a_failed_count_shows_no_number_of_another_folder() {
    let scratch = Scratch::new("other");
    let good = scratch.changed_repo("good");
    let bad = scratch.changed_repo("bad");
    std::fs::write(bad.join(".git/index"), "damaged").unwrap();
    let counts = Counts::of(&scratch, &good);
    assert_eq!(counts.next(), Some((good.clone(), changes(2, 3, 1))));

    counts.worker.want(Some(bad));
    // The worker was about to count the first folder once more.
    assert_eq!(counts.next(), None);
    assert_eq!(
        counts.next(),
        None,
        "a folder without a good count has none"
    );
}

#[test]
fn a_folder_that_was_made_again_does_not_keep_the_old_count() {
    let scratch = Scratch::new("again");
    let repo = scratch.changed_repo("repo");
    let next = scratch.changed_repo("next");
    std::fs::write(next.join(".git/index"), "damaged").unwrap();
    let counts = Counts::of(&scratch, &repo);
    assert_eq!(counts.next(), Some((repo.clone(), changes(2, 3, 1))));

    std::fs::rename(&repo, scratch.0.join("old")).unwrap();
    std::fs::rename(&next, &repo).unwrap();
    assert_eq!(counts.next(), Some((repo.clone(), None)));
}

/// The count that is under way ends, and then there is no next one.
fn no_count_after_this_one(counts: &Counts) {
    counts.go.send(()).expect("the worker runs");
    let told = counts.found.recv_timeout(2 * PLENTY);
    assert!(told.is_ok(), "the count under way ends");
    let next = counts.ready.recv_timeout(SECOND);
    assert!(next.is_err(), "nobody sees the line, and yet it is counted");
}

#[test]
fn nothing_is_counted_while_nobody_sees_the_window() {
    let scratch = Scratch::new("unseen");
    let repo = scratch.changed_repo("repo");
    let seen = Seen::default();
    let counts = Counts::of(&scratch, &repo);
    counts.worker.watch(&seen);
    seen.set(false);
    no_count_after_this_one(&counts);
    // Seen again: it is counted at once.
    seen.set(true);
    counts.wait();
}

#[test]
fn nothing_is_counted_without_a_folder() {
    let scratch = Scratch::new("closed");
    let repo = scratch.changed_repo("repo");
    let counts = Counts::of(&scratch, &repo);
    counts.worker.want(None);
    no_count_after_this_one(&counts);
}

#[test]
fn a_folder_is_counted_only_while_its_line_can_be_seen() {
    let folder = PathBuf::from("/made/up");
    for program in [Program::Claude, Program::Shell] {
        let mut session = Session::new("~/dev/a", None, program, Status::Idle);
        session.path = Some(folder.clone());
        let mut rusterm = Rusterm::new(vec![Workspace::new("w", vec![session])]);
        rusterm.window = (1400., 900.);
        rusterm.inspector_open = true;
        assert_eq!(rusterm.counted_folder(), Some(folder.clone()));

        rusterm.inspector_open = false;
        assert_eq!(rusterm.counted_folder(), None, "the panel is closed");
        rusterm.inspector_open = true;
        rusterm.window = (600., 900.);
        assert_eq!(rusterm.counted_folder(), None, "the panel is hidden");
        rusterm.window = (1400., 900.);

        // Unfolding Processes alone does not turn off Overview.
        rusterm
            .inspector_sections
            .set_open(InspectorSection::Processes, true);
        assert_eq!(
            rusterm.counted_folder(),
            Some(folder.clone()),
            "{program:?}: Overview stays unfolded"
        );

        // Folding Overview stops git counts for both agent and shell tabs.
        rusterm
            .inspector_sections
            .set_open(InspectorSection::Overview, false);
        assert_eq!(
            rusterm.counted_folder(),
            None,
            "{program:?}: Overview is folded"
        );
    }
}

fn mount_inspector(
    rusterm: Rusterm,
) -> (
    weave_desktop::testing::Harness,
    Rc<std::cell::RefCell<Option<crate::Shared>>>,
) {
    let width = rusterm.window.0;
    let height = rusterm.window.1;
    let kept: Rc<std::cell::RefCell<Option<crate::Shared>>> = Rc::default();
    let out = Rc::clone(&kept);
    let mut harness = weave_desktop::testing::Harness::open(width, height, move |wake| {
        weave_desktop::WeaveApp::new(
            move || wake.wake(),
            move |_cx| {
                let state = weave_reactive::signal(rusterm);
                *out.borrow_mut() = Some(state);
                move || {
                    state.0.with(|app| {
                        let ui = None;
                        let toggle = crate::inspector::toggle_button(app, state, &ui);
                        let mut children = vec![toggle];
                        if app.inspector_open {
                            if let Some(session) = app.current().and_then(Workspace::current) {
                                let panel_w = crate::inspector::panel_width(
                                    app.window.0,
                                    app.inspector_fits(),
                                );
                                let wrap = surface_app::View::new(
                                    surface::Node::new(surface::Role::Group, "").styled(
                                        surface::Style::column()
                                            .width(surface::Length::Px(panel_w)),
                                    ),
                                )
                                .children([crate::inspector::panel(app, session, state, &ui)]);
                                children.push(wrap);
                            }
                        }
                        surface_app::View::new(
                            surface::Node::new(surface::Role::Window, "test")
                                .styled(surface::Style::row().width(surface::Length::Px(width))),
                        )
                        .children(children)
                    })
                }
            },
        )
    });
    harness.draw();
    (harness, kept)
}

fn has_id(harness: &weave_desktop::testing::Harness, id: &str) -> bool {
    harness.runtime().dom().by_id(id).is_some()
}

fn width_of_id(harness: &weave_desktop::testing::Harness, id: &str) -> f32 {
    let dom = harness.runtime().dom();
    let layout = harness.runtime().computed().expect("a layout");
    let node = dom.by_id(id).unwrap_or_else(|| panic!("no {id}"));
    layout.nodes[node.index()].bounds.width
}

#[track_caller]
fn assert_within_id(harness: &weave_desktop::testing::Harness, root: &str) {
    let dom = harness.runtime().dom();
    let layout = harness.runtime().computed().expect("a layout");
    let top = dom.by_id(root).unwrap_or_else(|| panic!("no {root}"));
    let outer = layout.nodes[top.index()].bounds;
    let mut left = vec![top];
    while let Some(next) = left.pop() {
        for child in dom.children(next) {
            let at = layout.nodes[child.index()].bounds;
            assert!(
                at.width == 0.
                    || (at.x >= outer.x - 0.5 && at.x + at.width <= outer.x + outer.width + 0.5),
                "{:?} at {at:?} leaves {root} at {outer:?}",
                dom.get(child).unwrap().name()
            );
            left.push(child);
        }
    }
}

fn agent_app(width: f32, height: f32) -> Rusterm {
    let mut session = Session::new("~/dev/a", None, Program::Claude, Status::Running);
    session.path = Some(PathBuf::from("/made/up"));
    session.live = Some(0);
    session.reported = true;
    let mut rusterm = Rusterm::new(vec![Workspace::new("w", vec![session])]);
    rusterm.window = (width, height);
    rusterm.inspector_open = true;
    rusterm
}

#[test]
fn narrow_inspector_panel_clamps_width_and_shows_return_to_terminal_control() {
    let (narrow, _) = mount_inspector(agent_app(860., 800.));
    assert!(has_id(&narrow, "inspector-return-btn"));
    assert!(has_id(&narrow, "inspector-close-btn"));
    assert_eq!(width_of_id(&narrow, "inspector-pane"), 320.);
    assert_within_id(&narrow, "inspector-pane");

    let (ultra, _) = mount_inspector(agent_app(320., 800.));
    assert!(has_id(&ultra, "inspector-return-btn"));
    assert!(has_id(&ultra, "inspector-close-btn"));
    assert!(
        width_of_id(&ultra, "inspector-pane") <= 296.5,
        "got {}",
        width_of_id(&ultra, "inspector-pane")
    );
    assert_within_id(&ultra, "inspector-pane");

    let (wide, _) = mount_inspector(agent_app(1280., 800.));
    assert!(!has_id(&wide, "inspector-return-btn"));
    assert!(has_id(&wide, "inspector-close-btn"));
}

#[test]
fn shell_tab_shows_questions_section_only_while_asking() {
    let make = |asking: bool| {
        let mut session = Session::new("~/dev/a", None, Program::Shell, Status::Idle);
        session.asking = asking;
        let mut app = Rusterm::new(vec![Workspace::new("w", vec![session])]);
        app.window = (1280., 800.);
        app.inspector_open = true;
        app
    };
    let (empty, _) = mount_inspector(make(false));
    assert!(has_id(&empty, "inspector-section-overview"));
    assert!(!has_id(&empty, "inspector-section-questions"));
    assert!(!has_id(&empty, "inspector-section-processes"));

    let (asking, _) = mount_inspector(make(true));
    assert!(has_id(&asking, "inspector-section-overview"));
    assert!(has_id(&asking, "inspector-section-questions"));
    assert!(!has_id(&asking, "inspector-section-processes"));
}

#[test]
fn toggle_button_shows_waiting_dot_when_asking_and_questions_not_visible() {
    let mut app = agent_app(1280., 800.);
    app.inspector_open = false;
    app.workspaces[0].sessions[0].asking = true;
    let (mut harness, _) = mount_inspector(app);
    assert!(has_id(&harness, "inspector-waiting-dot"));
    assert!(!has_id(&harness, "inspector-pane"));

    harness
        .runtime_mut()
        .activate("inspector-toggle-btn")
        .unwrap();
    harness.draw();
    harness.draw();
    assert!(
        !has_id(&harness, "inspector-waiting-dot"),
        "pinned Questions is unfolded and visible"
    );

    harness
        .runtime_mut()
        .activate("inspector-section-questions")
        .unwrap();
    harness.draw();
    harness.draw();
    assert!(
        has_id(&harness, "inspector-waiting-dot"),
        "dot returns when user folds the pinned Questions section"
    );
}

#[test]
fn folded_sections_stop_git_changes_and_process_detail_and_save_folding() {
    let app = agent_app(1280., 800.);
    let before = serde_json::to_string(&app.saved()).unwrap();
    let (mut harness, kept) = mount_inspector(app);
    let state = kept.borrow().unwrap().0;
    assert_eq!(
        state.with(Rusterm::counted_folder),
        Some(PathBuf::from("/made/up"))
    );
    assert_eq!(state.with(Rusterm::process_detail), None);

    // Folding Overview stops git changes; unfolding Processes starts process detail.
    harness
        .runtime_mut()
        .activate("inspector-section-overview")
        .unwrap();
    harness
        .runtime_mut()
        .activate("inspector-section-processes")
        .unwrap();
    harness.draw();

    assert_eq!(state.with(Rusterm::counted_folder), None);
    assert!(state.with(Rusterm::process_detail).is_some());
    assert_ne!(
        serde_json::to_string(&state.with(Rusterm::saved)).unwrap(),
        before,
        "folding state must be persisted"
    );

    // Both Overview and Processes can be unfolded and read at the same time.
    harness
        .runtime_mut()
        .activate("inspector-section-overview")
        .unwrap();
    harness.draw();
    assert_eq!(
        state.with(Rusterm::counted_folder),
        Some(PathBuf::from("/made/up"))
    );
    assert!(state.with(Rusterm::process_detail).is_some());
}

#[test]
fn shell_tab_asking_pins_questions_and_stops_git_changes_until_overview_unfolded() {
    let folder = PathBuf::from("/made/up");
    let mut shell = Session::new("~/dev/a", None, Program::Shell, Status::Idle);
    shell.path = Some(folder.clone());
    shell.branch = Some("main".to_owned());
    shell.asking = true;
    let mut rusterm = Rusterm::new(vec![Workspace::new("w", vec![shell])]);
    rusterm.window = (1400., 900.);
    rusterm.inspector_open = true;

    // Pinned Questions folds Overview, pausing git changes.
    assert_eq!(rusterm.counted_folder(), None);
    assert_eq!(rusterm.pull_key(), None);

    // Unfolding Overview transiently resumes git changes on shell tab (still no PR lookup).
    let s = rusterm.workspaces[0].sessions[0].clone();
    rusterm.toggle_section(&s, InspectorSection::Overview);
    assert_eq!(rusterm.counted_folder(), Some(folder.clone()));
    assert_eq!(rusterm.pull_key(), None);

    let mut agent = Session::new("~/dev/a", None, Program::Claude, Status::Waiting);
    agent.path = Some(folder.clone());
    agent.branch = Some("main".to_owned());
    agent.asking = true;
    let mut agent_app = Rusterm::new(vec![Workspace::new("w", vec![agent])]);
    agent_app.window = (1400., 900.);
    agent_app.inspector_open = true;

    // Pinned Questions folds Overview, pausing both git changes and PR lookup.
    assert_eq!(agent_app.counted_folder(), None);
    assert_eq!(agent_app.pull_key(), None);

    let a = agent_app.workspaces[0].sessions[0].clone();
    agent_app.toggle_section(&a, InspectorSection::Overview);
    assert_eq!(agent_app.counted_folder(), Some(folder.clone()));
    assert_eq!(
        agent_app.pull_key(),
        Some((folder, Some("main".to_owned())))
    );
}

#[test]
fn next_tick_follows_messages_section_and_not_overview() {
    let mut session = Session::new("~/dev/a", None, Program::Claude, Status::Idle);
    session.tab_id = "tab-tick-msg".to_owned();
    session.live = Some(1);
    session.status_since = None;
    let mut rusterm = Rusterm::new(vec![Workspace::new("w", vec![session])]);
    rusterm.window = (1400., 900.);
    rusterm.inspector_open = true;
    rusterm
        .msg_queue
        .enqueue(crate::msg_queue::QueuedMsg {
            id: 1,
            profile_id: rusterm.profile.id.clone(),
            tab_id: "tab-tick-msg".to_owned(),
            workspace: "w".to_owned(),
            from_session_id: Some(2),
            from_label: "alpha".to_owned(),
            raw_message: "wait".to_owned(),
            formatted: "wait".to_owned(),
            expected_program: crate::msg_queue::ProgramKind::Claude,
            expected_live: Some(1),
            queued_at_ms: crate::msg_queue_view::wall_now_ms(),
            direct_reply: None,
        })
        .unwrap();

    // Overview is open, Messages is folded -> no tick from waiting message.
    assert_eq!(
        rusterm.next_tick(),
        None,
        "folded Messages must not schedule a tick while Overview is open"
    );

    // Fold Overview, unfold Messages -> tick is scheduled from waiting message.
    rusterm
        .inspector_sections
        .set_open(InspectorSection::Overview, false);
    rusterm
        .inspector_sections
        .set_open(InspectorSection::Messages, true);
    assert!(
        rusterm.next_tick().is_some(),
        "open Messages must schedule a tick for waiting message"
    );

    // Close Inspector -> no tick.
    rusterm.inspector_open = false;
    assert_eq!(rusterm.next_tick(), None);
}

#[test]
fn pinned_card_layout_reserves_card_before_folded_headings() {
    use crate::inspector::{compute_pinned_card_layout, PinnedCardLayout};
    use crate::process_page::FOLDED_SLOT_HEIGHT;

    let fixed_h = 236.;
    let min_body = 124.;
    let min_card = fixed_h + min_body;
    let pad = 8.;

    // Wide/tall window: card grows above all folded headings (0, 1, 2, 3 below).
    for below in 0..=3 {
        let scroll_h = pad + min_card + below as f32 * FOLDED_SLOT_HEIGHT + 80.;
        assert_eq!(
            compute_pinned_card_layout(scroll_h, fixed_h, min_body, below, false),
            PinnedCardLayout::Grow {
                min_card_h: min_card,
                min_body_h: min_body,
            },
            "below={below}"
        );
    }

    // Tight window: only 1 of 3 folded headings fits -> reserve exactly 1, outer scrolls for the rest.
    let one_fits = pad + min_card + FOLDED_SLOT_HEIGHT + 10.;
    assert_eq!(
        compute_pinned_card_layout(one_fits, fixed_h, min_body, 3, false),
        PinnedCardLayout::Fixed {
            card_h: min_card + 10.,
            min_body_h: min_body,
        }
    );

    // Same tight window with only 1 section below -> grows cleanly because all fit.
    assert_eq!(
        compute_pinned_card_layout(one_fits, fixed_h, min_body, 1, false),
        PinnedCardLayout::Grow {
            min_card_h: min_card,
            min_body_h: min_body,
        }
    );

    // 900x600 with very long 12-line question: fixed parts + scrollable body fit inside
    // the window, so keep the card inside `avail_inner` instead of overflowing past 600 px.
    assert_eq!(
        compute_pinned_card_layout(370., 237., 280., 2, false),
        PinnedCardLayout::Fixed {
            card_h: 362.,
            min_body_h: 125.,
        }
    );

    // 900x600 with long 5-line question + 4-line option: still leaves 89 px for ask-scroll.
    assert_eq!(
        compute_pinned_card_layout(370., 273., 286., 2, false),
        PinnedCardLayout::Fixed {
            card_h: 362.,
            min_body_h: 89.,
        }
    );

    // 320x540 with 4-line title + step pills: fixed parts alone exceed the viewport, so
    // reserve the full card minimum and let the outer column scroll.
    assert_eq!(
        compute_pinned_card_layout(304., 345., 124., 2, false),
        PinnedCardLayout::Fixed {
            card_h: 469.,
            min_body_h: 124.,
        }
    );

    // Very short window (even smaller than min_card): card keeps its full min_card; zero headings reserved.
    let tiny = 220.;
    assert_eq!(
        compute_pinned_card_layout(tiny, fixed_h, min_body, 3, false),
        PinnedCardLayout::Fixed {
            card_h: min_card,
            min_body_h: min_body,
        }
    );

    // Another section unfolded alongside Questions: card keeps min_card without squeezing body.
    assert_eq!(
        compute_pinned_card_layout(700., fixed_h, min_body, 3, true),
        PinnedCardLayout::Fixed {
            card_h: min_card,
            min_body_h: min_body,
        }
    );
}
