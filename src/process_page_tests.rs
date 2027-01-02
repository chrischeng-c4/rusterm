//! The Processes page: the words of the rows, their order, and when command
//! text is asked for.

use std::time::{Duration, Instant};

use surface_app::{Key, KeyPress, Modifiers};
use weave_desktop::testing::Harness;

use crate::process_page::sent::SENT;
use crate::process_page::{
    model, overview_summary, processes_summary, InspectorSection, InspectorSections,
};
use crate::processes::{ProcessRow, RowOrigin, TabProcesses};
use crate::store::{Saved, SavedInspectorSection};
use crate::{Program, Rusterm, Session, Status, Workspace};

const NOW: u64 = 1_000_000_000_000;

fn row(pid: u32, age_s: u64, command: &str) -> ProcessRow {
    ProcessRow {
        pid,
        ppid: 1,
        command: command.to_owned(),
        started_us: NOW - age_s * 1_000_000,
        cpu_pct: 0.,
        rss_bytes: 2 * 1024 * 1024,
        ports: Vec::new(),
        origin: RowOrigin::InTree,
    }
}

fn tab(detailed: bool, rows: Vec<ProcessRow>) -> TabProcesses {
    TabProcesses {
        tab_id: "tab-a".to_owned(),
        detailed,
        rows,
    }
}

fn pids(rows: &[crate::process_page::RowView]) -> Vec<u32> {
    rows.iter().map(|row| row.pid).collect()
}

#[test]
fn the_oldest_process_is_first_and_a_new_one_is_added_at_the_end() {
    let before = tab(true, vec![row(900, 100, "a"), row(5, 10, "b")]);
    assert_eq!(pids(&model(Some(&before), NOW).in_tab), [900, 5]);
    let after = tab(
        true,
        vec![row(2, 1, "new"), row(900, 100, "a"), row(5, 10, "b")],
    );
    assert_eq!(pids(&model(Some(&after), NOW).in_tab), [900, 5, 2]);
}

#[test]
fn a_detached_process_is_in_the_other_group_and_the_summary_counts_both() {
    let mut gone = row(2, 1080, "vite --port 5173");
    gone.origin = RowOrigin::Detached;
    gone.cpu_pct = 0.2;
    gone.ports = vec![5173];
    gone.rss_bytes = 120 * 1024 * 1024;
    let mut busy = row(1, 42, "cargo test");
    busy.cpu_pct = 88.4;
    busy.rss_bytes = 904 * 1024 * 1024;
    let shown = model(Some(&tab(true, vec![busy, gone])), NOW);
    assert_eq!(pids(&shown.in_tab), [1]);
    assert_eq!(pids(&shown.left), [2]);
    assert_eq!(
        shown.summary.as_deref(),
        Some("2 processes · 89% CPU · 1.0 GB")
    );
    assert_eq!(shown.in_tab[0].line, "00:42 · 88% CPU · 904 MB");
    assert_eq!(shown.left[0].line, "18:00 · 0.2% CPU · 120 MB");
    assert_eq!(shown.left[0].tag.as_deref(), Some(":5173 · detached"));
}

#[test]
fn the_tag_says_ports_rush_or_detached() {
    let mut served = row(1, 1, "pnpm dev");
    served.ports = vec![3000];
    let mut many = row(2, 2, "many");
    many.ports = vec![1, 2, 3, 4];
    let mut rush = row(3, 3, "sleep 600");
    rush.origin = RowOrigin::RushRun;
    let mut gone = row(4, 4, "x");
    gone.origin = RowOrigin::Detached;
    let shown = model(Some(&tab(true, vec![served, many, rush, gone])), NOW);
    let tag = |pid: u32| {
        shown
            .in_tab
            .iter()
            .chain(&shown.left)
            .find(|r| r.pid == pid)
            .and_then(|r| r.tag.clone())
    };
    assert_eq!(tag(1).as_deref(), Some(":3000 listening"));
    assert_eq!(tag(2).as_deref(), Some(":1 +3 listening"));
    assert_eq!(tag(3).as_deref(), Some("run by rush"));
    assert_eq!(tag(4).as_deref(), Some("detached"));
}

#[test]
fn a_row_not_yet_read_and_a_row_that_cannot_be_read_say_so() {
    let pending = model(Some(&tab(false, vec![row(1, 1, "")])), NOW);
    assert_eq!(pending.in_tab[0].command, "Reading…");
    let unreadable = model(Some(&tab(true, vec![row(1, 1, "")])), NOW);
    assert_eq!(unreadable.in_tab[0].command, "Command not available");
}

