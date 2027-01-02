use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;

use super::*;
use crate::home::Alone;
use crate::terminal::{snapshot_from_vt, ProgramStatus, State};
use crate::Program;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rt-to-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn write_start_file(dir: &Path, session_id: u64, pid: u32, t: u64) {
    let path = dir.join(format!("{session_id}-{pid}.start"));
    fs::write(&path, json!({ "t": t }).to_string()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn write_over_file(dir: &Path, session_id: u64, pid: u32, agent: &str, t: u64, kinds: &[&str]) {
    let path = dir.join(format!("{session_id}-{pid}.over"));
    fs::write(
        &path,
        json!({ "t": t, "pid": pid, "agent": agent, "kinds": kinds }).to_string(),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

struct FakeEnv {
    shell: Option<u32>,
    descendants: Vec<u32>,
    starts: HashMap<u32, u64>,
    pgids: HashMap<u32, u32>,
    front: Option<u32>,
    inner: HashMap<u32, Option<bool>>,
    statuses: HashMap<u32, String>,
}

impl FakeEnv {
    fn good(pid: u32, start_ns: u64, pgid: u32, status: Option<&str>) -> Self {
        let mut starts = HashMap::new();
        starts.insert(pid, start_ns);
        let mut pgids = HashMap::new();
        pgids.insert(pid, pgid);
        let mut inner = HashMap::new();
        inner.insert(pid, Some(false));
        let mut statuses = HashMap::new();
        if let Some(s) = status {
            statuses.insert(pid, s.to_owned());
        }
        Self {
            shell: Some(100),
            descendants: vec![pid],
            starts,
            pgids,
            front: Some(pgid),
            inner,
            statuses,
        }
    }
}

impl ProcEnv for FakeEnv {
    fn shell_pid(&self) -> Option<u32> {
        self.shell
    }
    fn is_descendant(&self, shell: u32, pid: u32) -> bool {
        self.shell == Some(shell) && self.descendants.contains(&pid)
    }
    fn process_start_ns(&self, pid: u32) -> Option<u64> {
        self.starts.get(&pid).copied()
    }
    fn process_pgid(&self, pid: u32) -> Option<u32> {
        self.pgids.get(&pid).copied()
    }
    fn front_job(&self, _shell: u32) -> Option<u32> {
        self.front
    }
    fn is_inner(&self, _shell: u32, pid: u32) -> Option<bool> {
        self.inner.get(&pid).copied().flatten()
    }
    fn claude_session_status(&self, pid: u32) -> Option<String> {
        self.statuses.get(&pid).cloned()
    }
}

fn working_status(job: Option<u32>, subtasks: usize) -> ProgramStatus {
    ProgramStatus {
        state: State::Working,
        app: Some("claude".into()),
        kind: None,
        title: None,
        message: None,
        progress: None,
        subtasks,
        job,
    }
}

fn agy_resting_screen(footer: &str) -> Snapshot {
    let edge = format!("\x1b[38;2;60;64;67m{}\x1b[m", "─".repeat(80));
    let task = "  ● [12:00:00] sleep 600 … running";
    let screen = format!("done\r\n{edge}\r\n>\r\n{edge}\r\n{task}\r\n{edge}\r\n{footer}\x1b[3;3H");
    snapshot_from_vt(80, 20, screen.as_bytes())
}

fn empty_screen() -> Snapshot {
    snapshot_from_vt(80, 20, b"")
}

#[test]
fn evaluate_checks_all_rules_individually_for_claude() {
    let dir = temp_dir("rules-claude");
    let t_start = 10_000_000_000u64;
    let t_over = 12_000_000_000u64;
    let t_now = 14_000_000_000u64; // 2s after over
    let pid = 4200u32;
    let pgid = 4200u32;
    write_start_file(&dir, 7, pid, t_start);
    write_over_file(&dir, 7, pid, "claude", t_over, &["shell"]);
    let marks = TurnMarks::with_start(t_start);
    let env = FakeEnv::good(pid, 9_000_000_000, pgid, Some("shell"));
    let st = working_status(Some(pgid), 1);

    // Baseline: all rules pass.
    let ok = evaluate(
        &dir,
        7,
        Program::Claude,
        &st,
        &marks,
        &empty_screen(),
        &env,
        t_now,
    )
    .expect("all rules pass");
    assert_eq!(ok.over.pid, pid);
    assert_eq!(ok.second, SecondSign::ClaudeShell);

    // Rule 1: non-Working states fail.
    for state in [State::Idle, State::Done, State::Blocked, State::Error] {
        let mut bad_st = st.clone();
        bad_st.state = state;
        assert!(
            evaluate(
                &dir,
                7,
                Program::Claude,
                &bad_st,
                &marks,
                &empty_screen(),
                &env,
                t_now,
            )
            .is_none(),
            "state {state:?} must wait"
        );
    }

    // Rule 2: dead process, reused PID, wrong job, not in front, inner, unreadable inner, old rustermd.
    let mut dead = FakeEnv::good(pid, 9_000_000_000, pgid, Some("shell"));
    dead.starts.clear();
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &st,
        &marks,
        &empty_screen(),
        &dead,
        t_now
    )
    .is_none());

    let reused = FakeEnv::good(pid, t_over + 1, pgid, Some("shell"));
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &st,
        &marks,
        &empty_screen(),
        &reused,
        t_now
    )
    .is_none());

    let mut not_front = FakeEnv::good(pid, 9_000_000_000, pgid, Some("shell"));
    not_front.front = Some(9999);
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &st,
        &marks,
        &empty_screen(),
        &not_front,
        t_now
    )
    .is_none());

    let wrong_job = working_status(Some(9999), 1);
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &wrong_job,
        &marks,
        &empty_screen(),
        &env,
        t_now
    )
    .is_none());

    let no_job = working_status(None, 1);
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &no_job,
        &marks,
        &empty_screen(),
        &env,
        t_now
    )
    .is_none());

    let mut inner_true = FakeEnv::good(pid, 9_000_000_000, pgid, Some("shell"));
    inner_true.inner.insert(pid, Some(true));
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &st,
        &marks,
        &empty_screen(),
        &inner_true,
        t_now
    )
    .is_none());

    let mut inner_none = FakeEnv::good(pid, 9_000_000_000, pgid, Some("shell"));
    inner_none.inner.insert(pid, None);
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &st,
        &marks,
        &empty_screen(),
        &inner_none,
        t_now
    )
    .is_none());

    let mut not_desc = FakeEnv::good(pid, 9_000_000_000, pgid, Some("shell"));
    not_desc.descendants.clear();
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &st,
        &marks,
        &empty_screen(),
        &not_desc,
        t_now
    )
    .is_none());

    // Rule 3: younger than 1 s waits; over <= start waits; missing start waits.
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &st,
        &marks,
        &empty_screen(),
        &env,
        t_over + 999_000_000
    )
    .is_none());
    write_start_file(&dir, 7, pid, t_over);
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &st,
        &marks,
        &empty_screen(),
        &env,
        t_now
    )
    .is_none());
    fs::remove_file(dir.join(format!("7-{pid}.start"))).unwrap();
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &st,
        &marks,
        &empty_screen(),
        &env,
        t_now
    )
    .is_none());
    write_start_file(&dir, 7, pid, t_start);

    // Rule 4: Enter since over waits.
    let enter_marks = TurnMarks::with_start(t_over);
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &st,
        &enter_marks,
        &empty_screen(),
        &env,
        t_now
    )
    .is_none());

    // Rule 5: subtask change or Idle/Done since over waits.
    let sub_marks = TurnMarks::with_start(t_start);
    sub_marks.note_subtasks_change(t_over);
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &st,
        &sub_marks,
        &empty_screen(),
        &env,
        t_now
    )
    .is_none());
    let idle_marks = TurnMarks::with_start(t_start);
    idle_marks.note_idle_or_done(t_over);
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &st,
        &idle_marks,
        &empty_screen(),
        &env,
        t_now
    )
    .is_none());

    // Rule 6: session file must say "shell" (not "busy", "idle", or missing).
    for status in ["busy", "idle"] {
        let bad = FakeEnv::good(pid, 9_000_000_000, pgid, Some(status));
        assert!(
            evaluate(
                &dir,
                7,
                Program::Claude,
                &st,
                &marks,
                &empty_screen(),
                &bad,
                t_now
            )
            .is_none(),
            "session status {status} must wait"
        );
    }
    let missing = FakeEnv::good(pid, 9_000_000_000, pgid, None);
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &st,
        &marks,
        &empty_screen(),
        &missing,
        t_now
    )
    .is_none());

    // Disallowed kind ("subagent", "monitor") or mixed kinds wait.
    for kinds in [
        &["subagent"][..],
        &["monitor"][..],
        &["shell", "subagent"][..],
        &[][..],
    ] {
        write_over_file(&dir, 7, pid, "claude", t_over, kinds);
        assert!(
            evaluate(
                &dir,
                7,
                Program::Claude,
                &st,
                &marks,
                &empty_screen(),
                &env,
                t_now
            )
            .is_none(),
            "kinds {kinds:?} must wait"
        );
    }

    // Broken or symlink .over file waits.
    let over_path = dir.join(format!("7-{pid}.over"));
    fs::write(&over_path, "not json").unwrap();
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &st,
        &marks,
        &empty_screen(),
        &env,
        t_now
    )
    .is_none());
    let real = dir.join("real.over");
    fs::write(
        &real,
        json!({ "t": t_over, "pid": pid, "agent": "claude", "kinds": ["shell"] }).to_string(),
    )
    .unwrap();
    fs::remove_file(&over_path).unwrap();
    symlink(&real, &over_path).unwrap();
    assert!(evaluate(
        &dir,
        7,
        Program::Claude,
        &st,
        &marks,
        &empty_screen(),
        &env,
        t_now
    )
    .is_none());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn evaluate_checks_agy_footer_and_rejects_esc_or_subagent_or_cut_off() {
    let dir = temp_dir("rules-agy");
    let t_start = 10_000_000_000u64;
    let t_over = 12_000_000_000u64;
    let t_now = 14_000_000_000u64;
    let pid = 4300u32;
    write_start_file(&dir, 9, pid, t_start);
    write_over_file(&dir, 9, pid, "agy", t_over, &[]);
    let marks = TurnMarks::with_start(t_start);
    let env = FakeEnv::good(pid, 9_000_000_000, pid, None);
    let st = working_status(Some(pid), 1);

    let resting = agy_resting_screen("? for shortcuts  auto · 1 task(s) · /tasks");
    let ok = evaluate(&dir, 9, Program::Agy, &st, &marks, &resting, &env, t_now)
        .expect("agy resting with 1 task passes");
    assert_eq!(
        ok.second,
        SecondSign::AgyFooter(vec![("task".to_owned(), 1)])
    );
    let two_tasks = agy_resting_screen("? for shortcuts  auto · 2 task(s) · /tasks");
    let ok_two = evaluate(&dir, 9, Program::Agy, &st, &marks, &two_tasks, &env, t_now)
        .expect("agy resting with 2 tasks passes");
    assert_ne!(ok.second, ok_two.second, "task count must be kept");

    for bad_footer in [
        "esc to cancel  auto · 1 task(s) · /tasks",
        "? for shortcuts  auto · 1 subagent · /agents",
        "? for shortcuts  auto · 1 task(s) · /tasks · 1 subagent · /agents",
        "? for shortcuts  auto · 1 task(s) · /tasks · 1 subag",
        "? for shortcuts  auto · 1 tas",
        "? for shortcuts  auto · 0 task(s) · /tasks",
        "? for shortcuts",
    ] {
        let screen = agy_resting_screen(bad_footer);
        assert!(
            evaluate(&dir, 9, Program::Agy, &st, &marks, &screen, &env, t_now).is_none(),
            "footer {bad_footer:?} must wait"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn confirm_twice_requires_identical_over_and_second_sign_after_gap() {
    let c1 = Confirmed {
        over: OverSign {
            t: 100,
            pid: 5,
            agent: "claude".into(),
            kinds: vec!["shell".into()],
        },
        start_ns: 50,
        second: SecondSign::ClaudeShell,
    };
    let c2 = Confirmed {
        over: OverSign {
            t: 200,
            pid: 5,
            agent: "claude".into(),
            kinds: vec!["shell".into()],
        },
        start_ns: 50,
        second: SecondSign::ClaudeShell,
    };

    let t0 = Instant::now();
    let mut seq = vec![Some(c1.clone()), Some(c1.clone())].into_iter();
    let got = confirm_twice(Duration::from_millis(20), || seq.next().flatten());
    assert_eq!(got, Some(c1.clone()));
    assert!(t0.elapsed() >= Duration::from_millis(20));

    let mut changed = vec![Some(c1), Some(c2)].into_iter();
    assert_eq!(
        confirm_twice(Duration::from_millis(1), || changed.next().flatten()),
        None
    );

    let mut gone = vec![
        Some(Confirmed {
            over: OverSign {
                t: 100,
                pid: 5,
                agent: "claude".into(),
                kinds: vec!["shell".into()],
            },
            start_ns: 50,
            second: SecondSign::ClaudeShell,
        }),
        None,
    ]
    .into_iter();
    assert_eq!(
        confirm_twice(Duration::from_millis(1), || gone.next().flatten()),
        None
    );
}

#[test]
fn hook_script_handles_claude_and_agy_orders_bad_input_and_missing_binary() {
    use std::io::Write;

    let root = temp_dir("hook-script");
    let data = root.join("data");
    let hooks = data.join("claude-plugin/hooks");
    let turn_dir = data.join(DIR);
    fs::create_dir_all(&hooks).unwrap();
    fs::create_dir_all(&turn_dir).unwrap();
    fs::set_permissions(&turn_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let script_dst = hooks.join("turn");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin/hooks/turn"),
        &script_dst,
    )
    .unwrap();
    // Non-recursive stand-in executable so lib tests never re-exec the test runner.
    let stub_log = root.join("stub.log");
    let stub_exe = root.join("rusterm-stub");
    fs::write(
        &stub_exe,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            stub_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&stub_exe, fs::Permissions::from_mode(0o755)).unwrap();

    let run = |event: &str, agent: &str, input: &[u8], env: &[(&str, &str)]| {
        let mut child = Command::new("/bin/sh")
            .arg(&script_dst)
            .arg(event)
            .arg(agent)
            .alone()
            .env("PATH", "/usr/bin:/bin")
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(input);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "hook must always exit 0");
        String::from_utf8(out.stdout).unwrap()
    };

    let exe_str = stub_exe.to_str().unwrap();
    let base_env = [
        ("RUSTERM_SESSION_ID", "42"),
        ("RUSTERM_SOCKET", "/tmp/fake.sock"),
        ("RUSTERM_ASK_HOOK", exe_str),
    ];

    // Outside Rusterm tab / RUSTERM_AGENT_CONTEXT=0 -> stub never called, silent for claude, {} for agy.
    assert_eq!(
        run(
            "stop",
            "claude",
            br#"{"background_tasks":[{"type":"shell"}]}"#,
            &[]
        ),
        ""
    );
    assert_eq!(
        run(
            "stop",
            "agy",
            br#"{"conversationId":"a","rootConversationId":"a","fullyIdle":false}"#,
            &[("RUSTERM_AGENT_CONTEXT", "0")]
        )
        .trim(),
        "{}"
    );
    assert!(
        !stub_log.exists(),
        "must not run outside a Rusterm tab or with context=0"
    );

    // Claude start -> silent, dispatches turn-hook without RUSTERM_START_HOOK.
    assert_eq!(run("start", "claude", b"ignored", &base_env), "");
    let log = fs::read_to_string(&stub_log).unwrap();
    assert!(
        log.contains("turn-hook start claude"),
        "expected turn-hook start claude dispatch, got {log:?}"
    );

    // agy stop -> prints `{}` and dispatches turn-hook stop agy.
    assert_eq!(
        run(
            "stop",
            "agy",
            br#"{"conversationId":"a","rootConversationId":"a","fullyIdle":false}"#,
            &base_env
        )
        .trim(),
        "{}"
    );
    let log = fs::read_to_string(&stub_log).unwrap();
    assert!(
        log.contains("turn-hook stop agy"),
        "expected turn-hook stop agy dispatch, got {log:?}"
    );

    // Direct CLI turn-hook tests (fixed ppid so order, late over, and permissions are exact).
    let call_cli = |args: &[&str], input: &[u8]| {
        let mut cursor = std::io::Cursor::new(input);
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(run_cli(&owned, &mut cursor), 0);
    };
    let dir_s = turn_dir.to_str().unwrap();
    // Safety: single-test env for session id
    std::env::set_var("RUSTERM_SESSION_ID", "42");
    call_cli(&["start", "claude", dir_s, "5555"], b"");
    let start_path = turn_dir.join("42-5555.start");
    let over_path = turn_dir.join("42-5555.over");
    assert_eq!(
        fs::metadata(&start_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Words inside message text must never trigger .over.
    let spoof = json!({
        "message": r#"{"background_tasks":[{"type":"shell"}],"fullyIdle":false}"#,
        "background_tasks": [],
    })
    .to_string();
    call_cli(&["stop", "claude", dir_s, "5555"], spoof.as_bytes());
    assert!(
        !over_path.exists(),
        "spoofed message text must not write .over"
    );

    // Stop with shell -> writes 0600 .over newer than .start.
    call_cli(
        &["stop", "claude", dir_s, "5555"],
        br#"{"background_tasks":[{"type":"shell","status":"running"}]}"#,
    );
    assert_eq!(
        fs::metadata(&over_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Stop with subagent / empty / bad JSON / too long -> removes .over.
    call_cli(
        &["stop", "claude", dir_s, "5555"],
        br#"{"background_tasks":[{"type":"subagent","status":"running"}]}"#,
    );
    assert!(!over_path.exists());

    call_cli(
        &["stop", "claude", dir_s, "5555"],
        br#"{"background_tasks":[{"type":"shell"}]}"#,
    );
    assert!(over_path.exists());
    let huge = vec![b' '; (INPUT_LIMIT as usize) + 16];
    call_cli(&["stop", "claude", dir_s, "5555"], &huge);
    assert!(!over_path.exists());

    call_cli(
        &["stop", "claude", dir_s, "5555"],
        br#"{"background_tasks":[{"type":"shell"}]}"#,
    );
    call_cli(&["stop", "claude", dir_s, "5555"], b"{bad");
    assert!(!over_path.exists());

    // agy subagent events (differing ids) do nothing; missing ids on PreInvocation clear .over.
    call_cli(
        &["start", "agy", dir_s, "6666"],
        br#"{"conversationId":"main","rootConversationId":"main"}"#,
    );
    call_cli(
        &["stop", "agy", dir_s, "6666"],
        br#"{"conversationId":"main","rootConversationId":"main","fullyIdle":false}"#,
    );
    let agy_over = turn_dir.join("42-6666.over");
    assert!(agy_over.exists());
    call_cli(
        &["start", "agy", dir_s, "6666"],
        br#"{"conversationId":"sub","rootConversationId":"main"}"#,
    );
    call_cli(
        &["stop", "agy", dir_s, "6666"],
        br#"{"conversationId":"sub","rootConversationId":"main","fullyIdle":true}"#,
    );
    assert!(
        agy_over.exists(),
        "subagent events must not touch main .over"
    );
    // Missing ids on PreInvocation count as main and remove .over.
    call_cli(&["start", "agy", dir_s, "6666"], b"{}");
    assert!(!agy_over.exists());

    // Unwritable folder -> helper returns non-zero (so script removes .over), no panic.
    let ro = root.join("ro");
    fs::create_dir_all(&ro).unwrap();
    fs::set_permissions(&ro, fs::Permissions::from_mode(0o500)).unwrap();
    let mut cursor = std::io::Cursor::new(&br#"{"background_tasks":[{"type":"shell"}]}"#[..]);
    let owned: Vec<String> = ["stop", "claude", ro.to_str().unwrap(), "7777"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    assert_eq!(run_cli(&owned, &mut cursor), 1);
    fs::set_permissions(&ro, fs::Permissions::from_mode(0o700)).unwrap();

    // Missing RUSTERM_ASK_HOOK -> script still removes .over and exits 0.
    let _ = fs::remove_file(&over_path);
    call_cli(
        &["stop", "claude", dir_s, &std::process::id().to_string()],
        br#"{"background_tasks":[{"type":"shell"}]}"#,
    );
    let no_bin_env = [
        ("RUSTERM_SESSION_ID", "42"),
        ("RUSTERM_SOCKET", "/tmp/fake.sock"),
        ("RUSTERM_ASK_HOOK", "/nonexistent/rusterm"),
    ];
    assert_eq!(run("start", "claude", b"", &no_bin_env), "");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn turn_script_removes_over_when_helper_fails() {
    let root = temp_dir("helper-fail");
    let turn_dir = root.join("turn-over");
    fs::create_dir_all(&turn_dir).unwrap();
    fs::set_permissions(&turn_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let claude_script_dir = root.join("claude-plugin/hooks");
    let agy_script_dir = root.join("agent-start");
    fs::create_dir_all(&claude_script_dir).unwrap();
    fs::create_dir_all(&agy_script_dir).unwrap();
    let claude_script = claude_script_dir.join("turn");
    let agy_script = agy_script_dir.join("turn");
    fs::write(&claude_script, crate::start_hook::TURN_SCRIPT).unwrap();
    fs::write(&agy_script, crate::start_hook::TURN_SCRIPT).unwrap();
    fs::set_permissions(&claude_script, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&agy_script, fs::Permissions::from_mode(0o755)).unwrap();

    // Executable helper that fails (simulates crash or unsupported binary).
    let failing = root.join("fail-bin");
    fs::write(&failing, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&failing, fs::Permissions::from_mode(0o755)).unwrap();

    for (event, agent, script, body, expected_out) in [
        (
            "start",
            "agy",
            &agy_script,
            &br#"{"conversationId":"a","rootConversationId":"a"}"#[..],
            "{}",
        ),
        (
            "stop",
            "agy",
            &agy_script,
            &br#"{"conversationId":"a","rootConversationId":"a","fullyIdle":false}"#[..],
            "{}",
        ),
        (
            "stop",
            "claude",
            &claude_script,
            &br#"{"background_tasks":[{"type":"shell"}]}"#[..],
            "",
        ),
    ] {
        let ppid = std::process::id();
        let over_path = turn_dir.join(format!("42-{ppid}.over"));
        fs::write(&over_path, b"{\"t\":1}").unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.arg(script)
            .arg(event)
            .arg(agent)
            .alone()
            .env("PATH", "/usr/bin:/bin")
            .env("RUSTERM_SESSION_ID", "42")
            .env("RUSTERM_SOCKET", "/tmp/fake.sock")
            .env("RUSTERM_ASK_HOOK", &failing)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().unwrap();
        child.stdin.take().unwrap().write_all(body).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{event} {agent} must exit 0");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            expected_out,
            "{event} {agent} stdout"
        );
        assert!(
            !over_path.exists(),
            "{event} {agent}: failing helper must remove stale .over"
        );
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn has_enter_matches_all_kitty_enter_forms() {
    for bytes in [
        &b"\r"[..],
        b"\n",
        b"\x1b[13u",
        b"\x1b[13;1u",
        b"\x1b[13;2u",
        b"\x1b[13;1:1u",
        b"\x1b[13;1:3u",
        b"\x1b[13:13u",
        b"\x1b[13;;13u",
        b"abc\x1b[13;5:1uxyz",
    ] {
        assert!(
            has_enter(bytes),
            "expected Enter match for {:?}",
            String::from_utf8_lossy(bytes)
        );
    }
    for bytes in [
        &b""[..],
        b"hello",
        b"\x1b[130u",
        b"\x1b[113u",
        b"\x1b[13A",
        b"13u",
    ] {
        assert!(
            !has_enter(bytes),
            "expected no Enter match for {:?}",
            String::from_utf8_lossy(bytes)
        );
    }
}
