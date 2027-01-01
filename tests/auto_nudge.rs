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
    owns(go.parent().unwrap(), tab.pid.unwrap(), session);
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
        let joined = transport.tail_lines(40).join("");
        if lines.contains("NUDGED:") && joined.contains("AskUserQuestion") {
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
         printf '\\033[?2004h  effort\\r\\n{edge}\\r\\n❯ {draft}\\0337\\r\\n{edge}\\r\\n  status\\0338'; \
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

/// Number 1 of #569: a key typed right after the end of the paste (`^[[201~`)
/// must arrive after the Enter (`^[[201~^Mk`), never before it (`^[[201~k^M`).
#[test]
fn user_key_after_paste_end_must_follow_enter() {
    let sock = temp_sock("key-order");
    let projects = temp_projects_dir("key-order");
    let cwd = std::fs::canonicalize("/tmp").unwrap();
    write_claude_turn(
        &projects,
        &cwd,
        "turn-key-order",
        "Option A: fast\nOption B: safe\nWhich option do you prefer?",
    );

    let daemon = DaemonServer::start(&sock).unwrap();
    let config = AutoNudgeConfig {
        enabled: true,
        debounce: Duration::from_millis(80),
        projects_dir: Some(projects.clone()),
        ..AutoNudgeConfig::default()
    };
    let handle = attach_auto_nudge(daemon.state().clone(), config);
    let states = watch_states(&daemon);
    let script = format!(
        "printf '\\033[?2004h'; {} stty raw -echo; exec cat -v",
        turn_ends("")
    );
    let id = start_turn(
        &daemon,
        &states,
        &cwd,
        &projects.join("go"),
        "turn-key-order",
        &script,
    );
    let transport = daemon.state().get_transport(id).unwrap();

    // Wait for the end of the bracketed paste (`^[[201~`), then write `k`.
    let deadline = Instant::now() + PATIENCE;
    loop {
        let screen = transport.tail_lines(40).join("\n");
        if screen.contains("^[[201~") {
            transport.write_user(b"k").unwrap();
            break;
        }
        assert!(
            Instant::now() < deadline,
            "paste end never appeared; tail:\n{screen}"
        );
        thread::sleep(Duration::from_millis(1));
    }

    // Wait until both `^M` and `k` appear after `^[[201~`.
    let deadline = Instant::now() + PATIENCE;
    let tail = loop {
        let screen = transport.tail_lines(40).join("\n");
        if let Some(pos) = screen.find("^[[201~") {
            let after = &screen[pos + "^[[201~".len()..];
            if after.contains("^M") && after.contains('k') {
                break after.to_owned();
            }
        }
        assert!(
            Instant::now() < deadline,
            "missing ^M or k after paste end; tail:\n{screen}"
        );
        thread::sleep(Duration::from_millis(5));
    };

    drop(handle);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&projects);

    assert!(
        tail.starts_with("^Mk"),
        "wanted ^[[201~^Mk, got ^[[201~{tail}"
    );
}