#[test]
fn text_from_outside_is_one_line_without_control_characters() {
    let shown = model(
        Some(&tab(true, vec![row(1, 1, "a\nb\u{1b}[31m\u{202e}c")])),
        NOW,
    );
    assert_eq!(shown.in_tab[0].command, "a b [31mc");
}

#[test]
fn running_time_is_minutes_and_seconds_then_hours_then_days() {
    for (age, words) in [
        (0, "00:00"),
        (190, "03:10"),
        (3599, "59:59"),
        (4320, "1 h 12 min"),
        (90_000, "1 d 1 h"),
    ] {
        let shown = model(Some(&tab(true, vec![row(1, age, "a")])), NOW);
        assert!(
            shown.in_tab[0].line.starts_with(&format!("{words} · ")),
            "{age}: {}",
            shown.in_tab[0].line
        );
    }
}

#[test]
fn no_snapshot_and_no_process_give_no_rows() {
    assert_eq!(model(None, NOW).summary.as_deref(), Some("Reading…"));
    assert_eq!(
        model(Some(&tab(true, Vec::new())), NOW).summary.as_deref(),
        Some("No processes")
    );
}

#[test]
fn the_section_is_wanted_only_when_it_is_really_shown() {
    let mut session = Session::new("~/a", None, Program::Claude, Status::Running);
    let id = session.tab_id.clone();
    session.live = Some(0);
    let mut rusterm = Rusterm::new(vec![Workspace::new("w", vec![session])]);
    rusterm.window = (1280., 800.);
    rusterm.inspector_open = true;
    assert_eq!(rusterm.process_detail(), None, "Overview only");
    rusterm
        .inspector_sections
        .set_open(InspectorSection::Processes, true);
    assert_eq!(rusterm.process_detail(), Some(id));
    for change in [
        |h: &mut Rusterm| h.inspector_open = false,
        |h: &mut Rusterm| h.window = (900., 800.),
        |h: &mut Rusterm| h.workspaces[0].sessions[0].program = Program::Shell,
        |h: &mut Rusterm| h.quit_confirmed = true,
        |h: &mut Rusterm| h.workspaces.clear(),
    ] {
        let mut left = Rusterm::new(Vec::new());
        left.workspaces = rusterm.workspaces.clone();
        left.window = rusterm.window;
        left.inspector_open = true;
        left.inspector_sections
            .set_open(InspectorSection::Processes, true);
        change(&mut left);
        assert_eq!(left.process_detail(), None);
    }
}

