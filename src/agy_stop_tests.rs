//! What "Stop all", the upgrade of `rustermd` and `rusterm update` say of the
//! `agy` tabs (#412, part 3). Every folder and process is made up.

use std::fs;

use serde_json::json;

use super::tests::{open, text_of};
use super::{agy_line_en, agy_line_zh, Ask, Stop};
use crate::agy_scan::Seen;
use crate::daemon_upgrade::{saved_line, Saved};
use crate::other_agent::AgentSession;
use crate::restart_claude::WouldEnd;
use crate::resume_guard::tests::{age, rusterm, tab, Home};
use crate::{Program, Session};

const A: &str = "11111111-2222-3333-4444-555555555555";
const B: &str = "66666666-7777-8888-9999-aaaaaaaaaaaa";

fn agent(id: &str, waits: bool) -> AgentSession {
    AgentSession {
        waits,
        ..AgentSession::agy(id)
    }
}

/// A running tab whose program is `agy`.
fn agy(name: &str, live: u64, id: Option<&str>) -> Session {
    let mut session = tab(None, None);
    session.session_name = Some(name.to_owned());
    session.program = Program::Agy;
    session.live = Some(live);
    session.other_agent = id.map(|id| agent(id, false));
    session
}

fn said(home: &Home, id: &str, seconds: u64) {
    let dir = home.root.join(".gemini/antigravity-cli/conversations");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{id}.db"));
    fs::write(&path, "made up").unwrap();
    age(&path, seconds);
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn counts(tabs: Vec<Session>) -> (usize, usize, usize) {
    let saved = rusterm(tabs).saved_counts();
    (saved.resumable, saved.others, saved.agy)
}

#[test]
fn a_saved_agy_conversation_is_counted() {
    let _home = Home::new();
    let tabs = vec![
        tab(Some("x"), None),
        agy("api", 1, Some(A)),
        agy("notes", 2, None),
        tab(None, None),
    ];
    assert_eq!(counts(tabs), (2, 2, 1));
}

#[test]
fn a_tab_with_both_counts_as_the_one_that_the_resume_takes() {
    let home = Home::new();
    let both = || {
        let mut tab = tab(None, Some("x"));
        tab.other_agent = Some(agent(A, true));
        tab.live = Some(1);
        tab
    };
    let asked = || {
        let mut shown = rusterm(vec![both()]);
        // Without a window the answer is there at once.
        shown.ask_who_resumes();
        let saved = shown.saved_counts();
        (saved.resumable, saved.others, saved.agy)
    };
    age(&home.said("x"), 600);
    said(&home, A, 60);
    assert_eq!(asked(), (1, 0, 1), "agy was used last");
    said(&home, A, 6000);
    assert_eq!(asked(), (1, 0, 0), "Claude was used last");
    // Drawing the question reads no transcript: it has asked before.
    said(&home, A, 60);
    assert_eq!(counts(vec![both()]), (1, 0, 0), "not asked yet");
}

#[test]
fn only_an_agy_whose_conversation_is_not_known_is_lost() {
    let mut old = agy("old id", 3, Some(A));
    old.other_agent = Some(agent(A, true));
    let mut typed = agy("typed", 4, Some(A));
    typed.other_agent = Some(AgentSession {
        asked: true,
        ..agent(A, true)
    });
    let mut ended = agy("ended", 6, None);
    ended.exit = Some(crate::terminal::ExitStatus::Code(0));
    let mut claude = tab(None, None);
    claude.program = Program::Claude;
    claude.live = Some(7);
    let shown = rusterm(vec![
        agy("no id", 1, None),
        agy("saved", 2, Some(A)),
        old,
        typed,
        agy("nothing sent", 5, None),
        ended,
        claude,
    ]);
    let lost = shown.agy_lost(&|live| live == 5, &|_| false);
    assert_eq!(lost, names(&["no id", "old id"]));
}

#[test]
fn the_lines_name_three_and_count_the_rest() {
    assert_eq!(agy_line_en(&[]), None);
    assert_eq!(agy_line_zh(&[]), None);
    assert_eq!(
        agy_line_en(&names(&["docs-site"])).as_deref(),
        Some("1 agy conversation has no saved id and cannot be resumed automatically: docs-site.")
    );
    let five = names(&["a", "b", "c", "d", "e"]);
    assert_eq!(
        agy_line_en(&five).as_deref(),
        Some(
            "5 agy conversations have no saved id and cannot be resumed automatically: \
             a, b, c and 2 more."
        )
    );
    assert_eq!(
        agy_line_zh(&names(&["docs-site"])).as_deref(),
        Some("1 個 agy 對話沒有存到 id，無法自動接回：docs-site。")
    );
    assert_eq!(
        agy_line_zh(&five).as_deref(),
        Some("5 個 agy 對話沒有存到 id，無法自動接回：a、b、c，還有 2 個。")
    );
}

#[test]
fn the_count_line_changes_only_where_there_is_agy() {
    let line = |resumable, agy| {
        saved_line(&Saved {
            resumable,
            agy,
            ..Saved::default()
        })
    };
    assert_eq!(
        line(4, 1),
        "4 tabs have a saved conversation and resume it: 3 Claude, 1 agy."
    );
    assert_eq!(
        line(1, 1),
        "1 tab has a saved conversation and resumes it: 1 agy."
    );
    assert_eq!(
        line(2, 2),
        "2 tabs have a saved conversation and resume it: 2 agy."
    );
    assert_eq!(
        line(1, 0),
        "1 tab has a saved Claude session ID and resumes its conversation."
    );
    for n in [0, 3] {
        assert_eq!(
            line(n, 0),
            format!("{n} tabs have a saved Claude session ID and resume their conversation.")
        );
    }
}

/// The window of a new build counts from the saved file.
#[test]
fn the_saved_file_says_which_agy_tabs_are_lost() {
    let session = |id: u64, app: Option<&str>| {
        json!({ "id": id, "tab_id": format!("t{id}"), "workspace": "w", "folder": "/f",
                "branch": null, "fallback": null, "pid": 100 + id, "exit": null,
                "status": app.map(|app| json!({ "state": "Idle", "app": app,
                    "kind": null, "title": null, "subtasks": 0 })),
                "user_input_seq": 0 })
    };
    let status: crate::daemon::DaemonStatus = serde_json::from_value(json!({
        "protocol_version": 1, "daemon_pid": 1, "uptime_secs": 1, "layout": null,
        "sessions": [
            session(1, Some("antigravity")), session(2, Some("antigravity")),
            session(3, Some("antigravity")), session(4, None),
        ],
    }))
    .unwrap();
    let tab = |id: u64, name: &str| json!({ "tab_id": format!("t{id}"), "session_name": name });
    let mut kept = tab(2, "saved");
    kept["other_agent"] = json!({ "kind": "agy", "session_id": A });
    let saved = json!({ "workspaces": [{ "name": "w", "tabs": [
        tab(1, "no id"), kept, tab(3, "nothing sent"), tab(4, "a shell"),
    ] }] });
    let look = |pid: u32| {
        let mut seen = Seen::default();
        if pid == 103 {
            seen.set_nothing_sent();
        }
        seen
    };
    let lost = crate::claude_scan::agy_lost_saved(&status, &saved, &look);
    assert_eq!(lost, names(&["no id"]));
}

#[test]
fn the_count_of_the_saved_file_knows_agy() {
    let home = Home::new();
    age(&home.said("x"), 600);
    said(&home, A, 60);
    said(&home, B, 60);
    let agy = json!({ "kind": "agy", "session_id": A });
    let other = json!({ "kind": "agy", "session_id": B });
    let file = home.root.join("tabs.json");
    let saved = json!({ "workspaces": [{ "tabs": [
        { "claude_session_id": "x" },
        { "other_agent": agy },
        { "waiting_claude_session_id": "x", "other_agent": other },
        {},
    ] }] });
    fs::write(&file, saved.to_string()).unwrap();
    let counts = crate::daemon_upgrade::saved_tabs(&file).unwrap();
    assert_eq!((counts.resumable, counts.others, counts.agy), (3, 1, 2));
}

/// The window that asks `stop`, with one `agy` tab that would be lost.
fn asking(stop: Stop) -> String {
    let mut shown = rusterm(vec![agy("docs-site", 1, None), agy("api", 2, Some(A))]);
    shown.restart_ask = Some(Ask::new(stop));
    let (mut harness, _, _) = open(shown);
    harness.draw();
    text_of(&harness)
}

#[test]
fn every_question_of_a_stop_names_the_lost_agy_tabs() {
    let _home = Home::new();
    let zh = "1 個 agy 對話沒有存到 id，無法自動接回：docs-site。";
    let quit = asking(Stop::Quit);
    assert!(quit.contains(zh), "{quit}");
    let ends = asking(Stop::WouldEnd(WouldEnd {
        private: 1,
        in_window: 0,
    }));
    assert!(ends.contains(zh), "{ends}");
    let update = asking(Stop::Update { tabs: 2 });
    for line in [
        "1 tab has a saved conversation and resumes it: 1 agy.",
        "1 tab has none and reopens as a plain shell.",
        "1 agy conversation has no saved id and cannot be resumed automatically: docs-site.",
    ] {
        assert!(update.contains(line), "{line}: {update}");
    }
}

#[test]
fn the_list_of_tabs_says_which_agy_comes_back() {
    let _home = Home::new();
    let tabs = vec![agy("docs-site", 1, None), agy("api", 2, Some(A))];
    let ids: Vec<_> = tabs.iter().map(|tab| tab.tab_id.clone()).collect();
    let (_harness, state, sessions) = open(rusterm(tabs));
    let comes_back = |at: usize| {
        let tab = crate::tab_json(state.0, &sessions, &ids[at]).unwrap();
        tab["agy_comes_back"].as_bool()
    };
    assert_eq!((comes_back(0), comes_back(1)), (Some(false), Some(true)));
}

/// One that is stopped or in the background leaves its tab a shell.
#[test]
fn an_agy_that_is_not_in_front_is_lost_too() {
    let shell = |name: &str, live, id| {
        let mut tab = agy(name, live, id);
        tab.program = Program::Shell;
        tab
    };
    let mut claude = shell("claude", 4, None);
    claude.program = Program::Claude;
    let shown = rusterm(vec![
        shell("stopped", 1, None),
        shell("kept", 2, Some(A)),
        shell("plain", 3, None),
        claude,
    ]);
    let lost = shown.agy_lost(&|_| false, &|live| live != 3);
    assert_eq!(lost, names(&["stopped"]));
}

#[test]
fn a_conversation_that_two_tabs_have_is_counted_once() {
    let home = Home::new();
    said(&home, A, 60);
    let tabs = vec![agy("one", 1, Some(A)), agy("two", 2, Some(A))];
    assert_eq!(
        rusterm(tabs.clone()).agy_lost(&|_| false, &|_| true),
        names(&[])
    );
    assert_eq!(counts(tabs), (1, 1, 1));
    let kept = json!({ "other_agent": { "kind": "agy", "session_id": A } });
    let file = home.root.join("tabs.json");
    let saved = json!({ "workspaces": [{ "tabs": [kept.clone()] }],
        "inactive": [{ "workspaces": [{ "tabs": [kept] }] }] });
    fs::write(&file, saved.to_string()).unwrap();
    let saved = crate::daemon_upgrade::saved_tabs(&file).unwrap();
    assert_eq!((saved.resumable, saved.others, saved.agy), (1, 1, 1));
}

#[test]
fn a_name_with_a_line_break_stays_on_its_line() {
    let odd = names(&["a\nb\u{7}c\u{2028}d"]);
    let missing = super::Missing {
        names: odd.clone(),
        doubt: false,
    };
    for line in [
        agy_line_en(&odd),
        agy_line_zh(&odd),
        crate::restart_claude::missing_line(&missing),
        super::missing_line_zh(&missing),
    ] {
        let line = line.unwrap();
        assert!(line.contains("a b c d"), "{line:?}");
    }
}

/// A stop that takes long can end `agy` before the shell of its tab.
#[test]
fn an_agy_that_a_confirmed_stop_ends_is_not_forgotten() {
    let _home = Home::new();
    let mut shown = rusterm(vec![agy("api", 1, Some(A))]);
    shown.quit_confirmed = true;
    shown.agy_seen(1, None, None, &crate::agy_scan::Look::Gone);
    let kept = shown.workspaces[0].sessions[0].other_agent.as_ref();
    assert_eq!(kept.map(|kept| kept.session_id.as_str()), Some(A));
}
