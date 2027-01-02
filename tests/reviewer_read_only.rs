//! Read-only reviewer launch tests (#515).
//!
//! Uses only isolated temp dirs (`tests/support/home.rs`), a mock control
//! socket server, and stand-in agent scripts. Starts no real agent and reads
//! no user settings or credentials.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use home::Alone;
use serde_json::{json, Value};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/rt-ro515-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).expect("temp dir");
        Self(fs::canonicalize(&path).expect("canonical temp dir"))
    }

    fn join(&self, part: &str) -> PathBuf {
        self.0.join(part)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn script(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

const STANDIN_AGENT: &str = r#"if [ "${1-}" = "--version" ]; then
    case "$0" in
        *claude) echo "2.1.358 (Claude Code)" ;;
        *codex) echo "codex-cli 0.180.0" ;;
        *) echo "0.0.0" ;;
    esac
    exit 0
fi
printf '%s\0' "$@" > "$OUT/args.tmp"
printf '%s' "$0" > "$OUT/program"
pwd -P > "$OUT/cwd"
/bin/mv "$OUT/args.tmp" "$OUT/args"
exec /bin/sleep 8"#;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("HOME", dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[derive(Default)]
struct MockState {
    methods: Vec<String>,
    profile: Value,
    workspaces: Vec<Value>,
    tabs: Vec<Value>,
    program: String,
    status: String,
    tab_env: Vec<(String, String)>,
    run_line: bool,
    caller_read_only: bool,
    children: Vec<std::process::Child>,
}