#[test]
fn inspector_sections_saved_list_handles_missing_unknown_duplicates_and_bad_values() {
    // Missing field -> default (Overview open, Processes and Questions folded).
    let missing: Saved =
        serde_json::from_value(serde_json::json!({ "selected": 0, "workspaces": [] })).unwrap();
    let sections = InspectorSections::from_saved(&missing.inspector_sections);
    assert_eq!(
        sections.order(),
        vec![
            InspectorSection::Overview,
            InspectorSection::Processes,
            InspectorSection::Questions,
            InspectorSection::Messages,
        ]
    );
    assert!(sections.is_open(InspectorSection::Overview));
    assert!(!sections.is_open(InspectorSection::Processes));
    assert!(!sections.is_open(InspectorSection::Questions));
    assert!(!sections.is_open(InspectorSection::Messages));
    assert!(sections.to_saved().is_empty(), "default omits field");

    // #556 saved list (3 entries, custom order, without `messages`) keeps order and
    // folding of the existing entries and appends `messages` last, folded.
    let old_custom = serde_json::json!([
        { "id": "questions", "open": true },
        { "id": "overview", "open": false },
        { "id": "processes", "open": true }
    ]);
    let old_saved: Saved = serde_json::from_value(serde_json::json!({
        "selected": 0,
        "inspector_sections": old_custom,
        "workspaces": []
    }))
    .unwrap();
    let migrated = InspectorSections::from_saved(&old_saved.inspector_sections);
    assert_eq!(
        migrated.order(),
        vec![
            InspectorSection::Questions,
            InspectorSection::Overview,
            InspectorSection::Processes,
            InspectorSection::Messages,
        ]
    );
    assert!(migrated.is_open(InspectorSection::Questions));
    assert!(!migrated.is_open(InspectorSection::Overview));
    assert!(migrated.is_open(InspectorSection::Processes));
    assert!(!migrated.is_open(InspectorSection::Messages));

    // Unknown id is kept in place and not shown; missing section added at usual place.
    let raw = vec![
        SavedInspectorSection {
            id: "overview".to_owned(),
            open: false,
        },
        SavedInspectorSection {
            id: "loops".to_owned(),
            open: true,
        },
        SavedInspectorSection {
            id: "questions".to_owned(),
            open: true,
        },
    ];
    let with_unknown = InspectorSections::from_saved(&raw);
    assert_eq!(
        with_unknown.order(),
        vec![
            InspectorSection::Overview,
            InspectorSection::Processes,
            InspectorSection::Questions,
            InspectorSection::Messages,
        ]
    );
    assert!(!with_unknown.is_open(InspectorSection::Overview));
    assert!(!with_unknown.is_open(InspectorSection::Processes));
    assert!(with_unknown.is_open(InspectorSection::Questions));
    assert!(!with_unknown.is_open(InspectorSection::Messages));
    let kept = with_unknown.to_saved();
    assert_eq!(
        kept.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
        vec!["overview", "processes", "loops", "questions", "messages"]
    );
    assert!(kept[2].open);

    // Duplicate ids count once (first wins).
    let dup = vec![
        SavedInspectorSection {
            id: "questions".to_owned(),
            open: true,
        },
        SavedInspectorSection {
            id: "questions".to_owned(),
            open: false,
        },
        SavedInspectorSection {
            id: "overview".to_owned(),
            open: false,
        },
    ];
    let deduped = InspectorSections::from_saved(&dup);
    assert_eq!(
        deduped.order(),
        vec![
            InspectorSection::Questions,
            InspectorSection::Overview,
            InspectorSection::Processes,
            InspectorSection::Messages,
        ]
    );
    assert!(deduped.is_open(InspectorSection::Questions));
    assert_eq!(deduped.entries().len(), 4);

    // Missing overview & processes inserts them before questions; messages last.
    let only_q = InspectorSections::from_saved(&[SavedInspectorSection {
        id: "questions".to_owned(),
        open: true,
    }]);
    assert_eq!(
        only_q.order(),
        vec![
            InspectorSection::Overview,
            InspectorSection::Processes,
            InspectorSection::Questions,
            InspectorSection::Messages,
        ]
    );

    // Unreadable values fall back to first-start state without losing the rest of the file.
    for bad in [
        serde_json::json!("oops"),
        serde_json::json!(42),
        serde_json::json!(true),
        serde_json::json!({ "overview": true }),
        serde_json::json!(null),
        serde_json::json!([123]),
        serde_json::json!([{ "id": "overview" }]),
        serde_json::json!([{ "id": "overview", "open": "yes" }]),
    ] {
        let saved: Saved = serde_json::from_value(serde_json::json!({
            "selected": 3,
            "inspector_open": true,
            "inspector_sections": bad,
            "workspaces": []
        }))
        .unwrap();
        assert_eq!(saved.selected, 3);
        assert!(saved.inspector_open);
        assert!(saved.inspector_sections.is_empty());
    }
}