/// Number 2 of #569: a key typed after the worker reads `user_input_seq` and
/// decides to send, right before `type_line` runs, must cancel the nudge.
#[test]
fn user_key_between_decision_and_type_line_cancels_nudge() {
    let sock = temp_sock("late-key");
    let projects = temp_projects_dir("late-key");
    let cwd = std::fs::canonicalize("/tmp").unwrap();
    write_claude_turn(
        &projects,
        &cwd,
        "turn-late-key",
        "Option A: fast\nOption B: safe\nWhich option do you prefer?",
    );

    let daemon = DaemonServer::start(&sock).unwrap();
    let config = AutoNudgeConfig {
        enabled: true,
        debounce: Duration::from_millis(80),
        projects_dir: Some(projects.clone()),
        ..AutoNudgeConfig::default()
    };
    let handle = attach_auto_nudge(daemon.state().clone(), config);
    let states = watch_states(&daemon);

    let state_for_hook = daemon.state().clone();
    let (sent_tx, sent_rx) = mpsc::channel();
    handle.before_type(move |id| {
        if let Some(t) = state_for_hook.get_transport(id) {
            t.write_user(b"k").unwrap();
            let _ = sent_tx.send(id);
        }
    });

    // Keep the empty box drawn and delay `cat -v` briefly so `k` is not drawn
    // yet when `type_line` reads the snapshot (simulating Claude Code before redraw).
    let script = format!(
        "printf '\\033[?2004h'; {} stty raw -echo; sleep 0.2; exec cat -v",
        turn_ends("")
    );
    let id = start_turn(
        &daemon,
        &states,
        &cwd,
        &projects.join("go"),
        "turn-late-key",
        &script,
    );
    assert_eq!(sent_rx.recv_timeout(PATIENCE), Ok(id));

    let transport = daemon.state().get_transport(id).unwrap();
    // Wait until `k` is echoed back so any nudge written before or right after would be visible.
    let deadline = Instant::now() + PATIENCE;
    let screen = loop {
        let s = transport.tail_lines(40).join("\n");
        if s.contains('k') {
            thread::sleep(Duration::from_millis(120));
            break transport.tail_lines(40).join("\n");
        }
        assert!(Instant::now() < deadline, "k never echoed; tail:\n{s}");
        thread::sleep(Duration::from_millis(10));
    };

    drop(handle);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&projects);

    assert!(
        !screen.contains("Please present"),
        "nudge must not be typed after user key arrived before type_line; tail:\n{screen}"
    );
}

#[test]
fn auto_nudge_does_not_count_as_user_input_and_skips_notice_when_not_sent() {
    let sock = temp_sock("anti-loop-notice");
    let projects = temp_projects_dir("anti-loop-notice");
    let cwd = std::fs::canonicalize("/tmp").unwrap();
    write_claude_turn(
        &projects,
        &cwd,
        "turn-1",
        "Option A: fast\nOption B: safe\nWhich option do you prefer?",
    );

    let daemon = DaemonServer::start(&sock).unwrap();
    let config = AutoNudgeConfig {
        enabled: true,
        debounce: Duration::from_millis(80),
        projects_dir: Some(projects.clone()),
        ..AutoNudgeConfig::default()
    };
    let handle = attach_auto_nudge(daemon.state().clone(), config);
    let states = watch_states(&daemon);
    let (fired_tx, fired_rx) = mpsc::channel();
    daemon.state().add_event_listener(Arc::new(move |event| {
        if let DaemonEvent::AutoNudgeFired { id, .. } = event {
            let _ = fired_tx.send(id);
        }
    }));

    // 1. A skipped nudge (user key before type_line) sends NO notice.
    let state_for_hook = daemon.state().clone();
    let (hook_tx, hook_rx) = mpsc::channel();
    handle.before_type(move |id| {
        if let Some(t) = state_for_hook.get_transport(id) {
            t.write_user(b"x").unwrap();
            let _ = hook_tx.send(id);
        }
    });
    let script = format!(
        "printf '\\033[?2004h'; {} stty raw -echo; sleep 0.2; exec cat -v",
        turn_ends("")
    );
    let skipped = start_turn(
        &daemon,
        &states,
        &cwd,
        &projects.join("skip"),
        "turn-1",
        &script,
    );
    assert_eq!(hook_rx.recv_timeout(PATIENCE), Ok(skipped));
    assert!(
        fired_rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "skipped nudge must emit no AutoNudgeFired notice"
    );

    // Clear hook for the anti-loop test.
    handle.before_type(|_| {});

    // 2. After one real nudge, a second Working -> Done without user input
    //    must NOT nudge again (send_control_input does not bump user_input_seq).
    let edge = "─".repeat(80);
    let g1 = projects.join("loop");
    let g2 = projects.join("loop2");
    let loop_script = format!(
        "printf '\\033[?2004h'; \
         {} printf '\\033]7501;state=working:app=claude-code\\007'; \
         {} printf '  effort\\r\\n{edge}\\r\\n❯ \\0337\\r\\n{edge}\\r\\n  status\\0338'; \
         printf '\\033]7501;state=done:app=claude-code\\007'; \
         {} printf '\\033]7501;state=working:app=claude-code\\007'; \
         {} printf '  effort\\r\\n{edge}\\r\\n❯ \\0337\\r\\n{edge}\\r\\n  status\\0338'; \
         printf '\\033]7501;state=done:app=claude-code\\007'; \
         stty raw -echo; exec cat -v",
        told(g1.to_str().unwrap()),
        told(g1.with_extension("done").to_str().unwrap()),
        told(g2.to_str().unwrap()),
        told(g2.with_extension("done").to_str().unwrap()),
    );
    let id = start_turn(&daemon, &states, &cwd, &g1, "turn-1", &loop_script);
    assert_eq!(fired_rx.recv_timeout(PATIENCE), Ok(id));
    assert_eq!(handle.nudge_count(id), 1);
    let seq_after = daemon.state().get_transport(id).unwrap().user_input_seq();
    assert_eq!(seq_after, 0, "Auto-Ask must not increment user_input_seq");

    // Second turn finishes with a new transcript turn and no user input.
    write_claude_turn(
        &projects,
        &cwd,
        "turn-1",
        "Second turn: Option A or Option B?",
    );
    std::fs::write(&g2, "").unwrap();
    is_seen(&states, id, State::Working);
    std::fs::write(g2.with_extension("done"), "").unwrap();
    is_seen(&states, id, State::Done);
    assert!(
        fired_rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "second turn without user input must not nudge again"
    );
    assert_eq!(handle.nudge_count(id), 1);

    drop(handle);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&projects);
}

