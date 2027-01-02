//! Step 1 confirmation and Step 2 acceptance tests for #558:
//! an inner interactive `claude` started inside a Claude Code, `agy`, or Codex tab.

use super::*;
use crate::claude_session::{self, Folder, Processes, Transcripts};
use crate::daemon::DaemonStatus;
use crate::other_agent::AgentSession;
use crate::profiles::Binding;
use crate::resume_guard::Places;
use crate::{Program, Rusterm, Session, Status, Workspace};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

struct FakeProcesses(Vec<(u32, u32)>);

impl Processes for FakeProcesses {
    fn table(&self) -> Vec<(u32, u32)> {
        self.0.clone()
    }
    fn args(&self, _pid: u32) -> Vec<String> {
        Vec::new()
    }
    fn cwd(&self, _pid: u32) -> Option<PathBuf> {
        None
    }
    fn start(&self, _pid: u32) -> Option<i64> {
        Some(1_800_000_000)
    }
}

fn scratch(label: &str) -> PathBuf {
    let dir = PathBuf::from(format!("/tmp/rusterm-558-{}-{label}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join(".claude/sessions")).unwrap();
    fs::create_dir_all(dir.join(".claude/projects/-p")).unwrap();
    fs::create_dir_all(dir.join(".gemini/antigravity-cli/conversations")).unwrap();
    dir
}

fn write_transcript(home: &Path, id: &str, age_secs: u64) {
    let path = home.join(".claude/projects/-p").join(format!("{id}.jsonl"));
    fs::write(&path, r#"{"type":"user","message":{"content":"hi"}}"#).unwrap();
    let f = fs::File::options().write(true).open(&path).unwrap();
    f.set_modified(SystemTime::now() - Duration::from_secs(age_secs))
        .unwrap();
}

fn write_agy_db(home: &Path, id: &str, age_secs: u64) {
    let path = home
        .join(".gemini/antigravity-cli/conversations")
        .join(format!("{id}.db"));
    fs::write(&path, b"db").unwrap();
    let f = fs::File::options().write(true).open(&path).unwrap();
    f.set_modified(SystemTime::now() - Duration::from_secs(age_secs))
        .unwrap();
}

fn daemon_status(pid: u32, app: Option<&str>) -> DaemonStatus {
    let status_json = app.map(|a| {
        json!({
            "app": a,
            "state": "Idle",
            "title": "",
            "message": "",
            "progress": null,
            "subtasks": 0
        })
    });
    serde_json::from_value(json!({
        "protocol_version": 2,
        "daemon_pid": 1,
        "uptime_secs": 1,
        "sessions": [{
            "id": 1,
            "tab_id": "t1",
            "workspace": "ws",
            "folder": "/p",
            "branch": null,
            "fallback": null,
            "pid": pid,
            "exit": null,
            "status": status_json,
            "user_input_seq": 0
        }],
        "layout": {
            "selected": 0,
            "workspaces": [{
                "name": "ws",
                "folder": null,
                "selected": 0,
                "tabs": [{ "tab_id": "t1", "folder": "/p", "live": 1 }]
            }]
        }
    }))
    .unwrap()
}

fn places(home: &Path) -> Places {
    Places {
        sessions: Some(home.join(".claude/sessions")),
        home: Some(home.to_owned()),
        processes: Arc::new(FakeProcesses(vec![(1, 1)])),
    }
}

fn what_starts_next(
    home: &Path,
    saved_tab: &Value,
    daemon_status: Option<&DaemonStatus>,
) -> String {
    let parsed: crate::SavedTab = serde_json::from_value(saved_tab.clone()).unwrap();
    let tab = crate::saved_tab_session(&parsed, "/p".to_owned());
    let live_shell = daemon_status.is_some_and(|st| {
        st.sessions
            .iter()
            .any(|s| s.id == 1 && s.pid.is_some() && s.exit.is_none())
    });
    if live_shell {
        return "reattach live shell (no resume typed)".to_owned();
    }
    let mut guards = HashMap::new();
    let p = places(home);
    let binding = Binding::default();
    if tab.waiting_agy().is_some()
        && crate::resume_once::agy_first(&tab, (&p, &binding), None, &mut guards)
    {
        return format!("agy --conversation {}", tab.waiting_agy().unwrap());
    }
    if let Some(id) = &tab.claude_session_id {
        return format!("claude --resume {id}");
    }
    if let Some(id) = tab.waiting_agy() {
        return format!("agy --conversation {id}");
    }
    "plain shell".to_owned()
}

fn detect_with(
    sessions_dir: &Path,
    shell: u32,
    edges: Vec<(u32, u32)>,
    names: &[(u32, &str)],
) -> Detection {
    let folder = Folder::load(sessions_dir);
    let name_of = |pid: u32| {
        names
            .iter()
            .find(|(p, _)| *p == pid)
            .map(|(_, n)| n.as_bytes().to_vec())
    };
    claude_session::detect_trees_with_names(
        &[shell],
        &folder,
        || edges,
        |_| Vec::new(),
        name_of,
        &mut Transcripts::default(),
    )
    .and_then(|mut v| v.pop())
    .unwrap()
}

fn report_of(app: Option<&str>) -> Option<crate::terminal::ProgramStatus> {
    app.map(|a| crate::terminal::ProgramStatus {
        state: crate::terminal::State::Idle,
        app: Some(a.to_owned()),
        kind: None,
        title: None,
        message: None,
        progress: None,
        subtasks: 0,
        job: None,
    })
}

fn run_window_path(
    app: Option<&str>,
    initial_claude: Option<&str>,
    initial_agy: Option<&str>,
    sessions_dir: &Path,
    while_edges: Vec<(u32, u32)>,
    names: &[(u32, &str)],
) -> Value {
    let program = match app {
        Some("claude-code") => Program::Claude,
        Some("agy") => Program::Agy,
        Some("codex") => Program::Codex,
        _ => Program::Shell,
    };
    let mut s = Session::new("/p", None, program, Status::Idle);
    s.live = Some(1);
    s.tab_id = "t1".to_owned();
    s.claude_session_id = initial_claude.map(str::to_owned);
    s.other_agent = initial_agy.map(AgentSession::agy);
    let mut win = Rusterm::new(vec![Workspace::new("ws", vec![s])]);
    let report = report_of(app);
    let det_while = detect_with(sessions_dir, 100, while_edges, names);
    if let Says::Has(claude) = Says::from(det_while) {
        win.session_changed(1, None, report.as_ref(), claude.as_ref(), false);
    }
    let saved = serde_json::to_value(win.saved()).unwrap();
    saved["workspaces"][0]["tabs"][0].clone()
}

fn run_save_ids_path(
    home: &Path,
    app: Option<&str>,
    initial_tab: Value,
    while_edges: Vec<(u32, u32)>,
    after_edges: Vec<(u32, u32)>,
    names: &[(u32, &str)],
    after_ended: bool,
) -> (Value, Result<Vec<String>, String>) {
    let _names = ProcessNamesGuard::set(names);
    let sessions_dir = home.join(".claude/sessions");
    let file = home.join("workspaces.json");
    let initial = json!({
        "version": 2,
        "selected": 0,
        "workspaces": [{
            "name": "ws",
            "folder": null,
            "selected": 0,
            "tabs": [initial_tab]
        }]
    });
    fs::write(&file, serde_json::to_vec_pretty(&initial).unwrap()).unwrap();
    let status = daemon_status(100, app);
    let mut last_res = save_ids_at(
        &status,
        &file,
        &|desks| places_for_test(&status, desks),
        &|_| Some(sessions_dir.clone()),
        Arc::new(move || while_edges.clone()),
        &|_| Vec::new(),
        Arc::new(|_| Some(0)),
    );
    if after_ended {
        last_res = save_ids_at(
            &status,
            &file,
            &|desks| places_for_test(&status, desks),
            &|_| Some(sessions_dir.clone()),
            Arc::new(move || after_edges.clone()),
            &|_| Vec::new(),
            Arc::new(|_| Some(0)),
        );
    }
    let saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    (saved["workspaces"][0]["tabs"][0].clone(), last_res)
}

struct ProcessNamesGuard;

impl ProcessNamesGuard {
    fn set(names: &[(u32, &str)]) -> Self {
        let map: HashMap<u32, Vec<u8>> = names
            .iter()
            .map(|&(pid, name)| (pid, name.as_bytes().to_vec()))
            .collect();
        claude_session::set_test_process_names(Some(map));
        Self
    }
}

impl Drop for ProcessNamesGuard {
    fn drop(&mut self) {
        claude_session::set_test_process_names(None);
    }
}

fn places_for_test(status: &DaemonStatus, desks: &[&Value]) -> HashMap<SessionId, Place> {
    places_impl(status, desks)
}

fn places_impl(status: &DaemonStatus, desks: &[&Value]) -> HashMap<SessionId, Place> {
    super::places(status, desks)
}

fn reachable(tab: &Value, expected_claude: Option<&str>, expected_agy: Option<&str>) -> bool {
    if let Some(id) = expected_claude {
        return ids_of(tab).any(|x| x == id);
    }
    if let Some(id) = expected_agy {
        return tab["other_agent"]["kind"] == "agy" && tab["other_agent"]["session_id"] == id;
    }
    true
}

const AGY_ID: &str = "11111111-1111-1111-1111-111111111111";

/// Step 1 confirmation matrix & Step 2 acceptance test:
/// Runs all 3 tab kinds × 3 end events × 2 timings (while inner runs / after inner ends),
/// prints the observed table, and asserts #558's rule.
#[test]
fn inner_claude_matrix_preserves_own_conversation_and_start() {
    #[derive(Clone, Copy)]
    struct Case {
        label: &'static str,
        app: Option<&'static str>,
        initial_claude: Option<&'static str>,
        initial_agy: Option<&'static str>,
        names: &'static [(u32, &'static str)],
        while_edges: &'static [(u32, u32)],
        after_edges: &'static [(u32, u32)],
        inner_pid: u32,
        inner_file: &'static str,
        outer_file: Option<(u32, &'static str)>,
        expected_next: &'static str,
    }

    let cases = [
        Case {
            label: "claude",
            app: Some("claude-code"),
            initial_claude: Some("sess-outer"),
            initial_agy: None,
            names: &[(100, "zsh")],
            while_edges: &[(100, 1), (101, 100), (102, 101)],
            after_edges: &[(100, 1), (101, 100)],
            inner_pid: 102,
            inner_file: r#"{"sessionId":"sess-inner","name":"inner-name","startedAt":200}"#,
            outer_file: Some((
                101,
                r#"{"sessionId":"sess-outer","name":"outer-name","startedAt":100}"#,
            )),
            expected_next: "claude --resume sess-outer",
        },
        Case {
            label: "agy",
            app: Some("agy"),
            initial_claude: None,
            initial_agy: Some(AGY_ID),
            names: &[(100, "zsh"), (101, "agy"), (102, "zsh")],
            while_edges: &[(100, 1), (101, 100), (102, 101), (103, 102)],
            after_edges: &[(100, 1), (101, 100), (102, 101)],
            inner_pid: 103,
            inner_file: r#"{"sessionId":"sess-inner","name":"inner-name","startedAt":200}"#,
            outer_file: None,
            expected_next: "agy --conversation 11111111-1111-1111-1111-111111111111",
        },
        Case {
            label: "codex",
            app: Some("codex"),
            initial_claude: None,
            initial_agy: None,
            names: &[(100, "zsh"), (101, "codex")],
            while_edges: &[(100, 1), (101, 100), (102, 101)],
            after_edges: &[(100, 1), (101, 100)],
            inner_pid: 102,
            inner_file: r#"{"sessionId":"sess-inner","name":"inner-name","startedAt":200}"#,
            outer_file: None,
            expected_next: "plain shell",
        },
    ];

    println!("| Tab | What ends | Timing | Saved claude_session_id | Saved other_agent | Started next | Own reachable |");
    println!("| --- | --- | --- | --- | --- | --- | --- |");

    for case in cases {
        for after_ended in [false, true] {
            let home = scratch(&format!("step1-{}-{}", case.label, after_ended));
            let sessions_dir = home.join(".claude/sessions");
            if let Some((pid, body)) = case.outer_file {
                fs::write(sessions_dir.join(format!("{pid}.json")), body).unwrap();
                write_transcript(&home, "sess-outer", 120);
            }
            if case.initial_agy.is_some() {
                write_agy_db(&home, AGY_ID, 60);
            }
            write_transcript(&home, "sess-inner", 5);
            fs::write(
                sessions_dir.join(format!("{}.json", case.inner_pid)),
                case.inner_file,
            )
            .unwrap();

            let initial_tab = {
                let mut t = json!({ "tab_id": "t1", "folder": "/p" });
                if let Some(id) = case.initial_claude {
                    t["claude_session_id"] = id.into();
                }
                if let Some(id) = case.initial_agy {
                    t["other_agent"] = json!({ "kind": "agy", "session_id": id });
                }
                t
            };

            let timing = if after_ended { "after" } else { "while" };

            // Assert the exact detection BEFORE saving so a stale Unknown cannot mask a bug.
            let det_while = detect_with(&sessions_dir, 100, case.while_edges.to_vec(), case.names);
            match case.initial_claude {
                Some(outer_id) => {
                    assert!(
                        matches!(&det_while, Detection::Found(info) if info.id == outer_id),
                        "{} / {timing}: expected Found({outer_id}), got {det_while:?}",
                        case.label
                    );
                }
                None => {
                    assert_eq!(
                        det_while,
                        Detection::Gone,
                        "{} / {timing}: expected Gone, got {det_while:?}",
                        case.label
                    );
                }
            }

            // Window path (covers "window ends" and "both end" from window's saved()).
            let win_saved = if after_ended {
                let first_dir = sessions_dir.clone();
                let mut s = Session::new(
                    "/p",
                    None,
                    match case.app {
                        Some("claude-code") => Program::Claude,
                        Some("agy") => Program::Agy,
                        Some("codex") => Program::Codex,
                        _ => Program::Shell,
                    },
                    Status::Idle,
                );
                s.live = Some(1);
                s.tab_id = "t1".to_owned();
                s.claude_session_id = case.initial_claude.map(str::to_owned);
                s.other_agent = case.initial_agy.map(AgentSession::agy);
                let mut win = Rusterm::new(vec![Workspace::new("ws", vec![s])]);
                let report = report_of(case.app);
                let det1 = detect_with(&first_dir, 100, case.while_edges.to_vec(), case.names);
                if let Says::Has(c) = Says::from(det1) {
                    win.session_changed(1, None, report.as_ref(), c.as_ref(), false);
                }
                fs::remove_file(first_dir.join(format!("{}.json", case.inner_pid))).unwrap();
                let det2 = detect_with(&first_dir, 100, case.after_edges.to_vec(), case.names);
                if let Says::Has(c) = Says::from(det2) {
                    win.session_changed(1, None, report.as_ref(), c.as_ref(), false);
                }
                let saved = serde_json::to_value(win.saved()).unwrap();
                saved["workspaces"][0]["tabs"][0].clone()
            } else {
                run_window_path(
                    case.app,
                    case.initial_claude,
                    case.initial_agy,
                    &sessions_dir,
                    case.while_edges.to_vec(),
                    case.names,
                )
            };

            // Reset inner file for save_ids path.
            fs::write(
                sessions_dir.join(format!("{}.json", case.inner_pid)),
                case.inner_file,
            )
            .unwrap();
            let (save_saved, save_res) = if after_ended {
                let _names = ProcessNamesGuard::set(case.names);
                let file = home.join("workspaces.json");
                let initial = json!({
                    "version": 2,
                    "selected": 0,
                    "workspaces": [{ "name": "ws", "folder": null, "selected": 0, "tabs": [initial_tab.clone()] }]
                });
                fs::write(&file, serde_json::to_vec_pretty(&initial).unwrap()).unwrap();
                let status = daemon_status(100, case.app);
                let _ = save_ids_at(
                    &status,
                    &file,
                    &|desks| places_for_test(&status, desks),
                    &|_| Some(sessions_dir.clone()),
                    Arc::new(move || case.while_edges.to_vec()),
                    &|_| Vec::new(),
                    Arc::new(|_| Some(0)),
                );
                fs::remove_file(sessions_dir.join(format!("{}.json", case.inner_pid))).unwrap();
                let r = save_ids_at(
                    &status,
                    &file,
                    &|desks| places_for_test(&status, desks),
                    &|_| Some(sessions_dir.clone()),
                    Arc::new(move || case.after_edges.to_vec()),
                    &|_| Vec::new(),
                    Arc::new(|_| Some(0)),
                );
                let v: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
                (v["workspaces"][0]["tabs"][0].clone(), r)
            } else {
                run_save_ids_path(
                    &home,
                    case.app,
                    initial_tab.clone(),
                    case.while_edges.to_vec(),
                    case.after_edges.to_vec(),
                    case.names,
                    false,
                )
            };

            let fmt_opt = |v: &Value| {
                v.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| "none".to_owned())
            };
            let fmt_agy = |v: &Value| {
                v["session_id"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| "none".to_owned())
            };

            let live_daemon = daemon_status(100, case.app);
            for (what_ends, tab, daemon_state) in [
                ("window ends", &win_saved, Some(&live_daemon)),
                ("rustermd ends", &save_saved, None),
                ("both end", &win_saved, None),
            ] {
                let next = what_starts_next(&home, tab, daemon_state);
                let ok = reachable(tab, case.initial_claude, case.initial_agy);
                println!(
                    "| {} | {} | {} | {} | {} | {} | {} |",
                    case.label,
                    what_ends,
                    timing,
                    fmt_opt(&tab["claude_session_id"]),
                    fmt_agy(&tab["other_agent"]),
                    next,
                    if ok { "yes" } else { "no" }
                );
                assert_eq!(
                    tab.get("claude_session_id").and_then(Value::as_str),
                    case.initial_claude,
                    "{} / {what_ends} / {timing}: claude_session_id",
                    case.label
                );
                assert_eq!(
                    tab["other_agent"]["session_id"].as_str(),
                    case.initial_agy,
                    "{} / {what_ends} / {timing}: other_agent",
                    case.label
                );
                let expected = if daemon_state.is_some() {
                    "reattach live shell (no resume typed)"
                } else {
                    case.expected_next
                };
                assert_eq!(
                    next, expected,
                    "{} / {what_ends} / {timing}: started next",
                    case.label
                );
                assert!(ok, "{} / {what_ends} / {timing}: own reachable", case.label);
            }
            assert_eq!(
                save_res,
                Ok(Vec::new()),
                "{} / {timing}: must not list tab as missing",
                case.label
            );

            let _ = fs::remove_dir_all(&home);
        }
    }
}

#[test]
fn outer_claude_rename_counts_immediately_while_inner_runs() {
    let home = scratch("outer-rename-while-inner");
    let sessions_dir = home.join(".claude/sessions");
    fs::write(
        sessions_dir.join("101.json"),
        r#"{"sessionId":"sess-outer","name":"outer-new","startedAt":100}"#,
    )
    .unwrap();
    fs::write(
        sessions_dir.join("102.json"),
        r#"{"sessionId":"sess-inner","name":"inner-name","startedAt":200}"#,
    )
    .unwrap();
    let edges = vec![(100, 1), (101, 100), (102, 101)];

    // Window path.
    let mut s = Session::new("/p", None, Program::Claude, Status::Idle);
    s.live = Some(1);
    s.claude_session_id = Some("sess-outer".to_owned());
    s.session_name = Some("outer-old".to_owned());
    s.claude_name = Some(crate::pane_name::ClaudeName {
        conversation: "sess-outer".to_owned(),
        name: Some("outer-old".to_owned()),
        source: claude_session::NameSource::Given,
    });
    let mut win = Rusterm::new(vec![Workspace::new("ws", vec![s])]);
    let det = detect_with(&sessions_dir, 100, edges.clone(), &[(100, "zsh")]);
    let Says::Has(Some(found)) = Says::from(det) else {
        panic!("expected outer session while inner runs");
    };
    win.session_changed(
        1,
        None,
        report_of(Some("claude-code")).as_ref(),
        Some(&found),
        false,
    );
    let wtab = &win.workspaces[0].sessions[0];
    assert_eq!(wtab.claude_session_id.as_deref(), Some("sess-outer"));
    assert_eq!(wtab.session_name.as_deref(), Some("outer-new"));

    // Saving outside the window.
    let (tab, res) = run_save_ids_path(
        &home,
        Some("claude-code"),
        json!({
            "tab_id": "t1",
            "folder": "/p",
            "claude_session_id": "sess-outer",
            "session_name": "outer-old",
            "claude_name": { "conversation": "sess-outer", "name": "outer-old" }
        }),
        edges,
        vec![],
        &[(100, "zsh")],
        false,
    );
    assert_eq!(res, Ok(Vec::new()));
    assert_eq!(tab["claude_session_id"], "sess-outer");
    assert_eq!(tab["session_name"], "outer-new");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn waiting_conversations_are_unchanged_by_inner_claude() {
    let home = scratch("waiting-unchanged");
    let sessions_dir = home.join(".claude/sessions");
    fs::write(
        sessions_dir.join("101.json"),
        r#"{"sessionId":"sess-outer","startedAt":100}"#,
    )
    .unwrap();
    fs::write(
        sessions_dir.join("102.json"),
        r#"{"sessionId":"sess-inner","startedAt":200}"#,
    )
    .unwrap();
    let while_edges = vec![(100, 1), (101, 100), (102, 101)];
    let after_edges = vec![(100, 1), (101, 100)];

    for (flag, val) in [("resume_pending", true), ("own_waits", true)] {
        let mut s = Session::new("/p", None, Program::Claude, Status::Idle);
        s.live = Some(1);
        s.claude_session_id = Some("sess-outer".to_owned());
        s.waiting_claude_session_id = Some("sess-waiting".to_owned());
        s.further_waiting_session_ids = vec!["sess-further".to_owned()];
        if flag == "resume_pending" {
            s.resume_pending = val;
        } else {
            s.own_waits = val;
        }
        let mut win = Rusterm::new(vec![Workspace::new("ws", vec![s])]);
        let det = detect_with(&sessions_dir, 100, while_edges.clone(), &[(100, "zsh")]);
        let Says::Has(c) = Says::from(det) else {
            panic!("expected Has");
        };
        win.session_changed(
            1,
            None,
            report_of(Some("claude-code")).as_ref(),
            c.as_ref(),
            false,
        );
        let wtab = &win.workspaces[0].sessions[0];
        assert_eq!(
            wtab.claude_session_id.as_deref(),
            Some("sess-outer"),
            "{flag}"
        );
        assert_eq!(
            wtab.waiting_claude_session_id.as_deref(),
            Some("sess-waiting"),
            "{flag}"
        );
        assert_eq!(
            wtab.further_waiting_session_ids,
            vec!["sess-further"],
            "{flag}"
        );

        let initial_tab = json!({
            "tab_id": "t1",
            "folder": "/p",
            "claude_session_id": "sess-outer",
            "waiting_claude_session_id": "sess-waiting",
            "further_waiting_session_ids": ["sess-further"],
            flag: val,
        });
        let (tab, res) = run_save_ids_path(
            &home,
            Some("claude-code"),
            initial_tab,
            while_edges.clone(),
            after_edges.clone(),
            &[(100, "zsh")],
            false,
        );
        assert_eq!(res, Ok(Vec::new()), "{flag}");
        assert_eq!(tab["claude_session_id"], "sess-outer", "{flag}");
        assert_eq!(tab["waiting_claude_session_id"], "sess-waiting", "{flag}");
        assert_eq!(
            tab["further_waiting_session_ids"],
            json!(["sess-further"]),
            "{flag}"
        );
    }
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn inner_claude_under_agy_and_codex_is_not_in_stop_check_missing_list() {
    let home = scratch("stop-check-missing");
    let sessions_dir = home.join(".claude/sessions");
    fs::write(
        sessions_dir.join("103.json"),
        r#"{"sessionId":"sess-inner","startedAt":200}"#,
    )
    .unwrap();
    for (app, names) in [
        ("agy", &[(101, "agy"), (102, "zsh")][..]),
        ("codex", &[(101, "codex"), (102, "sh")][..]),
    ] {
        let det = detect_with(
            &sessions_dir,
            100,
            vec![(100, 1), (101, 100), (102, 101), (103, 102)],
            names,
        );
        assert_eq!(det, Detection::Gone, "{app}");
        assert!(matches!(Says::from(det), Says::Has(None)), "{app}");
    }
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn unknown_ancestry_keeps_previous_conversation_without_guessing() {
    let home = scratch("unknown-ancestry");
    let sessions_dir = home.join(".claude/sessions");
    fs::write(
        sessions_dir.join("102.json"),
        r#"{"sessionId":"sess-maybe-inner","startedAt":200}"#,
    )
    .unwrap();
    // Process 101 has no known name.
    let det = detect_with(
        &sessions_dir,
        100,
        vec![(100, 1), (101, 100), (102, 101)],
        &[],
    );
    assert_eq!(det, Detection::Unknown);
    assert!(matches!(Says::from(det), Says::NotNow));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn inner_claude_attach_is_ignored_while_outer_attach_still_works() {
    let home = scratch("inner-attach");
    let sessions_dir = home.join(".claude/sessions");
    fs::write(
        sessions_dir.join("111.json"),
        r#"{"sessionId":"bg-a","kind":"bg","jobId":"aaaa","startedAt":9}"#,
    )
    .unwrap();
    fs::write(home.join(".claude/projects/-p/bg-a.jsonl"), "{}").unwrap();
    let folder = Folder::load(&sessions_dir);
    let args = |pid: u32| {
        if pid == 303 {
            vec!["claude".to_owned(), "attach".to_owned(), "aaaa".to_owned()]
        } else {
            Vec::new()
        }
    };
    let inner_names = |pid: u32| match pid {
        301 => Some(b"agy".to_vec()),
        302 => Some(b"zsh".to_vec()),
        _ => None,
    };
    let det_inner = claude_session::detect_trees_with_names(
        &[300],
        &folder,
        || vec![(300, 1), (301, 300), (302, 301), (303, 302), (111, 1)],
        args,
        inner_names,
        &mut Transcripts::default(),
    )
    .and_then(|mut v| v.pop())
    .unwrap();
    assert_eq!(det_inner, Detection::Gone);

    let det_direct = claude_session::detect_trees_with_names(
        &[300],
        &folder,
        || vec![(300, 1), (303, 300), (111, 1)],
        args,
        |pid| (pid == 300).then(|| b"zsh".to_vec()),
        &mut Transcripts::default(),
    )
    .and_then(|mut v| v.pop())
    .unwrap();
    assert!(matches!(det_direct, Detection::Found(ref i) if i.id == "bg-a"));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn already_saved_inner_id_is_not_deleted_and_own_claude_recovers_it() {
    let home = scratch("already-saved-inner");
    let sessions_dir = home.join(".claude/sessions");
    // Only inner runs under agy, and an older version already saved `sess-inner`.
    fs::write(
        sessions_dir.join("102.json"),
        r#"{"sessionId":"sess-inner","startedAt":200}"#,
    )
    .unwrap();
    let (tab, res) = run_save_ids_path(
        &home,
        Some("agy"),
        json!({ "tab_id": "t1", "folder": "/p", "claude_session_id": "sess-inner" }),
        vec![(100, 1), (101, 100), (102, 101)],
        vec![],
        &[(101, "agy")],
        false,
    );
    assert_eq!(res, Ok(Vec::new()));
    assert_eq!(tab["claude_session_id"], "sess-inner");

    // When the tab's own Claude Code is seen again, its id comes back.
    fs::write(
        sessions_dir.join("101.json"),
        r#"{"sessionId":"sess-outer","startedAt":100}"#,
    )
    .unwrap();
    let (tab, res) = run_save_ids_path(
        &home,
        Some("claude-code"),
        json!({ "tab_id": "t1", "folder": "/p", "claude_session_id": "sess-inner" }),
        vec![(100, 1), (101, 100), (102, 101)],
        vec![],
        &[(100, "zsh")],
        false,
    );
    assert_eq!(res, Ok(Vec::new()));
    assert_eq!(tab["claude_session_id"], "sess-outer");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn inner_claude_does_not_steal_another_tabs_conversation() {
    let home = scratch("no-steal");
    let sessions_dir = home.join(".claude/sessions");
    // Tab 1 (agy) runs an inner claude with the same sessionId as tab 2's own claude.
    fs::write(
        sessions_dir.join("102.json"),
        r#"{"sessionId":"sess-b","startedAt":200}"#,
    )
    .unwrap();
    fs::write(
        sessions_dir.join("201.json"),
        r#"{"sessionId":"sess-b","startedAt":100}"#,
    )
    .unwrap();
    let file = home.join("workspaces.json");
    let initial = json!({
        "version": 2,
        "selected": 0,
        "workspaces": [{
            "name": "ws",
            "folder": null,
            "selected": 0,
            "tabs": [
                { "tab_id": "t1", "folder": "/a", "other_agent": { "kind": "agy", "session_id": AGY_ID } },
                { "tab_id": "t2", "folder": "/b", "claude_session_id": "sess-b" }
            ]
        }]
    });
    fs::write(&file, serde_json::to_vec_pretty(&initial).unwrap()).unwrap();
    let status: DaemonStatus = serde_json::from_value(json!({
        "protocol_version": 2,
        "daemon_pid": 1,
        "uptime_secs": 1,
        "sessions": [
            { "id": 1, "tab_id": "t1", "workspace": "ws", "folder": "/a", "branch": null, "fallback": null, "pid": 100, "exit": null, "status": { "app": "agy", "state": "Idle", "title": "", "message": "", "progress": null, "subtasks": 0 }, "user_input_seq": 0 },
            { "id": 2, "tab_id": "t2", "workspace": "ws", "folder": "/b", "branch": null, "fallback": null, "pid": 200, "exit": null, "status": { "app": "claude-code", "state": "Idle", "title": "", "message": "", "progress": null, "subtasks": 0 }, "user_input_seq": 0 }
        ],
        "layout": {
            "selected": 0,
            "workspaces": [{
                "name": "ws",
                "folder": null,
                "selected": 0,
                "tabs": [
                    { "tab_id": "t1", "folder": "/a", "live": 1 },
                    { "tab_id": "t2", "folder": "/b", "live": 2 }
                ]
            }]
        }
    }))
    .unwrap();
    let _names = ProcessNamesGuard::set(&[(101, "agy"), (200, "zsh")]);
    let res = save_ids_at(
        &status,
        &file,
        &|desks| places_for_test(&status, desks),
        &|_| Some(sessions_dir.clone()),
        Arc::new(|| vec![(100, 1), (101, 100), (102, 101), (200, 1), (201, 200)]),
        &|_| Vec::new(),
        Arc::new(|_| Some(0)),
    );
    assert_eq!(res, Ok(Vec::new()));
    let saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let tabs = &saved["workspaces"][0]["tabs"];
    assert!(tabs[0].get("claude_session_id").is_none());
    assert_eq!(tabs[0]["other_agent"]["session_id"], AGY_ID);
    assert_eq!(tabs[1]["claude_session_id"], "sess-b");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn unreadable_ancestor_name_remembers_pass_while_idle_and_keeps_saved_id() {
    let home = scratch("idle-unknown-ancestry");
    let sessions_dir = home.join(".claude/sessions");
    fs::write(
        sessions_dir.join("102.json"),
        r#"{"sessionId":"sess-maybe-inner","startedAt":200}"#,
    )
    .unwrap();
    let _names = ProcessNamesGuard::set(&[]);
    let shells_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let shells_count = Arc::clone(&shells_calls);
    let mut scanner = Scanner::new(
        Arc::new(move || {
            shells_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some(HashMap::from([(
                1,
                Shell {
                    pid: 100,
                    ended: false,
                },
            )]))
        }),
        Arc::new(|| vec![(100, 1), (101, 100), (102, 101)]),
    );
    scanner.set_dir(sessions_dir.clone());
    scanner.rewalk = Duration::from_millis(1);
    let prev = super::tests::info("sess-prev", None);
    let s = super::tests::slot(Some(prev.clone()));
    scanner.register(1, Arc::clone(&s));

    // Initial scan: ancestry is unreadable (101 has no name), so nothing saved changes.
    assert!(scanner.scan().is_empty());
    assert_eq!(super::tests::value(&s), Some(prev.clone()));
    assert_eq!(shells_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(scanner.walks(), 1);

    // Idle periodic checks (even after `rewalk` elapses) must NOT re-read rustermd or process table.
    std::thread::sleep(Duration::from_millis(5));
    for _ in 0..3 {
        assert!(scanner.periodic().is_empty());
        assert_eq!(super::tests::value(&s), Some(prev.clone()));
    }
    assert_eq!(
        shells_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "idle window must not re-read rustermd"
    );
    assert_eq!(scanner.walks(), 1, "idle window must not re-walk processes");

    // Once a session file changes, the next periodic check runs a fresh pass.
    fs::write(
        sessions_dir.join("103.json"),
        r#"{"sessionId":"sess-new","startedAt":300}"#,
    )
    .unwrap();
    let _ = scanner.periodic();
    assert_eq!(shells_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(scanner.walks(), 2);

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn repeated_empty_args_on_claude_ancestor_retries_once_then_remembers_and_recovers() {
    let home = scratch("idle-empty-args-attach");
    let sessions_dir = home.join(".claude/sessions");
    fs::write(
        sessions_dir.join("111.json"),
        r#"{"sessionId":"bg-a","kind":"bg","jobId":"aaaa","startedAt":9}"#,
    )
    .unwrap();
    fs::write(
        sessions_dir.join("302.json"),
        r#"{"sessionId":"inner","startedAt":200}"#,
    )
    .unwrap();
    fs::write(home.join(".claude/projects/-p/bg-a.jsonl"), "{}").unwrap();

    let args_readable = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let args_flag = Arc::clone(&args_readable);
    let shells_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let shells_count = Arc::clone(&shells_calls);

    let mut scanner = Scanner::new(
        Arc::new(move || {
            shells_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some(HashMap::from([(
                1,
                Shell {
                    pid: 300,
                    ended: false,
                },
            )]))
        }),
        Arc::new(|| vec![(300, 1), (301, 300), (302, 301), (111, 1)]),
    );
    scanner.set_dir(sessions_dir.clone());
    scanner.set_names(Arc::new(|pid| match pid {
        300 => Some(b"zsh".to_vec()),
        301 => Some(b"claude".to_vec()),
        _ => None,
    }));
    scanner.set_args(Arc::new(move |pid| {
        if pid == 301 && args_flag.load(std::sync::atomic::Ordering::SeqCst) {
            vec![
                "/x/bin/claude".to_owned(),
                "attach".to_owned(),
                "aaaa".to_owned(),
            ]
        } else {
            Vec::new()
        }
    }));
    scanner.rewalk = Duration::from_millis(1);
    let prev = super::tests::info("sess-prev", None);
    let s = super::tests::slot(Some(prev.clone()));
    scanner.register(1, Arc::clone(&s));

    // Pass 1: empty args on `claude` ancestor 301 -> transient Unknown, keeps saved id.
    assert!(scanner.scan().is_empty());
    assert_eq!(super::tests::value(&s), Some(prev.clone()));
    assert_eq!(shells_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(scanner.walks(), 1);

    // Pass 2: one early retry still sees empty args -> still keeps saved id.
    assert!(scanner.periodic().is_empty());
    assert_eq!(super::tests::value(&s), Some(prev.clone()));
    assert_eq!(shells_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(scanner.walks(), 2);

    // Idle window with args still empty: MUST remember the unchanged failure and stop polling.
    std::thread::sleep(Duration::from_millis(5));
    for _ in 0..3 {
        assert!(scanner.periodic().is_empty());
        assert_eq!(super::tests::value(&s), Some(prev.clone()));
    }
    assert_eq!(
        shells_calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "idle window must not re-read rustermd after one early retry"
    );
    assert_eq!(
        scanner.walks(),
        2,
        "idle window must not re-walk processes after one early retry"
    );

    // Recovery 1: when a session file changes and args are readable again, periodic() recovers.
    args_readable.store(true, std::sync::atomic::Ordering::SeqCst);
    fs::write(
        sessions_dir.join("999.json"),
        r#"{"sessionId":"other","kind":"bg","jobId":"zzzz","startedAt":1}"#,
    )
    .unwrap();
    assert_eq!(scanner.periodic(), vec![1]);
    assert_eq!(
        super::tests::value(&s).map(|i| i.id),
        Some("bg-a".to_owned()),
        "must recover attached job once args are readable and a session file changes"
    );
    assert_eq!(shells_calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert_eq!(scanner.walks(), 3);

    // Recovery 2: repeat empty args -> 1 retry -> remembered -> wake after rewalk recovers too.
    args_readable.store(false, std::sync::atomic::Ordering::SeqCst);
    *s.lock().unwrap() = Some(prev.clone());
    fs::remove_file(sessions_dir.join("999.json")).unwrap();
    assert!(scanner.periodic().is_empty());
    assert_eq!(shells_calls.load(std::sync::atomic::Ordering::SeqCst), 4);
    assert!(scanner.periodic().is_empty());
    assert_eq!(shells_calls.load(std::sync::atomic::Ordering::SeqCst), 5);
    std::thread::sleep(Duration::from_millis(5));
    assert!(scanner.periodic().is_empty());
    assert_eq!(
        shells_calls.load(std::sync::atomic::Ordering::SeqCst),
        5,
        "second empty-args sequence must also stop polling after one retry"
    );
    args_readable.store(true, std::sync::atomic::Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(scanner.scan(), vec![1]);
    assert_eq!(
        super::tests::value(&s).map(|i| i.id),
        Some("bg-a".to_owned()),
        "wake after rewalk must recover attached job once args are readable"
    );
    assert_eq!(shells_calls.load(std::sync::atomic::Ordering::SeqCst), 6);

    let _ = fs::remove_dir_all(&home);
}