#[test]
fn pinning_reorders_without_saving_supports_transient_fold_and_resets_for_next_question() {
    let mut s1 = Session::new("~/a", Some("main"), Program::Claude, Status::Running);
    s1.live = Some(10);
    s1.path = Some(std::path::PathBuf::from("/made/up"));
    let mut s2 = Session::new("~/b", Some("dev"), Program::Claude, Status::Running);
    s2.live = Some(20);
    let mut rusterm = Rusterm::new(vec![Workspace::new("w", vec![s1.clone(), s2.clone()])]);
    rusterm.window = (1280., 800.);
    rusterm.inspector_open = true;
    rusterm
        .inspector_sections
        .set_open(InspectorSection::Processes, true);
    let saved_before = serde_json::to_string(&rusterm.saved()).unwrap();

    // Pin Q1 on tab 1: Questions moves first and unfolds, others fold, saved unchanged.
    rusterm.asks.push_test_waiting("tok-1", 10);
    rusterm.workspaces[0].sessions[0].asking = true;
    let tab1 = rusterm.workspaces[0].sessions[0].clone();
    let tab2 = rusterm.workspaces[0].sessions[1].clone();
    assert_eq!(
        rusterm.effective_section_order(&tab1),
        vec![
            InspectorSection::Questions,
            InspectorSection::Overview,
            InspectorSection::Processes,
            InspectorSection::Messages,
        ]
    );
    assert!(rusterm.section_open(&tab1, InspectorSection::Questions));
    assert!(!rusterm.section_open(&tab1, InspectorSection::Overview));
    assert!(!rusterm.section_open(&tab1, InspectorSection::Processes));
    assert!(!rusterm.section_open(&tab1, InspectorSection::Messages));
    assert_eq!(rusterm.counted_folder(), None);
    assert_eq!(rusterm.process_detail(), None);
    assert_eq!(
        serde_json::to_string(&rusterm.saved()).unwrap(),
        saved_before
    );

    // Tab 2 (no question) keeps normal saved order & folding.
    assert_eq!(
        rusterm.effective_section_order(&tab2),
        vec![
            InspectorSection::Overview,
            InspectorSection::Processes,
            InspectorSection::Questions,
            InspectorSection::Messages,
        ]
    );
    assert!(rusterm.section_open(&tab2, InspectorSection::Overview));
    assert!(rusterm.section_open(&tab2, InspectorSection::Processes));

    // User folds pinned Questions and unfolds Overview and Messages while Q1 waits (still unsaved).
    assert!(!rusterm.toggle_section(&tab1, InspectorSection::Questions));
    assert!(rusterm.toggle_section(&tab1, InspectorSection::Overview));
    assert!(rusterm.toggle_section(&tab1, InspectorSection::Messages));
    assert!(!rusterm.section_open(&tab1, InspectorSection::Questions));
    assert!(rusterm.section_open(&tab1, InspectorSection::Overview));
    assert!(rusterm.section_open(&tab1, InspectorSection::Messages));
    assert_eq!(
        rusterm.counted_folder(),
        Some(std::path::PathBuf::from("/made/up"))
    );
    assert_eq!(
        serde_json::to_string(&rusterm.saved()).unwrap(),
        saved_before
    );

    // Second question (tok-2) unfolds Questions again and folds Overview/Messages again.
    rusterm.asks.clear_test_waiting();
    rusterm.asks.push_test_waiting("tok-2", 10);
    assert!(rusterm.section_open(&tab1, InspectorSection::Questions));
    assert!(!rusterm.section_open(&tab1, InspectorSection::Overview));
    assert!(!rusterm.section_open(&tab1, InspectorSection::Messages));

    // Question ends: saved order and folding return.
    rusterm.asks.clear_test_waiting();
    rusterm.workspaces[0].sessions[0].asking = false;
    rusterm.clear_stale_inspector_pin_overrides();
    let tab1_after = rusterm.workspaces[0].sessions[0].clone();
    assert_eq!(
        rusterm.effective_section_order(&tab1_after),
        vec![
            InspectorSection::Overview,
            InspectorSection::Processes,
            InspectorSection::Questions,
            InspectorSection::Messages,
        ]
    );
    assert!(rusterm.section_open(&tab1_after, InspectorSection::Overview));
    assert!(rusterm.section_open(&tab1_after, InspectorSection::Processes));
    assert!(!rusterm.section_open(&tab1_after, InspectorSection::Questions));
    assert!(!rusterm.section_open(&tab1_after, InspectorSection::Messages));
}

#[test]
fn header_summaries_use_memory_only_and_omit_unknown_values() {
    let mut session = Session::new("~/a", None, Program::Claude, Status::Running);
    session.path = Some(std::path::PathBuf::from("/repo"));
    session.live = Some(0);
    let mut rusterm = Rusterm::new(vec![Workspace::new("w", vec![session.clone()])]);
    assert_eq!(overview_summary(&rusterm, &session), None);
    assert_eq!(processes_summary(&rusterm, &session, None), None);

    session.branch = Some("main".to_owned());
    assert_eq!(
        overview_summary(&rusterm, &session).as_deref(),
        Some("main")
    );
    rusterm.changes.insert(
        std::path::PathBuf::from("/repo"),
        crate::inspector::Changes {
            files: 3,
            additions: 10,
            deletions: 2,
        },
    );
    assert_eq!(
        overview_summary(&rusterm, &session).as_deref(),
        Some("main · 3 files")
    );

    let empty = tab(false, Vec::new());
    assert_eq!(processes_summary(&rusterm, &session, Some(&empty)), None);
    let two = tab(false, vec![row(1, 1, ""), row(2, 2, "")]);
    assert_eq!(
        processes_summary(&rusterm, &session, Some(&two)).as_deref(),
        Some("2")
    );
}

#[test]
fn folding_state_is_saved() {
    let mut rusterm = Rusterm::new(vec![Workspace::new("w", Vec::new())]);
    let before = serde_json::to_string(&rusterm.saved()).unwrap();
    rusterm
        .inspector_sections
        .set_open(InspectorSection::Processes, true);
    let after = serde_json::to_string(&rusterm.saved()).unwrap();
    assert_ne!(after, before);
    assert!(after.contains("inspector_sections"));
}

