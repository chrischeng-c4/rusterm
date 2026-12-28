//! Integration tests for Claude Code Auto-Ask nudge (`#36`, Stitch Screen `c63ede278bcb4b7792ba368670c0f8aa`).

#[path = "support/home.rs"]
mod home;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::auto_nudge::{attach_auto_nudge, AutoNudgeConfig, AutoNudgeNotice};
use rusterm::claude_session::encode_project_dir;
use rusterm::daemon::{DaemonEvent, DaemonServer, SpawnSessionRequest};
use rusterm::terminal::{SpawnOptions, State};
use rusterm::{Program, Rusterm, Session, Status, Workspace};
use surface_app::Runtime;

/// A wait this long only ends a hang.
const PATIENCE: Duration = Duration::from_secs(20);

fn temp_sock(label: &str) -> PathBuf {
    PathBuf::from(format!(
        "/tmp/rusterm-nudge-{label}-{}.sock",
        std::process::id()
    ))
}

fn temp_projects_dir(label: &str) -> PathBuf {
    let dir = PathBuf::from(format!(
        "/tmp/rusterm-claude-proj-{label}-{}/projects",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_claude_turn(projects_dir: &Path, cwd: &Path, uuid: &str, text: &str) {
    let dir = projects_dir.join(encode_project_dir(cwd));
    std::fs::create_dir_all(&dir).unwrap();
    let line = serde_json::json!({
        "type": "assistant",
        "uuid": uuid,
        "message": {
            "id": uuid,
            "content": [{ "type": "text", "text": text }]
        }
    });
    std::fs::write(dir.join(format!("{uuid}.jsonl")), format!("{line}\n")).unwrap();
}

/// What each tab is seen to do. Call it after `attach_auto_nudge`: the engine
/// then has each state before the test does.
fn watch_states(daemon: &DaemonServer) -> Receiver<(u64, State)> {
    let (seen, states) = mpsc::channel();
    daemon.state().add_event_listener(Arc::new(move |event| {
        if let DaemonEvent::StatusChanged {
            id,
            status: Some(status),
            ..
        } = event
        {
            let _ = seen.send((id, status.state));
        }
    }));
    states
}

/// Says that the conversation of the tab with the process `pid` is `session`,
/// as Claude Code does in the folder beside `projects`.
fn owns(projects: &Path, pid: u32, session: &str) {
    let dir = projects.with_file_name("sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let file = serde_json::json!({ "pid": pid, "sessionId": session });
    std::fs::write(dir.join(format!("{pid}.json")), file.to_string()).unwrap();
}

/// Starts a tab whose `script` calls [`told`]. It is told to work, and to be
/// done only when it was seen at work: a late reader takes both reports at once,
/// and then no turn has ended. When this returns, the end of the turn was seen.
fn start_turn(
    daemon: &DaemonServer,
    states: &Receiver<(u64, State)>,
    cwd: &Path,
    go: &Path,
    session: &str,
    script: &str,
) -> u64 {
    let mut opts = SpawnOptions::new("/bin/sh", cwd)
        .args(["-c", script])
        .env("PATH", "/usr/bin:/bin")
        .env("GO", go);
    opts.alone();
    let req = SpawnSessionRequest::from_options("devops".into(), opts, false);
    let tab = daemon.state().spawn_session(req).unwrap();
    let id = tab.id;
    owns(&go.with_file_name("projects"), tab.pid.unwrap(), session);
    std::fs::write(go, "").unwrap();
    is_seen(states, id, State::Working);
    std::fs::write(go.with_extension("done"), "").unwrap();
    is_seen(states, id, State::Done);
    id
}

/// Waits until the tab `id` is seen in `state`.
fn is_seen(states: &Receiver<(u64, State)>, id: u64, state: State) {
    let deadline = Instant::now() + PATIENCE;
    let mut seen = Vec::new();
    while seen.last() != Some(&(id, state)) {
        let left = deadline.saturating_duration_since(Instant::now());
        match states.recv_timeout(left) {
            Ok(state) => seen.push(state),
            Err(error) => panic!("tab {id} is not seen as {state:?} ({error}): {seen:?}"),
        }
    }
}

/// Waits in a script until `file` is there.
fn told(file: &str) -> String {
    format!("while [ ! -e \"{file}\" ]; do sleep 0.01; done;")
}

#[test]
fn working_to_done_with_plain_text_question_auto_nudges_real_pty_after_debounce() {
    let sock = temp_sock("fire");
    let projects = temp_projects_dir("fire");
    let cwd = std::fs::canonicalize("/tmp").unwrap();
    write_claude_turn(
        &projects,
        &cwd,
        "turn-ask-1",
        "請選擇你要哪一種實作方式：\n1. 方案 A\n2. 方案 B\n要選哪一個？",
    );

    let daemon = DaemonServer::start(&sock).unwrap();
    let config = AutoNudgeConfig {
        enabled: true,
        debounce: Duration::from_millis(120),
        projects_dir: Some(projects.clone()),
        ..AutoNudgeConfig::default()
    };
    let handle = attach_auto_nudge(daemon.state().clone(), config);

    let states = watch_states(&daemon);
    let script = format!(
        "{} IFS= read -r line; echo \"NUDGED:$line\"; sleep 5",
        turn_ends("")
    );
    let id = start_turn(
        &daemon,
        &states,
        &cwd,
        &projects.join("go"),
        "turn-ask-1",
        &script,
    );
    let transport = daemon.state().get_transport(id).unwrap();

    let deadline = Instant::now() + PATIENCE;
    loop {
        let lines = transport.tail_lines(40).join("\n");
        if lines.contains("NUDGED:") && lines.contains("AskUserQuestion") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "auto-nudge never arrived in PTY; tail:\n{lines}"
        );
        thread::sleep(Duration::from_millis(25));
    }

    assert_eq!(handle.nudge_count(id), 1);

    drop(handle);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&projects);
}

/// Claude Code finishes a turn, with `draft` in its input box.
fn turn_ends(draft: &str) -> String {
    let edge = "─".repeat(80);
    let (work, done) = (told("$GO"), told("$GO.done"));
    format!(
        "{work} printf '\\033]7501;state=working:app=claude-code\\007'; {done} \
         printf '  effort\\r\\n{edge}\\r\\n❯ {draft}\\0337\\r\\n{edge}\\r\\n  status\\0338'; \
         printf '\\033]7501;state=done:app=claude-code\\007';"
    )
}

/// The user writes already, so nobody asks for them (#238).
#[test]
fn a_draft_in_the_input_box_is_not_nudged() {
    let sock = temp_sock("draft");
    let projects = temp_projects_dir("draft");
    let cwd = std::fs::canonicalize("/tmp").unwrap();
    write_claude_turn(
        &projects,
        &cwd,
        "turn-draft-1",
        "Option A: fast\nOption B: safe\nWhich option do you prefer?",
    );
    let daemon = DaemonServer::start(&sock).unwrap();
    let config = AutoNudgeConfig {
        enabled: true,
        debounce: Duration::from_millis(120),
        projects_dir: Some(projects.clone()),
        ..AutoNudgeConfig::default()
    };
    let handle = attach_auto_nudge(daemon.state().clone(), config);
    let states = watch_states(&daemon);
    let start = |go: &str, script: String| {
        start_turn(
            &daemon,
            &states,
            &cwd,
            &projects.join(go),
            "turn-draft-1",
            &script,
        )
    };
    let text = |id| {
        let tab = daemon.state().get_transport(id).unwrap();
        tab.tail_lines(40).join("\n")
    };
    // The tab with the draft is late, and the other one waits until the worker
    // has it in hand.
    let script = format!("sleep 1; stty -echo; {} exec cat", turn_ends("my draft"));
    let drafted = start("draft", script);
    let deadline = Instant::now() + PATIENCE;
    while handle.nudge_count(drafted) != 1 {
        assert!(Instant::now() < deadline, "not due: {}", text(drafted));
        thread::sleep(Duration::from_millis(10));
    }
    // The empty one shows when the nudge would have come.
    let script = format!("stty -echo; {} exec cat", turn_ends(""));
    let empty = start("empty", script);
    let deadline = Instant::now() + PATIENCE;
    while !text(empty).contains("Please present") {
        assert!(Instant::now() < deadline, "no nudge: {}", text(empty));
        thread::sleep(Duration::from_millis(25));
    }
    // One worker: it is through with the draft. What it typed there is ahead of
    // this line, so it shows when the line does.
    let transport = daemon.state().get_transport(drafted).unwrap();
    transport.write_user(b"END\r").unwrap();
    let deadline = Instant::now() + PATIENCE;
    while !text(drafted).contains("END") {
        assert!(Instant::now() < deadline, "no END: {}", text(drafted));
        thread::sleep(Duration::from_millis(10));
    }
    assert!(text(drafted).contains("❯ my draft"), "{}", text(drafted));
    assert!(!text(drafted).contains("Please"), "{}", text(drafted));

    drop(handle);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&projects);
}

#[test]
fn user_input_during_debounce_cancels_pending_nudge() {
    let sock = temp_sock("cancel");
    let projects = temp_projects_dir("cancel");
    let cwd = std::fs::canonicalize("/tmp").unwrap();
    write_claude_turn(
        &projects,
        &cwd,
        "turn-cancel-1",
        "Option A: fast\nOption B: safe\nWhich option do you prefer?",
    );

    let daemon = DaemonServer::start(&sock).unwrap();
    let config = AutoNudgeConfig {
        enabled: true,
        debounce: Duration::from_millis(350),
        projects_dir: Some(projects.clone()),
        ..AutoNudgeConfig::default()
    };
    let handle = attach_auto_nudge(daemon.state().clone(), config);

    // The worker stops here when a nudge is due, until the test lets it go.
    let (reached, due) = mpsc::channel();
    let (go_on, held) = mpsc::channel::<()>();
    handle.before_due(move |id| {
        let _ = reached.send(id);
        let _ = held.recv_timeout(PATIENCE);
    });
    let states = watch_states(&daemon);
    let script = format!(
        "{} printf '\\033]7501;state=working:app=claude-code\\033\\\\'; {} \
         printf '\\033]7501;state=done:app=claude-code\\033\\\\'; exec cat",
        told("$GO"),
        told("$GO.done")
    );
    let start = |go: &str| {
        let go = projects.join(go);
        start_turn(&daemon, &states, &cwd, &go, "turn-cancel-1", &script)
    };
    let answer = |id| {
        let transport = daemon.state().get_transport(id).unwrap();
        transport.write_user(b"A\r").unwrap();
    };
    let is_due = |id| assert_eq!(due.recv_timeout(PATIENCE), Ok(id), "no nudge is due");

    // The user types right after the turn. However slow this is, the worker has
    // not looked before.
    let early = start("early");
    answer(early);
    is_due(early);

    // In the next tab the user types late, longer after the turn than the
    // debounce, and still before the worker looks.
    let late = start("late");
    go_on.send(()).unwrap();
    is_due(late);
    thread::sleep(Duration::from_millis(600));
    answer(late);

    // Nobody types in the last tab. The one worker reaches it only when it is
    // through with the others, and its nudge shows that one could come.
    let quiet = start("quiet");
    go_on.send(()).unwrap();
    is_due(quiet);
    for (id, when) in [(early, "early"), (late, "late")] {
        assert_eq!(
            handle.nudge_count(id),
            0,
            "human input during debounce must cancel the pending nudge ({when})"
        );
    }
    go_on.send(()).unwrap();
    let deadline = Instant::now() + PATIENCE;
    while handle.nudge_count(quiet) != 1 {
        assert!(Instant::now() < deadline, "no nudge without input");
        thread::sleep(Duration::from_millis(10));
    }

    drop(handle);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&projects);
}