#[test]
fn hold_waiting_behind_existing_hold_rechecks_inside_hold() {
    let sock = temp_sock("behind-hold");
    let projects = temp_projects_dir("behind-hold");
    let cwd = std::fs::canonicalize("/tmp").unwrap();
    write_claude_turn(
        &projects,
        &cwd,
        "turn-behind-hold",
        "Option A: fast\nOption B: safe\nWhich option do you prefer?",
    );

    let daemon = DaemonServer::start(&sock).unwrap();
    let config = AutoNudgeConfig {
        enabled: true,
        debounce: Duration::from_millis(80),
        projects_dir: Some(projects.clone()),
        ..AutoNudgeConfig::default()
    };
    let handle = attach_auto_nudge(daemon.state().clone(), config);
    let states = watch_states(&daemon);
    let (fired_tx, fired_rx) = mpsc::channel();
    daemon.state().add_event_listener(Arc::new(move |event| {
        if let DaemonEvent::AutoNudgeFired { id, .. } = event {
            let _ = fired_tx.send(id);
        }
    }));

    let (release_tx, release_rx) = mpsc::channel::<()>();
    let mut release_rx = Some(release_rx);
    let state_for_hook = daemon.state().clone();
    let (queued_tx, queued_rx) = mpsc::channel();
    handle.before_type(move |id| {
        if let (Some(t), Some(release)) = (state_for_hook.get_transport(id), release_rx.take()) {
            // Place a hold ahead of Auto-Ask's hold.
            let (inside_tx, inside_rx) = mpsc::channel();
            t.hold_input(Box::new(move |_| {
                let _ = inside_tx.send(());
                let _ = release.recv_timeout(PATIENCE);
            }));
            let _ = inside_rx.recv_timeout(PATIENCE);
            let _ = queued_tx.send(id);
        }
    });

    let go = projects.join("go");
    let work2 = projects.join("work2");
    let script = format!(
        "printf '\\033[?2004h'; {} \
         {} printf '\\033]7501;state=working:app=claude-code\\007'; \
         stty raw -echo; exec cat -v",
        turn_ends(""),
        told(work2.to_str().unwrap()),
    );
    let id = start_turn(&daemon, &states, &cwd, &go, "turn-behind-hold", &script);
    assert_eq!(queued_rx.recv_timeout(PATIENCE), Ok(id));
    // Give Auto-Ask time to queue its hold behind our first hold, then move the
    // tab back to Working before releasing our first hold.
    thread::sleep(Duration::from_millis(80));
    std::fs::write(&work2, "").unwrap();
    is_seen(&states, id, State::Working);
    release_tx.send(()).unwrap();

    let transport = daemon.state().get_transport(id).unwrap();
    assert!(
        fired_rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "hold waiting behind another hold must re-check state inside hold"
    );
    assert!(
        !transport
            .tail_lines(40)
            .join("\n")
            .contains("Please present"),
        "must not type once state left Done while waiting behind another hold"
    );

    drop(handle);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&projects);
}