/// Building the words of 200 rows. Run: cargo test --release --lib
/// measure_the_view -- --ignored --nocapture
#[test]
#[ignore = "measurement, run in a release build"]
fn measure_the_view_with_200_rows() {
    let rows = (0..200)
        .map(|i| row(1000 + i, u64::from(i), "cargo test --workspace --locked"))
        .collect();
    let mut session = Session::new("~/a", None, Program::Claude, Status::Running);
    session.live = Some(0);
    let tab = tab(true, rows);
    let start = Instant::now();
    for _ in 0..100 {
        std::hint::black_box(model(Some(&tab), NOW));
    }
    println!("MEASURE model of 200 rows: {:?}", start.elapsed() / 100);
    let start = Instant::now();
    for _ in 0..100 {
        std::hint::black_box(crate::process_page::list(Some(&tab), NOW));
    }
    println!("MEASURE view of 200 rows: {:?}", start.elapsed() / 100);
}

/// The window with a real shell and the real wiring, to see what is asked of
/// the sampler when the page is left in each way.
struct Live(Harness);

impl Live {
    fn open(script: &'static str) -> Self {
        Self::open_kept(script, None)
    }

    /// With `file`, the window has the workspaces that are saved in it.
    fn open_kept(script: &'static str, file: Option<std::path::PathBuf>) -> Self {
        SENT.with(|sent| sent.borrow_mut().clear());
        let mut harness = Harness::open(1280., 800., move |wake| {
            let launch = move || {
                Ok(crate::Launch {
                    options: crate::terminal::SpawnOptions::new("/bin/sh", "/")
                        .args(["-c", script]),
                    fallback: false,
                })
            };
            let clipboard = surface_platform::Clipboard::memory();
            let wake = move || wake.wake();
            match file {
                Some(file) => crate::live_app_at(wake, launch, clipboard, file),
                None => crate::live_app(wake, launch, clipboard),
            }
        });
        harness.draw();
        Self(harness)
    }

    /// The expanded state of the section header `id`.
    fn expanded(&self, id: &str) -> Option<bool> {
        let dom = self.0.runtime().dom();
        let node = dom.by_id(id)?;
        dom.get(node).ok()?.expanded_state()
    }

    fn has(&self, id: &str) -> bool {
        self.0.runtime().dom().by_id(id).is_some()
    }

    fn wait(&mut self, id: &str, present: bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.has(id) != present {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(self.0.take_wake(left), "{id} present: {present}");
        }
    }

    fn press(&mut self, id: &str) {
        self.0.runtime_mut().activate(id).unwrap();
        self.0.draw();
        self.0.draw();
    }

    fn key(&mut self, key: Key, meta: bool) {
        let press = KeyPress::new(
            key,
            Modifiers {
                meta,
                ..Modifiers::default()
            },
        );
        if !self.0.runtime_mut().key(&press).unwrap() {
            self.0.runtime_mut().shortcut(&press).unwrap();
        }
        self.0.draw();
        self.0.draw();
    }

    fn chord(&mut self, letter: &str) {
        self.key(Key::Character(letter.into()), true);
    }

    fn sent(&self) -> Option<String> {
        SENT.with(|sent| sent.borrow().last().cloned().flatten())
    }

    /// An agent tab with the Processes section unfolded.
    fn on_the_page() -> Self {
        let script = "stty -echo; \
            printf '\\033]7501;state=working:app=claude-code\\033\\\\'; read a; \
            printf '\\033]7501;state=clear\\033\\\\'; read b";
        let mut live = Self::open(script);
        live.press("inspector-toggle-btn");
        live.wait("inspector-section-processes", true);
        assert_eq!(live.sent(), None, "Processes starts folded");
        live.press("inspector-section-processes");
        assert!(live.has("inspector-processes"));
        assert!(live.sent().is_some(), "asked while the section is open");
        live
    }
}

#[test]
fn folded_section_and_a_closed_or_narrow_inspector_ask_for_nothing() {
    let mut live = Live::on_the_page();
    let asked = live.sent();
    live.press("inspector-section-processes");
    assert_eq!(live.sent(), None, "folded");
    live.press("inspector-section-processes");
    assert_eq!(live.sent(), asked);
    live.press("inspector-close-btn");
    assert_eq!(live.sent(), None, "closed");
    live.press("inspector-toggle-btn");
    assert_eq!(live.sent(), asked);
    live.0.resize(900., 800.);
    live.0.draw();
    assert_eq!(live.sent(), None, "narrow");
    live.0.resize(1280., 800.);
    live.0.draw();
    assert_eq!(live.sent(), asked);
}