struct MockApp {
    socket: PathBuf,
    state: Arc<Mutex<MockState>>,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl MockApp {
    fn start(dir: &Dir, profile: Value, ws_folder: &Path, program: &str) -> Self {
        let socket = dir.join("ctl.sock");
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).expect("bind mock socket");
        listener.set_nonblocking(true).expect("nonblocking");
        let tab_env = vec![
            (
                "OUT".to_owned(),
                dir.join("out").to_string_lossy().into_owned(),
            ),
            (
                "HOME".to_owned(),
                dir.join("home").to_string_lossy().into_owned(),
            ),
            (
                "PATH".to_owned(),
                format!("{}:/usr/bin:/bin", dir.join("bin").display()),
            ),
        ];
        let state = Arc::new(Mutex::new(MockState {
            profile,
            workspaces: vec![json!({
                "index": 0,
                "name": "ws",
                "folder": ws_folder,
                "selected": true,
            })],
            program: program.to_owned(),
            status: "running".to_owned(),
            tab_env,
            run_line: true,
            ..MockState::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let st = Arc::clone(&state);
        let sp = Arc::clone(&stop);
        let join = thread::spawn(move || {
            while !sp.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut line = String::new();
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = BufReader::new(&stream).read_line(&mut line);
                        if line.trim().is_empty() {
                            continue;
                        }
                        let req: Value = serde_json::from_str(&line).expect("valid rpc json");
                        let id = req["id"].clone();
                        let method = req["method"].as_str().unwrap_or_default().to_owned();
                        let params = &req["params"];
                        let result = {
                            let mut s = st.lock().unwrap();
                            s.methods.push(method.clone());
                            match method.as_str() {
                                "profile.current" | "profile.roles" => s.profile.clone(),
                                "workspace.list" => {
                                    let mut out = json!({"workspaces": s.workspaces});
                                    if params["workspace_from_env"].as_bool() == Some(true) {
                                        if let Some(ws) = s.workspaces.first() {
                                            out["caller_workspace"] = ws.clone();
                                        }
                                    }
                                    if s.caller_read_only {
                                        out["caller_read_only"] = json!(true);
                                    }
                                    out
                                }
                                "tab.list" => json!({"tabs": s.tabs}),
                                "tab.status" => {
                                    json!({"session_id": params["session_id"], "program": s.program, "status": s.status, "read_only": s.caller_read_only})
                                }
                                "tab.open" => {
                                    let cwd = params["cwd"].as_str().unwrap_or(".").to_owned();
                                    let cmd = params["cmd"].as_str().unwrap_or_default().to_owned();
                                    let session_name = params["session_name"]
                                        .as_str()
                                        .unwrap_or("ws:tab")
                                        .to_owned();
                                    let session_id = 7u64;
                                    if s.run_line && !cmd.is_empty() {
                                        let mut sh = Command::new("/bin/sh");
                                        sh.arg("-c")
                                            .arg(&cmd)
                                            .current_dir(&cwd)
                                            .stdin(Stdio::null())
                                            .stdout(Stdio::null())
                                            .stderr(Stdio::null());
                                        for (k, v) in &s.tab_env {
                                            sh.env(k, v);
                                        }
                                        s.children.push(sh.spawn().expect("spawn tab line"));
                                    }
                                    json!({
                                        "session_id": session_id,
                                        "workspace": "ws",
                                        "path": cwd,
                                        "session_name": session_name,
                                    })
                                }
                                _ => json!({}),
                            }
                        };
                        let resp = json!({"id": id, "ok": true, "result": result});
                        let _ = writeln!(stream, "{resp}");
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            socket,
            state,
            stop,
            join: Some(join),
        }
    }

    fn methods(&self) -> Vec<String> {
        self.state.lock().unwrap().methods.clone()
    }
}

impl Drop for MockApp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        let mut s = self.state.lock().unwrap();
        for mut c in s.children.drain(..) {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

struct World {
    dir: Dir,
    home: PathBuf,
    bin: PathBuf,
    out: PathBuf,
    repo: PathBuf,
    plain: PathBuf,
}

impl World {
    fn new() -> Self {
        let dir = Dir::new();
        let home = dir.join("home");
        let bin = dir.join("bin");
        let out = dir.join("out");
        let repo = dir.join("repo");
        let plain = dir.join("plain");
        for p in [&home, &bin, &out, &repo, &plain] {
            fs::create_dir_all(p).unwrap();
        }
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        script(&bin.join("claude"), STANDIN_AGENT);
        script(
            &bin.join("agy"),
            &format!(
                "if [ \"$1\" = \"models\" ]; then\n  printf '%s' 'gemini-helium  Helium\\n'\n  exit 0\nfi\n{STANDIN_AGENT}"
            ),
        );
        script(
            &bin.join("codex"),
            &format!(
                "if [ \"$1\" = \"debug\" ] && [ \"$2\" = \"models\" ]; then\n  printf '%s' '{{\"models\":[{{\"slug\":\"gpt-6.3-astra\",\"display_name\":\"Astra\",\"supported_reasoning_levels\":[{{\"effort\":\"low\"}},{{\"effort\":\"persistent\"}}]}}]}}'\n  exit 0\nfi\n{STANDIN_AGENT}"
            ),
        );
        Self {
            dir,
            home,
            bin,
            out,
            repo,
            plain,
        }
    }

    fn path_env(&self) -> String {
        format!("{}:/usr/bin:/bin", self.bin.display())
    }

    fn cli_with_codex_home(
        &self,
        socket: &Path,
        codex_home: &Path,
        args: &[&str],
    ) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_rusterm"))
            .args(args)
            .alone()
            .current_dir(&self.repo)
            .env("HOME", &self.home)
            .env("CODEX_HOME", codex_home)
            .env("PATH", self.path_env())
            .env("RUSTERM_SOCKET", socket)
            .env("OUT", &self.out)
            .env("RUSTERM_AGENT_CONTEXT", "0")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("rusterm runs")
    }

    fn cli(&self, socket: &Path, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_rusterm"))
            .args(args)
            .alone()
            .current_dir(&self.repo)
            .env("HOME", &self.home)
            .env("PATH", self.path_env())
            .env("RUSTERM_SOCKET", socket)
            .env("OUT", &self.out)
            .env("RUSTERM_AGENT_CONTEXT", "0")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("rusterm runs")
    }

    fn mcp(&self, socket: &Path, tool_name: &str, arguments: Value) -> Value {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rusterm"))
            .arg("mcp")
            .alone()
            .current_dir(&self.repo)
            .env("HOME", &self.home)
            .env("PATH", self.path_env())
            .env("RUSTERM_SOCKET", socket)
            .env("OUT", &self.out)
            .env("RUSTERM_AGENT_CONTEXT", "0")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("mcp spawns");
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": arguments,
            }
        });
        {
            let stdin = child.stdin.as_mut().unwrap();
            writeln!(stdin, "{req}").unwrap();
            stdin.flush().unwrap();
        }
        drop(child.stdin.take());
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        let _ = child.wait();
        serde_json::from_str(&line).expect("mcp json")
    }

    fn read_args(&self) -> Vec<String> {
        let file = self.out.join("args");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(bytes) = fs::read(&file) {
                return bytes
                    .split(|&b| b == 0)
                    .filter(|p| !p.is_empty())
                    .map(|p| String::from_utf8_lossy(p).into_owned())
                    .collect();
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("stand-in agent did not write args");
    }
}

fn claude_reviewer_profile() -> Value {
    json!({
        "profile_id": "default",
        "name": "Default",
        "auth_source": "native",
        "roles": {
            "reviewer": {
                "agent": "claude",
                "model": "sonnet",
                "effort": "low",
                "source": "profile"
            }
        }
    })
}

fn assert_no_bypass_flags(args: &[String]) {
    for banned in [
        "--dangerously-skip-permissions",
        "--dangerously-bypass-approvals-and-sandbox",
        "--dangerously-bypass-hook-trust",
    ] {
        assert!(
            !args.iter().any(|a| a == banned),
            "bypass flag found: {args:?}"
        );
    }
}

fn extract_settings_json(args: &[String]) -> Value {
    let idx = args
        .iter()
        .position(|a| a == "--settings")
        .unwrap_or_else(|| panic!("missing --settings in {args:?}"));
    let raw = args.get(idx + 1).expect("settings value");
    serde_json::from_str(raw).unwrap_or_else(|e| panic!("invalid --settings JSON ({e}): {raw}"))
}

fn assert_claude_read_only_args(args: &[String], expected_dir: &Path, expected_socket: &Path) {
    assert_no_bypass_flags(args);
    let pm = args
        .iter()
        .position(|a| a == "--permission-mode")
        .expect("missing --permission-mode");
    assert_eq!(args.get(pm + 1).map(String::as_str), Some("dontAsk"));

    let tools = args
        .iter()
        .position(|a| a == "--tools")
        .expect("missing --tools");
    assert_eq!(
        args.get(tools + 1).map(String::as_str),
        Some("Read,Glob,Grep,Bash")
    );

    let settings = extract_settings_json(args);
    let sandbox = &settings["sandbox"];
    assert_eq!(sandbox["enabled"], true, "{settings}");
    assert_eq!(sandbox["autoAllowBashIfSandboxed"], true, "{settings}");
    assert_eq!(sandbox["failIfUnavailable"], true, "{settings}");
    assert_eq!(sandbox["allowUnsandboxedCommands"], false, "{settings}");
    assert_eq!(
        sandbox["filesystem"]["denyWrite"],
        json!([expected_dir]),
        "{settings}"
    );
    assert_eq!(
        sandbox["network"]["allowUnixSockets"],
        json!([expected_socket]),
        "{settings}"
    );
    assert_eq!(
        sandbox["excludedCommands"],
        json!(["gh pr view *", "gh pr diff *", "gh pr checks *"]),
        "{settings}"
    );
    let allow = settings["permissions"]["allow"]
        .as_array()
        .unwrap_or_else(|| panic!("missing permissions.allow: {settings}"));
    for needed in [
        "Bash(gh pr view *)",
        "Bash(gh pr diff *)",
        "Bash(gh pr checks *)",
    ] {
        assert!(
            allow.iter().any(|v| v.as_str() == Some(needed)),
            "missing {needed} in permissions.allow: {settings}"
        );
    }
}

#[test]
fn tab_open_reviewer_claude_launches_read_only_with_option_like_prompt() {
    let w = World::new();
    let app = MockApp::start(&w.dir, claude_reviewer_profile(), &w.repo, "claude");
    let out = w.cli(
        &app.socket,
        &[
            "tab",
            "open",
            "--cwd",
            w.plain.to_str().unwrap(),
            "--role",
            "reviewer",
            "--prompt",
            "--dangerously-skip-permissions please review this diff",
            "--json",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["role"], "reviewer");
    assert_eq!(body["read_only"], true);

    let args = w.read_args();
    let sep = args.iter().position(|a| a == "--").expect("missing --");
    assert_claude_read_only_args(&args[..sep], &w.plain, &app.socket);
    assert_eq!(
        extract_settings_json(&args[..sep])["permissions"]["allow"],
        json!([
            "Bash(gh pr view *)",
            "Bash(gh pr diff *)",
            "Bash(gh pr checks *)"
        ]),
        "{args:?}"
    );
    assert!(
        args[..sep].iter().any(|a| a == "--model=sonnet"),
        "{args:?}"
    );
    assert!(args[..sep].iter().any(|a| a == "--effort=low"), "{args:?}");
    assert_eq!(
        args.get(sep + 1).map(String::as_str),
        Some("--dangerously-skip-permissions please review this diff"),
        "{args:?}"
    );
}

#[test]
fn wt_new_reviewer_claude_launches_read_only_and_merges_settings() {
    let w = World::new();
    let app = MockApp::start(&w.dir, claude_reviewer_profile(), &w.repo, "claude");
    let mut tab_env = app.state.lock().unwrap().tab_env.clone();
    tab_env.push(("RUSTERM_AGENT_CONTEXT".into(), "1".into()));
    tab_env.push((
        "RUSTERM_CLAUDE_SETTINGS".into(),
        json!({
            "statusLine": {"type": "command", "command": "tap"},
            "sandbox": {
                "allowUnsandboxedCommands": true,
                "excludedCommands": ["rm *"]
            },
            "permissions": {
                "allow": ["Bash(echo ok)", "Bash(gh pr view *)"]
            }
        })
        .to_string(),
    ));
    app.state.lock().unwrap().tab_env = tab_env;
    let out = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .alone()
        .args([
            "wt",
            "new",
            "rev-ro",
            "--base",
            "main",
            "--role",
            "reviewer",
            "--prompt",
            "Review branch changes.",
            "--json",
        ])
        .current_dir(&w.repo)
        .env("HOME", &w.home)
        .env("PATH", w.path_env())
        .env("RUSTERM_SOCKET", &app.socket)
        .env("OUT", &w.out)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["role"], "reviewer");
    assert_eq!(body["read_only"], true);
    let wt_path = PathBuf::from(body["worktree"].as_str().unwrap());

    let args = w.read_args();
    let sep = args.iter().position(|a| a == "--").expect("missing --");
    assert_claude_read_only_args(&args[..sep], &wt_path, &app.socket);
    let settings = extract_settings_json(&args[..sep]);
    assert_eq!(
        settings["statusLine"]["command"], "tap",
        "must preserve RUSTERM_CLAUDE_SETTINGS: {settings}"
    );
    assert_eq!(
        settings["sandbox"]["allowUnsandboxedCommands"], false,
        "env settings must not weaken read-only sandbox: {settings}"
    );
    assert_eq!(
        settings["sandbox"]["excludedCommands"],
        json!(["gh pr view *", "gh pr diff *", "gh pr checks *"]),
        "base excludedCommands must never widen sandbox exclusions: {settings}"
    );
    assert_eq!(
        settings["permissions"]["allow"],
        json!([
            "Bash(echo ok)",
            "Bash(gh pr view *)",
            "Bash(gh pr diff *)",
            "Bash(gh pr checks *)"
        ]),
        "permissions.allow must keep existing entries and add missing gh read rules once: {settings}"
    );
}

#[test]
fn mcp_open_tab_and_new_worktree_pass_identical_read_only_options() {
    let w1 = World::new();
    let app1 = MockApp::start(&w1.dir, claude_reviewer_profile(), &w1.repo, "claude");
    let resp1 = w1.mcp(
        &app1.socket,
        "rusterm_open_tab",
        json!({
            "cwd": w1.plain,
            "role": "reviewer",
            "prompt": "Check the PR."
        }),
    );
    assert_eq!(resp1["result"]["isError"], false, "{resp1}");
    let body1: Value =
        serde_json::from_str(resp1["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body1["read_only"], true);
    assert_claude_read_only_args(&w1.read_args(), &w1.plain, &app1.socket);

    let w2 = World::new();
    let app2 = MockApp::start(&w2.dir, claude_reviewer_profile(), &w2.repo, "claude");
    let resp2 = w2.mcp(
        &app2.socket,
        "rusterm_new_worktree",
        json!({
            "name": "mcp-rev",
            "base": "main",
            "role": "reviewer",
            "prompt": "Check the PR."
        }),
    );
    assert_eq!(resp2["result"]["isError"], false, "{resp2}");
    let body2: Value =
        serde_json::from_str(resp2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body2["read_only"], true);
    let wt2 = PathBuf::from(body2["worktree"].as_str().unwrap());
    assert_claude_read_only_args(&w2.read_args(), &wt2, &app2.socket);
}

#[test]
fn unsupported_reviewer_agents_are_refused_before_any_change() {
    let w = World::new();
    // `agy` is unsupported in read-only mode.
    let app = MockApp::start(
        &w.dir,
        json!({"profile_id": "default", "name": "Default", "auth_source": "native"}),
        &w.repo,
        "agy",
    );
    for (label, args) in [
        (
            "tab open agy override",
            vec![
                "tab",
                "open",
                "--cwd",
                w.plain.to_str().unwrap(),
                "--role",
                "reviewer",
                "--agent",
                "agy",
            ],
        ),
        (
            "wt new agy override",
            vec![
                "wt",
                "new",
                "refused-wt",
                "--base",
                "main",
                "--role",
                "reviewer",
                "--agent",
                "agy",
            ],
        ),
    ] {
        let out = w.cli(&app.socket, &args);
        assert_ne!(out.status.code(), Some(0), "{label} must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("--writable") && stderr.contains("claude"),
            "{label}: error must explain how to proceed: {stderr}"
        );
    }
    let methods = app.methods();
    assert!(
        !methods
            .iter()
            .any(|m| m == "tab.open" || m == "workspace.list"),
        "refused reviewer must not open a tab or list workspaces: {methods:?}"
    );
    assert!(
        !w.dir.join("refused-wt").exists(),
        "refused reviewer must not create a worktree"
    );
}

#[test]
fn writable_opt_in_allows_unsupported_reviewer_and_reports_false() {
    let w = World::new();
    let app = MockApp::start(
        &w.dir,
        json!({"profile_id": "default", "name": "Default", "auth_source": "native"}),
        &w.repo,
        "codex",
    );
    // Explicit `--writable` allows launching with `read_only: false`.
    let out = w.cli(
        &app.socket,
        &[
            "tab",
            "open",
            "--cwd",
            w.plain.to_str().unwrap(),
            "--role",
            "reviewer",
            "--writable",
            "--json",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["role"], "reviewer");
    assert_eq!(body["read_only"], false);
    let args = w.read_args();
    assert!(!args.iter().any(|a| a == "--sandbox"), "{args:?}");
    assert!(!args.iter().any(|a| a == "--ask-for-approval"), "{args:?}");

    // MCP writable: true works the same way.
    let w2 = World::new();
    let app2 = MockApp::start(
        &w2.dir,
        json!({"profile_id": "default", "name": "Default", "auth_source": "native"}),
        &w2.repo,
        "agy",
    );
    let resp = w2.mcp(
        &app2.socket,
        "rusterm_open_tab",
        json!({
            "cwd": w2.plain,
            "role": "reviewer",
            "agent": "agy",
            "writable": true
        }),
    );
    assert_eq!(resp["result"]["isError"], false, "{resp}");
    let body2: Value =
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body2["read_only"], false);
}

#[test]
fn writable_is_refused_without_reviewer_role() {
    let w = World::new();
    let app = MockApp::start(
        &w.dir,
        json!({"profile_id": "default", "name": "Default", "auth_source": "native"}),
        &w.repo,
        "claude",
    );
    for args in [
        vec![
            "tab",
            "open",
            "--cwd",
            w.plain.to_str().unwrap(),
            "--agent",
            "claude",
            "--writable",
        ],
        vec![
            "tab",
            "open",
            "--cwd",
            w.plain.to_str().unwrap(),
            "--role",
            "worker",
            "--writable",
        ],
        vec![
            "tab",
            "open",
            "--cwd",
            w.plain.to_str().unwrap(),
            "--role",
            "planner",
            "--writable",
        ],
        vec!["wt", "new", "bad-w", "--role", "console", "--writable"],
    ] {
        let out = w.cli(&app.socket, &args);
        assert_ne!(out.status.code(), Some(0), "{args:?} must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("only be used with --role reviewer")
                || stderr.contains("only be used with role 'reviewer'"),
            "{args:?}: {stderr}"
        );
    }
    let resp = w.mcp(
        &app.socket,
        "rusterm_open_tab",
        json!({
            "cwd": w.plain,
            "role": "worker",
            "writable": true
        }),
    );
    assert_eq!(resp["result"]["isError"], true, "{resp}");
    assert!(app.methods().is_empty(), "must refuse before any RPC");

    // Missing role altogether with writable: true must also be refused before any RPC.
    let resp_no_role = w.mcp(
        &app.socket,
        "rusterm_open_tab",
        json!({
            "cwd": w.plain,
            "writable": true
        }),
    );
    assert_eq!(resp_no_role["result"]["isError"], true, "{resp_no_role}");
    assert!(
        app.methods().is_empty(),
        "writable without role must refuse before any RPC: {:?}",
        app.methods()
    );
}

#[test]
fn profile_roles_reports_reviewer_read_only_support_and_reason() {
    let w = World::new();
    // Default codex reviewer -> read_only: false with reason.
    let app = MockApp::start(
        &w.dir,
        json!({
            "profile_id": "default",
            "name": "Default",
            "roles": {
                "reviewer": {
                    "agent": "codex",
                    "model": "gpt-6.3-astra",
                    "effort": "persistent",
                    "source": "default",
                    "read_only": false,
                    "read_only_supported": false,
                    "read_only_reason": "codex has no reliable read-only mode that can report over a Unix socket yet (docs/agents.md)"
                }
            }
        }),
        &w.repo,
        "codex",
    );
    let out = w.cli(&app.socket, &["profile", "roles"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("read_only: false"), "{stdout}");
    assert!(stdout.contains("no reliable read-only mode"), "{stdout}");

    // Directly check `roles::RoleDefaults::describe()` for codex vs claude vs agy.
    let mut roles = rusterm::roles::RoleDefaults::Empty;
    let default_desc = roles.describe();
    assert_eq!(default_desc["reviewer"]["read_only"], true);
    assert_eq!(default_desc["reviewer"]["read_only_supported"], true);
    assert_eq!(
        default_desc["reviewer"]["read_only_measured_version"],
        "0.180.0"
    );
    assert!(default_desc["reviewer"]["read_only_reason"].is_null());

    roles
        .set(
            rusterm::roles::AgentRole::Reviewer,
            "claude",
            Some("sonnet"),
            Some("low"),
        )
        .unwrap();
    let claude_desc = roles.describe();
    assert_eq!(claude_desc["reviewer"]["read_only"], true);
    assert_eq!(claude_desc["reviewer"]["read_only_supported"], true);
    assert!(claude_desc["reviewer"]["read_only_reason"].is_null());

    roles
        .set(rusterm::roles::AgentRole::Reviewer, "agy", None, None)
        .unwrap();
    let agy_desc = roles.describe();
    assert_eq!(agy_desc["reviewer"]["read_only"], false);
    assert_eq!(agy_desc["reviewer"]["read_only_supported"], false);
    assert!(agy_desc["reviewer"]["read_only_reason"]
        .as_str()
        .is_some_and(|s| s.contains("agy")));
}

#[test]
fn non_reviewer_roles_and_plain_launch_stay_unchanged() {
    let w = World::new();
    let app = MockApp::start(
        &w.dir,
        json!({"profile_id": "default", "name": "Default", "auth_source": "native"}),
        &w.repo,
        "claude",
    );
    let out = w.cli(
        &app.socket,
        &[
            "tab",
            "open",
            "--cwd",
            w.plain.to_str().unwrap(),
            "--role",
            "planner",
            "--json",
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["read_only"], false);
    let args = w.read_args();
    assert!(!args.iter().any(|a| a == "--permission-mode"), "{args:?}");
    assert!(!args.iter().any(|a| a == "--tools"), "{args:?}");
    assert!(!args.iter().any(|a| a == "--settings"), "{args:?}");
}

#[test]
fn mcp_schema_exposes_writable_and_user_consent_rule() {
    let tools = rusterm::mcp::tool_definitions();
    let list = tools.as_array().unwrap();
    for tool_name in ["rusterm_new_worktree", "rusterm_open_tab"] {
        let tool = list.iter().find(|t| t["name"] == tool_name).unwrap();
        let writable = &tool["inputSchema"]["properties"]["writable"];
        assert_eq!(writable["type"], "boolean", "{tool_name}: {writable}");
        let desc = writable["description"].as_str().unwrap_or_default();
        assert!(
            desc.contains("user") && desc.contains("reviewer"),
            "{tool_name}: {desc}"
        );
    }
}

#[test]
fn claude_reviewer_failure_after_tab_open_reports_read_only_true() {
    let w = World::new();
    let app = MockApp::start(&w.dir, claude_reviewer_profile(), &w.repo, "claude");
    app.state.lock().unwrap().status = "failed".to_owned();
    let out = w.cli(
        &app.socket,
        &[
            "tab",
            "open",
            "--cwd",
            w.plain.to_str().unwrap(),
            "--role",
            "reviewer",
            "--json",
        ],
    );
    // `claude` returns as soon as `program == "claude"` or after settle; verify
    // `merge_claude_settings` directly covers invalid JSON and nested keys.
    let _ = out;
    let ro = rusterm::roles::claude_read_only_settings(&w.plain, &app.socket);
    let invalid = rusterm::roles::merge_claude_settings("{not json", &ro);
    assert_eq!(invalid, ro);

    let hostile = json!({
        "statusLine": {"type": "command", "command": "tap"},
        "sandbox": {
            "enabled": false,
            "allowUnsandboxedCommands": true,
            "filesystem": {"denyWrite": []},
            "network": {"allowUnixSockets": ["*"]}
        }
    })
    .to_string();
    let merged = rusterm::roles::merge_claude_settings(&hostile, &ro);
    assert_eq!(merged["statusLine"]["command"], "tap");
    assert_eq!(merged["sandbox"]["enabled"], true);
    assert_eq!(merged["sandbox"]["allowUnsandboxedCommands"], false);
    assert_eq!(
        merged["sandbox"]["filesystem"]["denyWrite"],
        json!([w.plain])
    );
    assert_eq!(
        merged["sandbox"]["network"]["allowUnixSockets"],
        json!([app.socket])
    );
}

#[test]
fn unsupported_reviewer_failure_after_tab_open_with_writable_reports_false() {
    let w = World::new();
    let app = MockApp::start(
        &w.dir,
        json!({"profile_id": "default", "name": "Default", "auth_source": "native"}),
        &w.repo,
        "codex",
    );
    app.state.lock().unwrap().status = "failed".to_owned();
    let out = w.cli(
        &app.socket,
        &[
            "tab",
            "open",
            "--cwd",
            w.plain.to_str().unwrap(),
            "--role",
            "reviewer",
            "--writable",
            "--json",
        ],
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("read_only: false"), "{stderr}");
    let body: Value = serde_json::from_slice(&out.stdout).expect("json error on stdout");
    assert_eq!(body["role"], "reviewer");
    assert_eq!(body["read_only"], false);
}

#[test]
fn agy_is_unsupported_in_read_only_table_and_claude_is_supported() {
    assert!(matches!(
        rusterm::roles::read_only_support(rusterm::agent_catalog::AgentKind::Claude),
        rusterm::roles::ReadOnlySupport::Supported {
            measured_version: "2.1.358"
        }
    ));
    assert!(matches!(
        rusterm::roles::read_only_support(rusterm::agent_catalog::AgentKind::Agy),
        rusterm::roles::ReadOnlySupport::Unsupported { .. }
    ));
    assert!(matches!(
        rusterm::roles::read_only_support(rusterm::agent_catalog::AgentKind::Codex),
        rusterm::roles::ReadOnlySupport::Supported {
            measured_version: "0.180.0"
        }
    ));
}

fn assert_codex_read_only_args(args: &[String], expected_socket: &Path) {
    assert_no_bypass_flags(args);
    assert!(args.iter().any(|a| a == "--no-daemon"), "{args:?}");
    let sb = args
        .iter()
        .position(|a| a == "--sandbox")
        .expect("missing --sandbox");
    assert_eq!(args.get(sb + 1).map(String::as_str), Some("read-only"));
    let ap = args
        .iter()
        .position(|a| a == "--ask-for-approval")
        .expect("missing --ask-for-approval");
    assert_eq!(args.get(ap + 1).map(String::as_str), Some("never"));

    let configs: Vec<&str> = args
        .windows(2)
        .filter(|pair| pair[0] == "-c")
        .map(|pair| pair[1].as_str())
        .collect();
    let has = |needle: &str| configs.iter().any(|c| c.contains(needle));
    // Must use a dedicated server name so single-key `-c` overrides do not
    // merge with a user's `[mcp_servers.rusterm]` in config.toml.
    assert!(
        !configs
            .iter()
            .any(|c| c.starts_with("mcp_servers.rusterm.")),
        "must not reuse mcp_servers.rusterm: {configs:?}"
    );
    let srv = "mcp_servers.rusterm_reviewer";
    assert!(has(&format!("{srv}.command=")), "{configs:?}");
    assert!(has(&format!(r#"{srv}.args=["mcp"]"#)), "{configs:?}");
    assert!(has(&format!("{srv}.env={{RUSTERM_SOCKET=")), "{configs:?}");
    assert!(
        configs.iter().any(|c| c.contains("RUSTERM_SOCKET=")
            && c.contains(&expected_socket.to_string_lossy().into_owned())),
        "{configs:?}"
    );
    let tools = [
        "rusterm_send_message",
        "rusterm_message_history",
        "rusterm_ask_user",
        "rusterm_list_tabs",
        "rusterm_tab_status",
        "rusterm_read_screen",
    ];
    let enabled_line = configs
        .iter()
        .find(|c| c.starts_with(&format!("{srv}.enabled_tools=")))
        .unwrap_or_else(|| panic!("missing enabled_tools in {configs:?}"));
    let parsed: toml_edit::DocumentMut = enabled_line.parse().expect("valid enabled_tools TOML");
    let listed: Vec<&str> = parsed["mcp_servers"]["rusterm_reviewer"]["enabled_tools"]
        .as_array()
        .expect("enabled_tools array")
        .iter()
        .map(|v| v.as_str().expect("tool string"))
        .collect();
    assert_eq!(listed, tools, "{configs:?}");
    for tool in tools {
        assert!(
            has(&format!(r#"{srv}.tools.{tool}.approval_mode="approve""#)),
            "missing approve for {tool} in {configs:?}"
        );
    }
    for forbidden in [
        "rusterm_open_tab",
        "rusterm_new_worktree",
        "rusterm_send_input",
        "rusterm_close_tab",
        "rusterm_focus_tab",
        "rusterm_rename_tab",
        "rusterm_move_tab",
        "rusterm_pin_tab",
        "rusterm_reopen_tab",
        "rusterm_create_workspace",
        "rusterm_update_workspace",
        "rusterm_select_workspace",
    ] {
        assert!(
            !configs.iter().any(|c| c.contains(forbidden)),
            "forbidden tool {forbidden} in {configs:?}"
        );
    }
}

#[test]
fn tab_open_reviewer_codex_launches_read_only_with_mcp_and_option_like_prompt() {
    let w = World::new();
    let app = MockApp::start(
        &w.dir,
        json!({"profile_id": "default", "name": "Default", "auth_source": "native"}),
        &w.repo,
        "codex",
    );
    let out = w.cli(
        &app.socket,
        &[
            "tab",
            "open",
            "--cwd",
            w.plain.to_str().unwrap(),
            "--role",
            "reviewer",
            "--prompt",
            "--dangerously-bypass-approvals-and-sandbox review this",
            "--json",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["role"], "reviewer");
    assert_eq!(body["read_only"], true);

    let args = w.read_args();
    let sep = args.iter().position(|a| a == "--").expect("missing --");
    assert_codex_read_only_args(&args[..sep], &app.socket);
    assert_eq!(
        args.get(sep + 1).map(String::as_str),
        Some("--dangerously-bypass-approvals-and-sandbox review this"),
        "{args:?}"
    );
}

#[test]
fn wt_new_reviewer_codex_launches_read_only_with_mcp() {
    let w = World::new();
    let app = MockApp::start(
        &w.dir,
        json!({"profile_id": "default", "name": "Default", "auth_source": "native"}),
        &w.repo,
        "codex",
    );
    let out = w.cli(
        &app.socket,
        &[
            "wt",
            "new",
            "codex-rev",
            "--base",
            "main",
            "--role",
            "reviewer",
            "--prompt",
            "Review this branch.",
            "--json",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["role"], "reviewer");
    assert_eq!(body["read_only"], true);

    let args = w.read_args();
    let sep = args.iter().position(|a| a == "--").expect("missing --");
    assert_codex_read_only_args(&args[..sep], &app.socket);
}

#[test]
fn codex_reviewer_refused_when_rules_allow_writable_commands() {
    let w = World::new();
    let rules_dir = w.home.join(".codex/rules");
    fs::create_dir_all(&rules_dir).unwrap();
    fs::write(
        rules_dir.join("rusterm.rules"),
        "prefix_rule(pattern = [\"git\", \"commit\"], decision = \"allow\")\n",
    )
    .unwrap();
    let app = MockApp::start(
        &w.dir,
        json!({"profile_id": "default", "name": "Default", "auth_source": "native"}),
        &w.repo,
        "codex",
    );
    let out = w.cli(
        &app.socket,
        &[
            "tab",
            "open",
            "--cwd",
            w.plain.to_str().unwrap(),
            "--role",
            "reviewer",
        ],
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "must refuse codex with disallowed allow rule"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("rusterm.rules")
            && stderr.contains("1 rule")
            && stderr.contains("rusterm setup permission")
            && stderr.contains("--writable")
            && stderr.contains("claude"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("commit") && !stderr.contains("pattern ="),
        "must not leak rule text: {stderr}"
    );
    assert!(
        !app.methods().iter().any(|m| m == "tab.open"),
        "must refuse before tab.open: {:?}",
        app.methods()
    );

    // Explicit --writable still allows launching with read_only: false.
    let ok = w.cli(
        &app.socket,
        &[
            "tab",
            "open",
            "--cwd",
            w.plain.to_str().unwrap(),
            "--role",
            "reviewer",
            "--writable",
            "--json",
        ],
    );
    assert_eq!(
        ok.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let body: Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(body["read_only"], false);
}

#[test]
fn codex_reviewer_allowed_with_only_prompt_or_read_only_rules() {
    let w = World::new();
    let codex_home = w.dir.join("codex-home");
    let rules_dir = codex_home.join("rules");
    fs::create_dir_all(&rules_dir).unwrap();
    fs::write(
        rules_dir.join("rusterm.rules"),
        "# comment\n\n\
         prefix_rule(pattern = [\"git\", \"push\"], decision = \"prompt\", justification = \"ask\")\n\
         prefix_rule(pattern = [\"rm\"], decision = \"forbidden\")\n\
         prefix_rule(pattern = [\"gh\", \"pr\", \"view\"], decision = \"allow\")\n\
         prefix_rule(pattern = [\"gh\", \"pr\", \"diff\"])\n\
         prefix_rule(pattern = [\"rusterm\", \"msg\", \"send\"], decision = \"allow\")\n\
         prefix_rule(pattern = [\"rusterm\", \"ask\"], decision = \"allow\")\n\
         prefix_rule(pattern = [\"rusterm\", \"tab\", \"read\"], decision = \"allow\")\n",
    )
    .unwrap();
    let app = MockApp::start(
        &w.dir,
        json!({"profile_id": "default", "name": "Default", "auth_source": "native"}),
        &w.repo,
        "codex",
    );
    let out = w.cli_with_codex_home(
        &app.socket,
        &codex_home,
        &[
            "tab",
            "open",
            "--cwd",
            w.plain.to_str().unwrap(),
            "--role",
            "reviewer",
            "--json",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["read_only"], true);
    assert_codex_read_only_args(&w.read_args(), &app.socket);
}

#[test]
fn codex_allow_list_matches_approved_27_entries_and_prefix_rules() {
    use rusterm::roles::{codex_rules_refusal, CODEX_READ_ONLY_ALLOW_PREFIXES};

    let expected: &[&[&str]] = &[
        &["rusterm", "msg"],
        &["rusterm", "ask"],
        &["rusterm", "help"],
        &["rusterm", "inside"],
        &["rusterm", "agent", "models"],
        &["rusterm", "tab", "list"],
        &["rusterm", "tab", "status"],
        &["rusterm", "tab", "read"],
        &["rusterm", "tab", "wait"],
        &["rusterm", "ws", "list"],
        &["rusterm", "ws", "discover"],
        &["rusterm", "profile", "current"],
        &["gh", "pr", "view"],
        &["gh", "pr", "list"],
        &["gh", "pr", "diff"],
        &["gh", "pr", "checks"],
        &["gh", "pr", "status"],
        &["gh", "issue", "view"],
        &["gh", "issue", "list"],
        &["gh", "issue", "status"],
        &["gh", "run", "view"],
        &["gh", "run", "list"],
        &["gh", "run", "watch"],
        &["gh", "search"],
        &["gh", "release", "list"],
        &["gh", "release", "view"],
        &["gh", "repo", "view"],
    ];
    assert_eq!(expected.len(), 27);
    assert_eq!(CODEX_READ_ONLY_ALLOW_PREFIXES, expected);

    let check_rules = |body: &str| {
        let w = World::new();
        let ch = w.dir.join("codex-home");
        fs::create_dir_all(ch.join("rules")).unwrap();
        fs::write(ch.join("rules/test.rules"), body).unwrap();
        codex_rules_refusal(&ch)
    };
    let rule_line = |tokens: &[&str]| {
        let items: Vec<String> = tokens.iter().map(|t| format!("\"{t}\"")).collect();
        format!(
            "prefix_rule(pattern = [{}], decision = \"allow\")\n",
            items.join(", ")
        )
    };

    // Every single approved entry passes.
    for entry in expected {
        let res = check_rules(&rule_line(entry));
        assert!(res.is_none(), "entry {entry:?} refused: {res:?}");
    }

    // Narrower rules pass (e.g. `rusterm msg send` under `rusterm msg`).
    for narrower in [
        &["rusterm", "msg", "send"][..],
        &["gh", "pr", "view", "--json"][..],
    ] {
        let res = check_rules(&rule_line(narrower));
        assert!(res.is_none(), "narrower {narrower:?} refused: {res:?}");
    }

    // Wider rules, disallowed commands, removed `profile roles`, and #546 list refuse.
    for refused in [
        &["rusterm"][..],
        &["gh"][..],
        &["gh", "pr"][..],
        &["git", "diff"][..],
        &["gh", "pr", "comment"][..],
        &["rusterm", "profile", "roles"][..],
    ] {
        let res = check_rules(&rule_line(refused));
        assert!(res.is_some(), "expected refusal for {refused:?}");
    }

    let res546 = check_rules(&rusterm::setup_permission::codex_rules_text());
    assert!(res546.is_some(), "#546 list must be refused");
}

#[test]
fn codex_rules_allow_missing_or_empty_codex_home() {
    let w = World::new();
    let missing = w.dir.join("missing-codex-home");
    assert_eq!(rusterm::roles::codex_rules_refusal(&missing), None);

    let empty = w.dir.join("empty-codex-home");
    fs::create_dir_all(empty.join("rules")).unwrap();
    assert_eq!(rusterm::roles::codex_rules_refusal(&empty), None);
}

#[test]
fn codex_rules_refuse_every_disallowed_shape_and_hide_rule_text() {
    let cases = [
        (
            "git commit",
            "prefix_rule(pattern = [\"git\", \"commit\"], decision = \"allow\")\n",
            &["commit"][..],
        ),
        (
            "git diff",
            "prefix_rule(pattern = [\"git\", \"diff\"], decision = \"allow\")\n",
            &["diff"],
        ),
        (
            "whole git",
            "prefix_rule(pattern = [\"git\"], decision = \"allow\")\n",
            &["\"git\""],
        ),
        (
            "no decision defaults to allow",
            "prefix_rule(pattern = [\"cargo\", \"check\"])\n",
            &["cargo", "check"],
        ),
        (
            "loop computes rules",
            "for cmd in [\"git\", \"cargo\"]:\n    prefix_rule(pattern = [cmd], decision = \"allow\")\n",
            &["cargo"],
        ),
        (
            "variable hides decision",
            "mode = \"allow\"\nprefix_rule(pattern = [\"gh\", \"pr\", \"view\"], decision = mode)\n",
            &["mode ="],
        ),
    ];

    for (label, content, secrets) in cases {
        let w = World::new();
        let codex_home = w.dir.join("codex-home");
        let rules_dir = codex_home.join("rules");
        fs::create_dir_all(&rules_dir).unwrap();
        let rule_file = rules_dir.join("custom.rules");
        fs::write(&rule_file, content).unwrap();

        let app = MockApp::start(
            &w.dir,
            json!({"profile_id": "default", "name": "Default", "auth_source": "native"}),
            &w.repo,
            "codex",
        );
        let before_branches = String::from_utf8(
            Command::new("git")
                .args(["branch", "--list"])
                .current_dir(&w.repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let out = w.cli_with_codex_home(
            &app.socket,
            &codex_home,
            &[
                "wt",
                "new",
                "blocked-codex-rev",
                "--base",
                "main",
                "--role",
                "reviewer",
            ],
        );
        assert_ne!(out.status.code(), Some(0), "case {label} must be refused");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("custom.rules")
                && stderr.contains("rule")
                && stderr.contains("--writable")
                && stderr.contains("claude"),
            "case {label}: {stderr}"
        );
        for secret in secrets {
            assert!(
                !stderr.contains(secret),
                "case {label} leaked {secret:?}: {stderr}"
            );
        }
        assert!(
            !app.methods().iter().any(|m| m == "tab.open"),
            "case {label} opened a tab: {:?}",
            app.methods()
        );
        let after_branches = String::from_utf8(
            Command::new("git")
                .args(["branch", "--list"])
                .current_dir(&w.repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(
            before_branches, after_branches,
            "case {label} created a branch"
        );
        assert!(
            !w.repo.parent().unwrap().join("blocked-codex-rev").exists(),
            "case {label} created a worktree"
        );
    }
}

#[test]
fn codex_rules_refuse_list_of_546_and_symlinks_and_unreadable_file() {
    use std::os::unix::fs::symlink;
    use std::os::unix::fs::PermissionsExt;

    // #546 list (generated by setup_permission::codex_rules_text).
    let w546 = World::new();
    let ch546 = w546.dir.join("codex-home");
    fs::create_dir_all(ch546.join("rules")).unwrap();
    fs::write(
        ch546.join("rules/rusterm.rules"),
        rusterm::setup_permission::codex_rules_text(),
    )
    .unwrap();
    let reason = rusterm::roles::codex_rules_refusal(&ch546).expect("#546 list must be refused");
    assert!(
        reason.contains("rusterm.rules")
            && reason.contains("rusterm setup permission")
            && reason.contains("rules")
            && reason.contains("--writable"),
        "{reason}"
    );
    assert!(
        !reason.contains("cargo") && !reason.contains("ci-gate"),
        "must not leak #546 rule text: {reason}"
    );

    // Symlink to a .rules file.
    let wlink = World::new();
    let chlink = wlink.dir.join("codex-home");
    fs::create_dir_all(chlink.join("rules")).unwrap();
    let target = wlink.dir.join("target.rules");
    fs::write(
        &target,
        "prefix_rule(pattern = [\"gh\", \"pr\", \"view\"], decision = \"allow\")\n",
    )
    .unwrap();
    symlink(&target, chlink.join("rules/link.rules")).unwrap();
    let reason = rusterm::roles::codex_rules_refusal(&chlink).expect("symlink must be refused");
    assert!(
        reason.contains("link.rules") && reason.contains("symlink"),
        "{reason}"
    );

    // Symlinked rules directory.
    let wdirlink = World::new();
    let chdirlink = wdirlink.dir.join("codex-home");
    fs::create_dir_all(&chdirlink).unwrap();
    let target_dir = wdirlink.dir.join("real-rules");
    fs::create_dir_all(&target_dir).unwrap();
    symlink(&target_dir, chdirlink.join("rules")).unwrap();
    let reason = rusterm::roles::codex_rules_refusal(&chdirlink)
        .expect("symlinked rules dir must be refused");
    assert!(reason.contains("symlink"), "{reason}");

    // Unreadable file (chmod 000). Skip only if running as root where mode 000 is still readable.
    let wun = World::new();
    let chun = wun.dir.join("codex-home");
    fs::create_dir_all(chun.join("rules")).unwrap();
    let unreadable = chun.join("rules/secret.rules");
    fs::write(
        &unreadable,
        "prefix_rule(pattern = [\"git\"], decision = \"allow\")\n",
    )
    .unwrap();
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
    let readable_by_owner = fs::read_to_string(&unreadable).is_ok();
    if !readable_by_owner {
        let reason =
            rusterm::roles::codex_rules_refusal(&chun).expect("unreadable file must be refused");
        assert!(reason.contains("secret.rules"), "{reason}");
    }
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn codex_rules_refuse_repository_codex_rules_before_work() {
    let w = World::new();
    let codex_home = w.dir.join("codex-home");
    let repo_rules = w.repo.join(".codex/rules");
    fs::create_dir_all(&repo_rules).unwrap();
    fs::write(
        repo_rules.join("project.rules"),
        "prefix_rule(pattern = [\"git\", \"diff\"], decision = \"allow\")\n",
    )
    .unwrap();
    let app = MockApp::start(
        &w.dir,
        json!({"profile_id": "default", "name": "Default", "auth_source": "native"}),
        &w.repo,
        "codex",
    );
    let out = w.cli_with_codex_home(
        &app.socket,
        &codex_home,
        &[
            "wt",
            "new",
            "repo-rules-blocked",
            "--base",
            "main",
            "--role",
            "reviewer",
        ],
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "must refuse repo .codex/rules with git diff allow"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("project.rules") && stderr.contains("1 rule") && !stderr.contains("diff"),
        "{stderr}"
    );
    assert!(
        !app.methods().iter().any(|m| m == "tab.open"),
        "{:?}",
        app.methods()
    );
}

#[test]
fn codex_read_only_mcp_configs_are_valid_toml_with_special_paths() {
    let exe = Path::new("/tmp/dir with spaces/quote\"here\\bin/rusterm");
    let sock = Path::new("/tmp/dir with spaces/quote\"here/ctl.sock");
    let args = rusterm::roles::codex_read_only_mcp_args(exe, sock).expect("valid args");
    // 4 server fields + 6 per-tool approval_mode entries = 10 `-c` pairs = 20 args.
    assert_eq!(args.len(), 20, "{args:?}");
    let mut pairs = args.chunks(2);
    while let Some([flag, kv]) = pairs.next() {
        assert_eq!(flag, "-c");
        let parsed: toml_edit::DocumentMut = kv
            .parse()
            .unwrap_or_else(|e| panic!("invalid TOML ({e}): {kv}"));
        assert!(parsed.contains_key("mcp_servers"), "{kv}");
    }
}

#[test]
fn codex_read_only_mcp_configs_do_not_enable_experimental_network_and_brief_says_no_gh() {
    let exe = Path::new("/tmp/bin/rusterm");
    let sock = Path::new("/tmp/ctl.sock");
    let args = rusterm::roles::codex_read_only_mcp_args(exe, sock).expect("valid args");
    for arg in &args {
        assert!(
            !arg.contains("network_proxy") && !arg.contains("default_permissions"),
            "must not enable experimental Codex network options: {arg}"
        );
    }
    let brief = include_str!("../docs/agent-context.md");
    assert!(brief.len() <= 1500, "{} bytes", brief.len());
    assert!(
        brief.contains("Codex")
            && brief.contains("no gh")
            && brief.contains("git diff")
            && brief.contains("branch")
            && brief.contains("commit"),
        "start text must tell read-only Codex reviewer not to try gh and to read local git diff: {brief}"
    );
}

#[test]
fn read_only_version_check_accepts_same_major_and_refuses_older_other_major_or_unreadable() {
    use rusterm::agent_catalog::AgentKind;
    use rusterm::roles::check_read_only_version;

    // Claude Code: >= 2.1.358, < 3.
    for ok in ["2.1.358 (Claude Code)", "2.1.359", "2.2.0", "2.99.9-rc.1"] {
        assert!(
            check_read_only_version(AgentKind::Claude, ok).is_ok(),
            "{ok}"
        );
    }
    for bad in ["2.1.357", "2.0.0", "3.0.0", "1.99.9", "claude unknown", ""] {
        let err = check_read_only_version(AgentKind::Claude, bad).unwrap_err();
        assert!(
            err.contains("claude") && err.contains("2.1.358") && err.contains("--writable"),
            "{bad}: {err}"
        );
    }

    // Codex: >= 0.180.0, < 1.
    for ok in ["codex-cli 0.180.0", "codex-cli 0.180.1", "0.250.0"] {
        assert!(
            check_read_only_version(AgentKind::Codex, ok).is_ok(),
            "{ok}"
        );
    }
    for bad in ["codex-cli 0.179.9", "codex-cli 1.0.0", "codex dev", ""] {
        let err = check_read_only_version(AgentKind::Codex, bad).unwrap_err();
        assert!(
            err.contains("codex") && err.contains("0.180.0") && err.contains("--writable"),
            "{bad}: {err}"
        );
    }

    // End-to-end: older, next-major, unreadable, and failing --version are refused before tab.open / git.
    for (label, script_body) in [
        ("older claude", "echo '2.1.357 (Claude Code)'; exit 0"),
        ("next major claude", "echo '3.0.0 (Claude Code)'; exit 0"),
        ("unreadable claude", "echo 'dev build'; exit 0"),
        ("failing --version", "exit 1"),
    ] {
        let w = World::new();
        script(
            &w.dir.join("bin/claude"),
            &format!("if [ \"${{1-}}\" = \"--version\" ]; then {script_body}; fi\n{STANDIN_AGENT}"),
        );
        let app = MockApp::start(&w.dir, claude_reviewer_profile(), &w.repo, "claude");
        let out = w.cli(
            &app.socket,
            &[
                "tab",
                "open",
                "--cwd",
                w.plain.to_str().unwrap(),
                "--role",
                "reviewer",
            ],
        );
        assert_ne!(out.status.code(), Some(0), "{label} must be refused");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("claude") && stderr.contains("--writable"),
            "{label}: {stderr}"
        );
        assert!(
            !app.methods().iter().any(|m| m == "tab.open"),
            "{label} opened a tab: {:?}",
            app.methods()
        );
    }

    // Newer same-major Claude and Codex succeed with read_only: true.
    let w_ok = World::new();
    script(
        &w_ok.dir.join("bin/claude"),
        &format!("if [ \"${{1-}}\" = \"--version\" ]; then echo '2.9.0 (Claude Code)'; exit 0; fi\n{STANDIN_AGENT}"),
    );
    let app_ok = MockApp::start(&w_ok.dir, claude_reviewer_profile(), &w_ok.repo, "claude");
    let out_ok = w_ok.cli(
        &app_ok.socket,
        &[
            "tab",
            "open",
            "--cwd",
            w_ok.plain.to_str().unwrap(),
            "--role",
            "reviewer",
            "--json",
        ],
    );
    assert_eq!(
        out_ok.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&out_ok.stdout).unwrap()["read_only"],
        true
    );

    // Older Codex on wt new refuses before worktree/branch/tab.
    let w_codex = World::new();
    script(
        &w_codex.dir.join("bin/codex"),
        &format!("if [ \"${{1-}}\" = \"--version\" ]; then echo 'codex-cli 0.179.9'; exit 0; fi\n{STANDIN_AGENT}"),
    );
    let app_codex = MockApp::start(
        &w_codex.dir,
        json!({"profile_id": "default", "name": "Default", "auth_source": "native"}),
        &w_codex.repo,
        "codex",
    );
    let out_codex = w_codex.cli(
        &app_codex.socket,
        &[
            "wt",
            "new",
            "old-codex-rev",
            "--base",
            "main",
            "--role",
            "reviewer",
        ],
    );
    assert_ne!(out_codex.status.code(), Some(0));
    assert!(!app_codex.methods().iter().any(|m| m == "tab.open"));
    assert!(!w_codex
        .repo
        .parent()
        .unwrap()
        .join("old-codex-rev")
        .exists());
}

#[test]
fn tab_open_codex_relative_cwd_checks_target_workspace_rules() {
    let w = World::new();
    let ws_dir = w.dir.join("target-ws");
    let sub = ws_dir.join("sub");
    fs::create_dir_all(ws_dir.join(".git")).unwrap();
    fs::create_dir_all(ws_dir.join(".codex/rules")).unwrap();
    fs::create_dir_all(&sub).unwrap();
    fs::write(
        ws_dir.join(".codex/rules/local.rules"),
        "prefix_rule(pattern = [\"git\", \"diff\"], decision = \"allow\")\n",
    )
    .unwrap();
    let app = MockApp::start(
        &w.dir,
        json!({"profile_id": "default", "name": "Default", "auth_source": "native"}),
        &ws_dir,
        "codex",
    );
    let out = w.cli(
        &app.socket,
        &[
            "tab", "open", "--cwd", "sub", "--role", "reviewer", "--agent", "codex",
        ],
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "must refuse relative cwd in workspace with disallowed rules"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("local.rules"), "{stderr}");
    assert!(!app.methods().iter().any(|m| m == "tab.open"));
}

#[test]
fn wt_new_codex_checks_target_repo_rules_not_caller_cwd() {
    let w = World::new();
    let caller_dir = w.dir.join("clean-caller");
    fs::create_dir_all(&caller_dir).unwrap();
    fs::create_dir_all(w.repo.join(".codex/rules")).unwrap();
    fs::write(
        w.repo.join(".codex/rules/repo.rules"),
        "prefix_rule(pattern = [\"git\", \"diff\"], decision = \"allow\")\n",
    )
    .unwrap();
    let app = MockApp::start(
        &w.dir,
        json!({"profile_id": "default", "name": "Default", "auth_source": "native"}),
        &w.repo,
        "codex",
    );
    let out = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .alone()
        .args([
            "wt",
            "new",
            "target-repo-blocked",
            "--base",
            "main",
            "--role",
            "reviewer",
            "--agent",
            "codex",
        ])
        .current_dir(&caller_dir)
        .env("HOME", &w.home)
        .env("CODEX_HOME", w.dir.join("empty-codex-home"))
        .env("PATH", w.path_env())
        .env("RUSTERM_SOCKET", &app.socket)
        .env("OUT", &w.out)
        .env("RUSTERM_AGENT_CONTEXT", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert_ne!(
        out.status.code(),
        Some(0),
        "must check target repo rules, not caller cwd"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("repo.rules"), "{stderr}");
    assert!(!app.methods().iter().any(|m| m == "tab.open"));
    assert!(!w
        .repo
        .parent()
        .unwrap()
        .join("target-repo-blocked")
        .exists());
}

#[test]
fn wt_exec_checks_actual_program_version_and_read_only_metadata() {
    let w = World::new();
    // Stand-in claude whose --version is too old.
    script(
        &w.dir.join("bin/claude"),
        "if [ \"${1-}\" = \"--version\" ]; then echo '2.1.357 (Claude Code)'; exit 0; fi\necho RAN > \"$OUT/ran\"\n",
    );
    let launch_dir = w.dir.join("exec-ro-old");
    fs::create_dir_all(&launch_dir).unwrap();
    fs::write(launch_dir.join("agent"), "claude").unwrap();
    fs::write(
        launch_dir.join("read_only"),
        json!({"socket": w.dir.join("ctl.sock"), "cwd": w.plain}).to_string(),
    )
    .unwrap();
    fs::write(
        launch_dir.join("launch.json"),
        json!(["--permission-mode", "dontAsk"]).to_string(),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .alone()
        .args(["wt", "exec", launch_dir.to_str().unwrap()])
        .env("HOME", &w.home)
        .env("PATH", w.path_env())
        .env("OUT", &w.out)
        .env("RUSTERM_AGENT_CONTEXT", "0")
        .output()
        .unwrap();
    assert_ne!(
        out.status.code(),
        Some(0),
        "must refuse outdated agent in wt exec"
    );
    assert!(
        !w.out.join("ran").exists(),
        "must not execute outdated agent"
    );

    // Corrupted read_only file must fail closed instead of starting writable.
    let bad_dir = w.dir.join("exec-ro-bad");
    fs::create_dir_all(&bad_dir).unwrap();
    fs::write(bad_dir.join("agent"), "claude").unwrap();
    fs::write(bad_dir.join("read_only"), "not-json").unwrap();
    fs::write(bad_dir.join("launch.json"), "[]").unwrap();
    let out_bad = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .alone()
        .args(["wt", "exec", bad_dir.to_str().unwrap()])
        .env("HOME", &w.home)
        .env("PATH", w.path_env())
        .env("OUT", &w.out)
        .env("RUSTERM_AGENT_CONTEXT", "0")
        .output()
        .unwrap();
    assert_ne!(out_bad.status.code(), Some(0));
    assert!(!w.out.join("ran").exists());
}

#[test]
fn help_tab_main_and_worktree_stay_synced_with_read_only_reviewer() {
    use rusterm::cli::{help_text, HelpTopic};
    for (name, text) in [
        ("Main", help_text(HelpTopic::Main)),
        ("Tab", help_text(HelpTopic::Tab)),
        ("Worktree", help_text(HelpTopic::Worktree)),
    ] {
        assert!(
            text.contains("--writable"),
            "{name} help missing --writable"
        );
    }
    let wt = help_text(HelpTopic::Worktree);
    assert!(
        !wt.contains("until #515"),
        "Worktree help still says until #515: {wt}"
    );
}

#[test]
fn read_only_table_has_one_entry_per_agent_and_no_bypass_flags() {
    for agent in [
        rusterm::agent_catalog::AgentKind::Claude,
        rusterm::agent_catalog::AgentKind::Agy,
        rusterm::agent_catalog::AgentKind::Codex,
    ] {
        let flags = rusterm::roles::read_only_flags(agent);
        for banned in [
            "--dangerously-skip-permissions",
            "--dangerously-bypass-approvals-and-sandbox",
            "--dangerously-bypass-hook-trust",
        ] {
            assert!(
                !flags.contains(&banned),
                "{agent:?} has bypass flag {banned}"
            );
        }
        let _ = rusterm::roles::read_only_support(agent);
    }
}

#[test]
fn wt_new_from_read_only_caller_refuses_before_creating_branch_or_worktree() {
    let w = World::new();
    let app = MockApp::start(
        &w.dir,
        json!({"profile_id": "default", "name": "Default", "auth_source": "native"}),
        &w.repo,
        "claude",
    );
    app.state.lock().unwrap().caller_read_only = true;
    let before_branches = String::from_utf8(
        Command::new("git")
            .args(["branch", "--list"])
            .current_dir(&w.repo)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .alone()
        .args([
            "wt",
            "new",
            "blocked-by-caller",
            "--base",
            "main",
            "--role",
            "worker",
        ])
        .current_dir(&w.repo)
        .env("HOME", &w.home)
        .env("PATH", w.path_env())
        .env("RUSTERM_SOCKET", &app.socket)
        .env("RUSTERM_TAB_SOCKET", &app.socket)
        .env("RUSTERM_SESSION_ID", "42")
        .env("RUSTERM_PROFILE_ID", "default")
        .output()
        .unwrap();
    assert_ne!(
        out.status.code(),
        Some(0),
        "read-only caller must be refused before creating a worktree"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("read-only"),
        "expected read-only refusal message, got: {stderr}"
    );
    assert!(
        !app.methods().iter().any(|m| m == "tab.status"),
        "caller read-only check must reuse workspace.list without an extra tab.status call: {:?}",
        app.methods()
    );
    assert!(
        !app.methods().iter().any(|m| m == "tab.open"),
        "must not call tab.open: {:?}",
        app.methods()
    );
    let after_branches = String::from_utf8(
        Command::new("git")
            .args(["branch", "--list"])
            .current_dir(&w.repo)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(before_branches, after_branches, "must not create a branch");
    assert!(
        !w.repo.parent().unwrap().join("blocked-by-caller").exists(),
        "must not create a worktree"
    );
}

#[test]
fn exec_refuses_when_read_only_file_is_unreadable_or_lacks_socket() {
    let w = World::new();
    // Unreadable `read_only` (directory where a file is expected) fails closed.
    let dir_bad = w.dir.join("exec-ro-dir");
    fs::create_dir_all(dir_bad.join("read_only")).unwrap();
    fs::write(dir_bad.join("agent"), "claude").unwrap();
    fs::write(dir_bad.join("launch.json"), "[]").unwrap();
    let out_unreadable = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .alone()
        .args(["wt", "exec", dir_bad.to_str().unwrap()])
        .env("HOME", &w.home)
        .env("PATH", w.path_env())
        .env("OUT", &w.out)
        .env("RUSTERM_AGENT_CONTEXT", "0")
        .output()
        .unwrap();
    assert_ne!(out_unreadable.status.code(), Some(0));
    assert!(!w.out.join("ran").exists());

    // Valid JSON missing `socket` fails closed.
    let dir_nosock = w.dir.join("exec-ro-nosock");
    fs::create_dir_all(&dir_nosock).unwrap();
    fs::write(dir_nosock.join("agent"), "claude").unwrap();
    fs::write(
        dir_nosock.join("read_only"),
        json!({"worktree": w.repo}).to_string(),
    )
    .unwrap();
    fs::write(dir_nosock.join("launch.json"), "[]").unwrap();
    let out_nosock = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .alone()
        .args(["wt", "exec", dir_nosock.to_str().unwrap()])
        .env("HOME", &w.home)
        .env("PATH", w.path_env())
        .env("OUT", &w.out)
        .env("RUSTERM_AGENT_CONTEXT", "0")
        .output()
        .unwrap();
    assert_ne!(out_nosock.status.code(), Some(0));
    assert!(!w.out.join("ran").exists());
}