#[test]
fn gui_context_row_auto_ask_pill_toggles_and_shows_inline_nudge_notice() {
    let mut session = Session::new("~/dev/rusterm", Some("main"), Program::Claude, Status::Done);
    session.auto_nudge_notice = Some(AutoNudgeNotice {
        reason: "explicit_choice_prompt".into(),
        debounce_ms: 1500,
    });
    let rusterm = Rusterm::new(vec![Workspace::new("devops", vec![session])]);
    let mut ui = Runtime::new(rusterm::app(|| {}, rusterm)).expect("valid view");

    // 1. The pill of the Inspector renders and opens Tab Settings dialog.
    ui.set_viewport(1280., 800.).unwrap();
    ui.activate("inspector-toggle-btn").unwrap();
    assert!(
        ui.dom().by_id("info-auto-nudge").is_some(),
        "Auto-Ask pill in the Inspector"
    );

    // 2. Inline 40px nudge strip renders notice + anti-loop 1/1 + dismiss button.
    assert!(
        ui.dom().by_id("auto-nudge-strip").is_some(),
        "inline auto-nudge strip must render when session has a notice"
    );
    let strip_id = ui.dom().by_id("auto-nudge-strip").unwrap();
    let mut texts = Vec::new();
    let mut stack = vec![strip_id];
    while let Some(node) = stack.pop() {
        let name = ui.dom().get(node).unwrap().name();
        if !name.is_empty() {
            texts.push(name.to_owned());
        }
        let children: Vec<_> = ui.dom().children(node).collect();
        stack.extend(children.into_iter().rev());
    }
    let joined = texts.join(" ");
    assert!(
        joined.contains("Auto-nudged → AskUserQuestion (1.5s)"),
        "expected Stitch notice text, got: {joined}"
    );
    assert!(
        joined.contains("anti-loop 1/1"),
        "expected anti-loop badge, got: {joined}"
    );

    // 3. Clicking dismiss removes the inline notice strip.
    ui.activate("auto-nudge-dismiss").unwrap();
    assert!(ui.dom().by_id("auto-nudge-strip").is_none());

    // 4. Clicking #info-auto-nudge opens Tab Settings with Inherit / On / Off controls.
    ui.activate("info-auto-nudge").unwrap();
    assert!(ui.dom().by_id("tab-settings-dialog").is_some());
    ui.activate("tab-auto-nudge-on").unwrap();
    ui.activate("tab-auto-nudge-off").unwrap();
    ui.activate("tab-auto-nudge-inherit").unwrap();
    ui.activate("tab-settings-close").unwrap();
    assert!(ui.dom().by_id("tab-settings-dialog").is_none());
}
