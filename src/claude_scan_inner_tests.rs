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

#[test]
fn missing_transcript_for_claude_attach_is_not_remembered_and_recovers_on_periodic() {
    let home = scratch("missing-transcript-attach");
    let sessions_a = home.join("a/.claude/sessions");
    let sessions_b = home.join("b/.claude/sessions");
    fs::create_dir_all(&sessions_a).unwrap();
    fs::create_dir_all(&sessions_b).unwrap();
    // Tab 1: readable `claude attach aaaa`, job file exists, transcript does NOT yet exist.
    fs::write(
        sessions_a.join("111.json"),
        r#"{"sessionId":"bg-a","kind":"bg","jobId":"aaaa","startedAt":9}"#,
    )
    .unwrap();
    // Tab 2 (mixed-pass check): unreadable ancestor name (stable Unknown) in the same pass.
    fs::write(
        sessions_b.join("402.json"),
        r#"{"sessionId":"inner-b","startedAt":200}"#,
    )
    .unwrap();

    let mut scanner = Scanner::new(
        Arc::new(|| {
            Some(HashMap::from([
                (
                    1,
                    Shell {
                        pid: 300,
                        ended: false,
                    },
                ),
                (
                    2,
                    Shell {
                        pid: 400,
                        ended: false,
                    },
                ),
            ]))
        }),
        Arc::new(|| {
            vec![
                (300, 1),
                (301, 300),
                (111, 1),
                (400, 1),
                (401, 400),
                (402, 401),
            ]
        }),
    );
    scanner.set_names(Arc::new(|pid| match pid {
        300 => Some(b"zsh".to_vec()),
        301 => Some(b"claude".to_vec()),
        400 => Some(b"zsh".to_vec()),
        _ => None, // 401 unreadable
    }));
    scanner.set_args(Arc::new(|pid| {
        if pid == 301 {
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
    let prev_1 = super::tests::info("sess-prev-1", None);
    let prev_2 = super::tests::info("sess-prev-2", None);
    let s1 = super::tests::slot(Some(prev_1.clone()));
    let s2 = super::tests::slot(Some(prev_2.clone()));

    // First check tab 1 alone.
    scanner.register_in(1, Arc::clone(&s1), Some(sessions_a.clone()));
    assert!(scanner.scan().is_empty());
    assert!(scanner.periodic().is_empty());
    assert_eq!(super::tests::value(&s1), Some(prev_1.clone()));

    // Add ONLY the transcript file (no session JSON change, no wake).
    let projects_a = home.join("a/.claude/projects/-p");
    fs::create_dir_all(&projects_a).unwrap();
    fs::write(projects_a.join("bg-a.jsonl"), "{}").unwrap();
    assert_eq!(
        scanner.periodic(),
        vec![1],
        "missing transcript must not be remembered; periodic() must pick up bg-a"
    );
    assert_eq!(
        super::tests::value(&s1).map(|i| i.id),
        Some("bg-a".to_owned())
    );

    // Mixed pass: tab 1 has missing transcript again, tab 2 has stable unknown ancestry.
    fs::remove_file(projects_a.join("bg-a.jsonl")).unwrap();
    *s1.lock().unwrap() = Some(prev_1.clone());
    scanner.register_in(2, Arc::clone(&s2), Some(sessions_b.clone()));
    assert!(scanner.scan().is_empty());
    assert!(scanner.periodic().is_empty());
    fs::write(projects_a.join("bg-a.jsonl"), "{}").unwrap();
    assert_eq!(
        scanner.periodic(),
        vec![1],
        "one missing-transcript tab in a mixed pass must prevent remembering the pass"
    );
    assert_eq!(
        super::tests::value(&s1).map(|i| i.id),
        Some("bg-a".to_owned())
    );
    assert_eq!(
        super::tests::value(&s2),
        Some(prev_2),
        "tab 2 with unreadable ancestor must keep its saved id"
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn ancestry_table_as_data_for_window_save_and_move() {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Node {
        Plain,
        UnreadableName,
        UnreadableFile,
        AgentName,
        AgentFile,
        EmptyArgsClaude,
        ClaudeAttach,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Kind {
        No,
        Yes,
        UnknownStable,
        UnknownTransient,
    }

    const NODES: [Node; 7] = [
        Node::Plain,
        Node::UnreadableName,
        Node::UnreadableFile,
        Node::AgentName,
        Node::AgentFile,
        Node::EmptyArgsClaude,
        Node::ClaudeAttach,
    ];

    fn node_kind(n: Node) -> Kind {
        match n {
            Node::Plain => Kind::No,
            Node::UnreadableName | Node::UnreadableFile => Kind::UnknownStable,
            Node::AgentName | Node::AgentFile | Node::ClaudeAttach => Kind::Yes,
            Node::EmptyArgsClaude => Kind::UnknownTransient,
        }
    }

    fn combine(a: Kind, b: Kind) -> Kind {
        if a == Kind::Yes || b == Kind::Yes {
            Kind::Yes
        } else if a == Kind::UnknownTransient || b == Kind::UnknownTransient {
            Kind::UnknownTransient
        } else if a == Kind::UnknownStable || b == Kind::UnknownStable {
            Kind::UnknownStable
        } else {
            Kind::No
        }
    }

    struct ResetNames;
    impl Drop for ResetNames {
        fn drop(&mut self) {
            claude_session::set_test_process_names(None);
        }
    }
    let _reset = ResetNames;

    type Case = (Option<(Node, Node)>, Kind, &'static str);
    let mut cases: Vec<Case> = Vec::new();
    for &p1 in &NODES {
        for &p2 in &NODES {
            cases.push((
                Some((p1, p2)),
                combine(node_kind(p1), node_kind(p2)),
                "connected",
            ));
        }
    }
    cases.push((None, Kind::UnknownStable, "broken-link"));

    for lower_is_attach in [false, true] {
        for (pair, expected, label) in &cases {
            let tag = format!(
                "tbl-{}-{label}-{}",
                if lower_is_attach { "attach" } else { "file" },
                match pair {
                    Some((a, b)) => format!("{a:?}-{b:?}"),
                    None => "broken".to_owned(),
                }
            );
            let home = scratch(&tag);
            let sessions = home.join(".claude/sessions");
            if lower_is_attach {
                fs::write(
                    sessions.join("111.json"),
                    r#"{"sessionId":"bg-new","name":"New Name","kind":"bg","jobId":"jjjj","startedAt":9}"#,
                )
                .unwrap();
                fs::write(home.join(".claude/projects/-p/bg-new.jsonl"), "{}").unwrap();
            } else {
                fs::write(
                    sessions.join("103.json"),
                    r#"{"sessionId":"new-id","name":"New Name","startedAt":300}"#,
                )
                .unwrap();
            }

            let mut names_map: HashMap<u32, Vec<u8>> = HashMap::from([(100, b"zsh".to_vec())]);
            let mut args_map: HashMap<u32, Vec<String>> = HashMap::new();
            let mut edges = vec![(100, 1)];
            if lower_is_attach {
                edges.push((111, 1));
                names_map.insert(103, b"claude".to_vec());
                args_map.insert(
                    103,
                    vec![
                        "/x/bin/claude".to_owned(),
                        "attach".to_owned(),
                        "jjjj".to_owned(),
                    ],
                );
            }
            if let Some((p1, p2)) = pair {
                edges.extend([(101, 100), (102, 101), (103, 102)]);
                for (pid, node) in [(101_u32, *p1), (102_u32, *p2)] {
                    match node {
                        Node::Plain => {
                            names_map.insert(pid, b"bash".to_vec());
                        }
                        Node::UnreadableName => {}
                        Node::UnreadableFile => {
                            names_map.insert(pid, b"bash".to_vec());
                            fs::write(sessions.join(format!("{pid}.json")), "{not json").unwrap();
                        }
                        Node::AgentName => {
                            names_map.insert(pid, b"agy".to_vec());
                        }
                        Node::AgentFile => {
                            names_map.insert(pid, b"bash".to_vec());
                            fs::write(
                                sessions.join(format!("{pid}.json")),
                                format!(r#"{{"sessionId":"outer-{pid}","startedAt":100}}"#),
                            )
                            .unwrap();
                        }
                        Node::EmptyArgsClaude => {
                            names_map.insert(pid, b"claude".to_vec());
                        }
                        Node::ClaudeAttach => {
                            names_map.insert(pid, b"claude".to_vec());
                            args_map.insert(
                                pid,
                                vec![
                                    "/x/bin/claude".to_owned(),
                                    "attach".to_owned(),
                                    "outerjob".to_owned(),
                                ],
                            );
                        }
                    }
                }
            } else {
                // Broken link: 103 does not reach shell 100, and 101 is omitted from edges.
                edges.push((103, 102));
                names_map.insert(102, b"bash".to_vec());
            }

            // Expected results when walking up from 103.
            let has_agent_file_101 = matches!(pair, Some((Node::AgentFile, _)));
            let has_agent_file_102 = matches!(pair, Some((_, Node::AgentFile)));
            let has_attach_101 = matches!(pair, Some((Node::ClaudeAttach, _)));
            let has_attach_102 = matches!(pair, Some((_, Node::ClaudeAttach)));

            if pair.is_none() {
                // A broken link is unreachable from `shell`, so `children.under(100)`
                // does not contain 103; verify `is_inner` directly returns `None`.
                let children = claude_session::Children::of(&edges);
                let folder = claude_session::Folder::load(&sessions);
                let names_c = names_map.clone();
                assert_eq!(
                    claude_session::is_inner(100, 103, &children, &folder, &move |pid| {
                        names_c.get(&pid).cloned()
                    }),
                    None,
                    "{tag} broken link must stay unknown"
                );
                let _ = fs::remove_dir_all(&home);
                continue;
            }

            // Helper: run saved-file check (`save_ids_at` or `save_ids_at_keeping_names`).
            let run_save = |for_move: bool| -> Value {
                let target = home.join(if for_move { "move.json" } else { "save.json" });
                fs::write(
                    &target,
                    serde_json::to_vec(&serde_json::json!({
                        "version": 1,
                        "selected": 0,
                        "workspaces": [{
                            "name": "ws",
                            "tabs": [{
                                "folder": "/p",
                                "claude_session_id": "old-id",
                                "session_name": "Old Name"
                            }]
                        }]
                    }))
                    .unwrap(),
                )
                .unwrap();
                let status: DaemonStatus = serde_json::from_value(serde_json::json!({
                    "protocol_version": 1,
                    "daemon_pid": 1,
                    "uptime_secs": 1,
                    "sessions": [{
                        "id": 1,
                        "workspace": "ws",
                        "folder": "/p",
                        "branch": null,
                        "fallback": null,
                        "pid": 100,
                        "exit": null,
                        "status": null,
                        "user_input_seq": 0
                    }],
                    "layout": null
                }))
                .unwrap();
                let places = HashMap::from([(1, (0, 0, 0))]);
                claude_session::set_test_process_names(Some(names_map.clone()));
                let edges_c = edges.clone();
                let args_c = args_map.clone();
                let res = if for_move {
                    save_ids_at_keeping_names(
                        &status,
                        &target,
                        &|_| places.clone(),
                        &|_| Some(sessions.clone()),
                        Arc::new(move || edges_c.clone()),
                        &|pid| args_c.get(&pid).cloned().unwrap_or_default(),
                        Arc::new(|_| Some(0)),
                    )
                } else {
                    save_ids_at(
                        &status,
                        &target,
                        &|_| places.clone(),
                        &|_| Some(sessions.clone()),
                        Arc::new(move || edges_c.clone()),
                        &|pid| args_c.get(&pid).cloned().unwrap_or_default(),
                        Arc::new(|_| Some(0)),
                    )
                };
                assert!(res.is_ok(), "{tag} for_move={for_move}: {res:?}");
                serde_json::from_slice(&fs::read(&target).unwrap()).unwrap()
            };

            let target_id = if lower_is_attach { "bg-new" } else { "new-id" };
            let old_owner = serde_json::json!({
                "conversation": "old-id",
                "name": "Old Name"
            });

            // Skip exact multi-agent cases where an outer AgentFile or ClaudeAttach above
            // 103 becomes the selected conversation itself (tested individually below).
            let pure_lower =
                !has_agent_file_101 && !has_agent_file_102 && !has_attach_101 && !has_attach_102;

            if pure_lower {
                let save_tab = run_save(false)["workspaces"][0]["tabs"][0].clone();
                let move_tab = run_save(true)["workspaces"][0]["tabs"][0].clone();

                // Window scanner with `OnUnknown::Keep`.
                let scanner = Scanner::new(
                    Arc::new(|| {
                        Some(HashMap::from([(
                            1,
                            Shell {
                                pid: 100,
                                ended: false,
                            },
                        )]))
                    }),
                    Arc::new({
                        let edges_c = edges.clone();
                        move || edges_c.clone()
                    }),
                );
                let names_c = names_map.clone();
                let args_c = args_map.clone();
                scanner.set_names(Arc::new(move |pid| names_c.get(&pid).cloned()));
                scanner.set_args(Arc::new(move |pid| {
                    args_c.get(&pid).cloned().unwrap_or_default()
                }));
                let prev = super::tests::info("old-id", Some("Old Name"));
                let slot = super::tests::slot(Some(prev.clone()));
                scanner.register_in(1, Arc::clone(&slot), Some(sessions.clone()));
                let _ = scanner.scan();
                let win_val = super::tests::value(&slot);

                match expected {
                    Kind::No => {
                        assert_eq!(save_tab["claude_session_id"], target_id, "{tag} save id");
                        assert_eq!(save_tab["session_name"], "New Name", "{tag} save name");
                        assert_eq!(
                            save_tab["claude_name"]["conversation"], target_id,
                            "{tag} save owner"
                        );
                        assert_eq!(move_tab["claude_session_id"], target_id, "{tag} move id");
                        assert_eq!(move_tab["session_name"], "New Name", "{tag} move name");
                        assert_eq!(
                            move_tab["claude_name"]["conversation"], target_id,
                            "{tag} move owner"
                        );
                        assert_eq!(
                            win_val.as_ref().map(|i| i.id.as_str()),
                            Some(target_id),
                            "{tag} win id"
                        );
                        assert_eq!(
                            win_val.as_ref().and_then(|i| i.name.as_deref()),
                            Some("New Name"),
                            "{tag} win name"
                        );
                    }
                    Kind::Yes => {
                        assert_eq!(save_tab["claude_session_id"], "old-id", "{tag} save id");
                        assert_eq!(save_tab["session_name"], "Old Name", "{tag} save name");
                        assert_eq!(move_tab["claude_session_id"], "old-id", "{tag} move id");
                        assert_eq!(move_tab["session_name"], "Old Name", "{tag} move name");
                        // No outer Claude exists: when no session file is unreadable, the
                        // scanner reports `Gone` (`None`); when an unreadable file sits in
                        // the tree, it returns `Unknown` and keeps the previous slot (`old-id`).
                        let has_unreadable_file = matches!(
                            pair,
                            Some((Node::UnreadableFile, _)) | Some((_, Node::UnreadableFile))
                        );
                        let expected_win = has_unreadable_file.then_some("old-id");
                        assert_eq!(
                            win_val.as_ref().map(|i| i.id.as_str()),
                            expected_win,
                            "{tag} win skipped inner claude"
                        );
                    }
                    Kind::UnknownStable | Kind::UnknownTransient => {
                        // Window & save_ids_at: nothing changes.
                        assert_eq!(save_tab["claude_session_id"], "old-id", "{tag} save id");
                        assert_eq!(save_tab["session_name"], "Old Name", "{tag} save name");
                        assert_eq!(
                            win_val.as_ref().map(|i| i.id.as_str()),
                            Some("old-id"),
                            "{tag} win id"
                        );
                        // Move: conversation IS taken, name & owner stay as for inner!
                        assert_eq!(move_tab["claude_session_id"], target_id, "{tag} move id");
                        assert_eq!(move_tab["session_name"], "Old Name", "{tag} move name");
                        assert_eq!(move_tab["claude_name"], old_owner, "{tag} move owner");
                    }
                }
            } else {
                // When an outer AgentFile or ClaudeAttach is present above 103, the lower
                // `target_id` must ALWAYS be skipped (never taken) in save, move, and window.
                let move_tab = run_save(true)["workspaces"][0]["tabs"][0].clone();
                assert_ne!(
                    move_tab["claude_session_id"], target_id,
                    "{tag} move must never take inner {target_id} past outer agent"
                );
            }

            let _ = fs::remove_dir_all(&home);
        }
    }
}