#[test]
fn another_tab_or_workspace_and_a_closed_tab_follow_the_shown_tab() {
    let mut live = Live::on_the_page();
    let first = live.sent();
    live.chord("t");
    live.wait("inspector-section-processes", true);
    let second = live.sent();
    assert!(second.is_some() && second != first, "{first:?} {second:?}");
    live.press("session-0");
    assert_eq!(live.sent(), first, "back");
    live.press("session-1");
    assert_eq!(live.sent(), second);
    live.chord("w");
    if live.has("dialog-confirm-btn") {
        live.press("dialog-confirm-btn");
    }
    assert!(!live.has("session-1"), "the tab is closed");
    assert_eq!(live.sent(), first, "the closed tab is left");
}

#[test]
fn another_workspace_asks_for_its_own_tab_and_a_shell_there_for_nothing() {
    let folder = std::env::temp_dir().join(format!("rusterm-pages-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("workspaces.json");
    let tab = serde_json::json!({ "folder": "/" });
    let workspace = |name: &str| serde_json::json!({ "name": name, "folder": null, "selected": 0, "tabs": [tab] });
    let saved = serde_json::json!({
        "version": 1,
        "selected": 0,
        "workspaces": [workspace("one"), workspace("two")],
    });
    std::fs::write(&file, serde_json::to_vec(&saved).unwrap()).unwrap();
    // The first tab that starts is an agent, the second stays a shell.
    let script = "stty -echo; if mkdir \"$MARK\" 2>/dev/null; then \
        printf '\\033]7501;state=working:app=claude-code\\033\\\\'; fi; read a";
    let script = script.replace("$MARK", folder.join("first").to_str().unwrap());
    let mut live = Live::open_kept(script.leak(), Some(file));
    live.press("inspector-toggle-btn");
    live.wait("inspector-section-processes", true);
    live.press("inspector-section-processes");
    let first = live.sent();
    assert!(first.is_some());
    live.key(Key::ArrowDown, true);
    live.wait("inspector-section-processes", false);
    assert_eq!(live.sent(), None, "a shell in the other workspace");
    live.key(Key::ArrowUp, true);
    live.wait("inspector-section-processes", true);
    assert_eq!(live.sent(), first, "the choice is kept");
    drop(live);
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn an_agent_that_ends_makes_the_tab_a_shell_and_keeps_the_choice() {
    let mut live = Live::on_the_page();
    live.key(Key::Enter, false);
    live.wait("inspector-section-processes", false);
    assert!(!live.has("inspector-processes"));
    assert_eq!(live.sent(), None);
}

#[test]
fn section_headers_report_disclosure_expanded_state() {
    let mut live = Live::on_the_page();
    assert_eq!(live.expanded("inspector-section-processes"), Some(true));
    assert_eq!(live.expanded("inspector-section-overview"), Some(true));
    live.press("inspector-section-overview");
    assert_eq!(live.expanded("inspector-section-overview"), Some(false));
    assert_eq!(live.expanded("inspector-section-processes"), Some(true));
}

#[test]
fn move_visible_by_handles_every_section_ends_and_round_trips() {
    use InspectorSection::{Messages, Overview, Processes, Questions};
    let all = [Overview, Processes, Questions, Messages];

    let mut sections = InspectorSections::default();
    // Ends are no-ops.
    assert!(!sections.move_visible_by(Overview, &all, -1));
    assert!(!sections.move_visible_by(Messages, &all, 1));
    assert!(sections.to_saved().is_empty());

    // Move Messages up twice: [Overview, Messages, Processes, Questions].
    assert!(sections.move_visible_by(Messages, &all, -1));
    let o1 = sections.order();
    assert_eq!(o1, vec![Overview, Processes, Messages, Questions]);
    assert_eq!(
        InspectorSections::from_saved(&sections.to_saved()).order(),
        o1
    );

    assert!(sections.move_visible_by(Messages, &o1, -1));
    let o2 = sections.order();
    assert_eq!(o2, vec![Overview, Messages, Processes, Questions]);
    assert_eq!(
        InspectorSections::from_saved(&sections.to_saved()).order(),
        o2
    );

    // Move Overview down past Messages: [Messages, Overview, Processes, Questions].
    assert!(sections.move_visible_by(Overview, &o2, 1));
    let o3 = sections.order();
    assert_eq!(o3, vec![Messages, Overview, Processes, Questions]);
    assert_eq!(
        InspectorSections::from_saved(&sections.to_saved()).order(),
        o3
    );

    // Moving back to default makes to_saved() empty again.
    assert!(sections.move_visible_by(Messages, &o3, 1));
    assert!(sections.move_visible_by(Messages, &sections.order(), 1));
    assert!(sections.move_visible_by(Messages, &sections.order(), 1));
    assert_eq!(sections.order(), all);
    assert!(sections.to_saved().is_empty());
}

#[test]
fn move_visible_skips_hidden_sections_and_keeps_their_relative_order() {
    use InspectorSection::{Messages, Overview, Processes, Questions};
    // Shell tab: only Overview and Messages are visible; Processes (index 1)
    // and Questions (index 2) stay at their saved indices.
    let mut sections = InspectorSections::default();
    assert!(sections.move_visible_by(Overview, &[Overview, Messages], 1));
    assert_eq!(
        sections.order(),
        vec![Messages, Processes, Questions, Overview]
    );
    let round = InspectorSections::from_saved(&sections.to_saved());
    assert_eq!(
        round.order(),
        vec![Messages, Processes, Questions, Overview]
    );

    // Moving Overview back up past Messages restores the default order.
    assert!(sections.move_visible_by(Overview, &[Messages, Overview], -1));
    assert_eq!(
        sections.order(),
        vec![Overview, Processes, Questions, Messages]
    );

    // Drag Messages (pos 1 in [Overview, Messages]) to slot 0.
    let mut s2 = InspectorSections::default();
    assert!(s2.move_section_to_slot(Messages, &[Overview, Messages], 0));
    assert_eq!(s2.order(), vec![Messages, Processes, Questions, Overview]);
    // Dropping at own slot (pos or pos + 1) is a no-op.
    assert!(!s2.move_section_to_slot(Messages, &[Messages, Overview], 0));
    assert!(!s2.move_section_to_slot(Messages, &[Messages, Overview], 1));
}

#[test]
fn move_preserves_unknown_sections_at_start_middle_and_end() {
    use InspectorSection::{Messages, Overview};
    let entry = |id: &str, open: bool| SavedInspectorSection {
        id: id.to_owned(),
        open,
    };
    let raw = vec![
        entry("future_start", true),
        entry("overview", true),
        entry("future_mid", false),
        entry("processes", false),
        entry("questions", false),
        entry("messages", false),
        entry("future_end", true),
    ];
    let mut sections = InspectorSections::from_saved(&raw);
    assert!(sections.move_section_to_slot(Messages, &InspectorSection::ALL, 0));
    let ids: Vec<&str> = sections.entries().iter().map(|e| e.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "future_start",
            "messages",
            "future_mid",
            "overview",
            "processes",
            "questions",
            "future_end",
        ]
    );
    // Round-trip through to_saved -> from_saved keeps exact indices and open flags.
    let round = InspectorSections::from_saved(&sections.to_saved());
    assert_eq!(round.entries(), sections.entries());
    assert!(round.is_open(Overview));
    assert!(!round.is_open(Messages));
    assert_eq!(
        InspectorSections::from_saved(&round.to_saved()).entries()[0].id,
        "future_start"
    );
    assert_eq!(
        InspectorSections::from_saved(&round.to_saved()).entries()[2].id,
        "future_mid"
    );
    assert_eq!(
        InspectorSections::from_saved(&round.to_saved()).entries()[6].id,
        "future_end"
    );
}

#[test]
fn move_with_pinned_question_keeps_questions_saved_place() {
    use InspectorSection::{Messages, Overview, Processes, Questions};
    let mut sections = InspectorSections::default();
    // Questions is pinned at top visually (saved at index 2), so movable is
    // [Overview, Processes, Messages].
    let movable = [Overview, Processes, Messages];
    assert!(sections.move_visible_by(Messages, &movable, -1));
    assert_eq!(
        sections.order(),
        vec![Overview, Messages, Questions, Processes]
    );
    // Move Overview down past Messages while Questions is still excluded.
    let movable2 = [Overview, Messages, Processes];
    assert!(sections.move_visible_by(Overview, &movable2, 1));
    // Saved Questions stays at index 2!
    assert_eq!(sections.order()[2], Questions);
    assert_eq!(
        sections.order(),
        vec![Messages, Overview, Questions, Processes]
    );
    // Dropping via slot keeps Questions untouched at index 2.
    assert!(sections.move_section_to_slot(Processes, &[Messages, Overview, Processes], 0));
    assert_eq!(
        sections.order(),
        vec![Processes, Messages, Questions, Overview]
    );
}

#[test]
fn insertion_slot_uses_card_vertical_midpoints() {
    use surface::Rect;
    use InspectorSection::{Messages, Overview, Processes};
    let cards = [
        (Overview, Rect::new(0., 100., 300., 40.)),  // mid 120
        (Processes, Rect::new(0., 146., 300., 40.)), // mid 166
        (Messages, Rect::new(0., 192., 300., 40.)),  // mid 212
    ];
    assert_eq!(crate::process_page::insertion_slot(90., &cards), 0);
    assert_eq!(crate::process_page::insertion_slot(119., &cards), 0);
    assert_eq!(crate::process_page::insertion_slot(121., &cards), 1);
    assert_eq!(crate::process_page::insertion_slot(165., &cards), 1);
    assert_eq!(crate::process_page::insertion_slot(167., &cards), 2);
    assert_eq!(crate::process_page::insertion_slot(211., &cards), 2);
    assert_eq!(crate::process_page::insertion_slot(250., &cards), 3);
}

#[test]
fn stale_drag_session_is_inactive_for_every_owner_change_and_move_replaces_it() {
    use InspectorSection::{Messages, Overview};

    let make_app = || {
        let mut s1 = Session::new("~/a", Some("main"), Program::Claude, Status::Running);
        s1.live = Some(10);
        let mut s2 = Session::new("~/b", Some("dev"), Program::Claude, Status::Running);
        s2.live = Some(20);
        let mut app = Rusterm::new(vec![Workspace::new("w", vec![s1, s2])]);
        app.window = (1280., 800.);
        app.inspector_open = true;
        app
    };

    // 1. Inspector closed and reopened.
    let mut app = make_app();
    let s_old = app.current_drag_session().expect("open");
    app.record_section_drag_move(Messages, &s_old, 0);
    assert!(app.has_active_section_drag());
    app.inspector_open = false;
    assert_eq!(app.current_drag_session(), None);
    assert!(!app.has_active_section_drag());
    app.inspector_open = true;
    let s_new = app.current_drag_session().expect("reopened");
    assert_ne!(s_new, s_old);
    assert!(!app.has_active_section_drag());
    let shown = app.workspaces[0].sessions[0].clone();
    assert!(app.active_section_drag(&shown).is_none());
    // A Move of the new session replaces the stale record.
    app.record_section_drag_move(Overview, &s_new, 2);
    assert!(app.has_active_section_drag());
    assert_eq!(
        app.active_section_drag(&shown)
            .map(|d| (d.section, d.target_slot)),
        Some((Overview, 2))
    );

    // 2. Shown tab changed.
    let mut app = make_app();
    let s_old = app.current_drag_session().expect("tab 0");
    app.record_section_drag_move(Messages, &s_old, 0);
    app.workspaces[0].selected = 1;
    let s_new = app.current_drag_session().expect("tab 1");
    assert_ne!(s_new, s_old);
    assert!(!app.has_active_section_drag());
    app.record_section_drag_move(Messages, &s_new, 1);
    assert!(app.has_active_section_drag());

    // 3. Waiting question pinned.
    let mut app = make_app();
    let s_old = app.current_drag_session().expect("unpinned");
    app.record_section_drag_move(Messages, &s_old, 0);
    app.asks.push_test_waiting("tok-1", 10);
    app.workspaces[0].sessions[0].asking = true;
    let s_new = app.current_drag_session().expect("pinned");
    assert_ne!(s_new, s_old);
    assert!(!app.has_active_section_drag());
    app.record_section_drag_move(Messages, &s_new, 0);
    assert!(app.has_active_section_drag());

    // 4. Movable section list changed (agent tab becomes shell, losing Processes).
    let mut app = make_app();
    let s_old = app.current_drag_session().expect("agent");
    app.record_section_drag_move(Messages, &s_old, 0);
    app.workspaces[0].sessions[0].program = Program::Shell;
    let s_new = app.current_drag_session().expect("shell");
    assert_ne!(s_new, s_old);
    assert!(!app.has_active_section_drag());
    // A stale Move from s_old does nothing.
    app.record_section_drag_move(Messages, &s_old, 1);
    assert!(!app.has_active_section_drag());
    // A Move from s_new replaces the old record.
    app.record_section_drag_move(Messages, &s_new, 0);
    assert!(app.has_active_section_drag());
}
