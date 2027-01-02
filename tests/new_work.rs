//! `rusterm wt new` (#203). The app is a stand-in on a socket of its own that
//! runs the typed line with `/bin/sh`; `claude` is a script; `origin` is a
//! folder. No network, no window, no real home folder.

#[path = "support/home.rs"]
mod home;

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::new_work::{self, Env, Request, Started};
use serde_json::{json, Map, Value};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A folder of one test, removed with it.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/rt-nw-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).expect("a test folder");
        Self(fs::canonicalize(&path).expect("its real path"))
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

fn git_env(home: &Path) -> Vec<(OsString, OsString)> {
    [
        ("HOME", home.to_str().unwrap()),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@example.invalid"),
        ("GIT_COMMITTER_NAME", "t"),
        ("GIT_COMMITTER_EMAIL", "t@example.invalid"),
    ]
    .map(|(k, v)| (k.into(), v.into()))
    .to_vec()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .envs(git_env(dir))
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn init(path: &Path) {
    fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q", "-b", "main"]);
    git(path, &["commit", "-q", "--allow-empty", "-m", "one"]);
}

fn script(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{text}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// What `claude` does: notes its arguments and stays.
const STAYS: &str = r#"printf '%s\0' "$@" > "$OUT/args.tmp"
printf '%s' "$0" > "$OUT/program"
printf '%s' "${RUSTERM_START_HOOK-unset}" > "$OUT/mark"
pwd -P > "$OUT/cwd"
/bin/mv "$OUT/args.tmp" "$OUT/args"
exec /bin/sleep 8"#;

#[derive(Default)]
struct AppState {
    workspaces: Vec<Value>,
    tabs: Vec<Value>,
    requests: Vec<Value>,
    /// Set in the environment of the new tab.
    tab_env: Vec<(String, String)>,
    /// What `tab.status` names as the program.
    program: String,
    /// What it names as the state, one answer for each call; the last stays.
    states: Vec<&'static str>,
    /// Whether the typed line is run.
    run_line: bool,
    /// `tab.open` loses its connection before the answer.
    lost: bool,
    /// The window does not know `session_name`.
    older: bool,
    /// Optional HOME used by the mock window when resolving relative `cwd`
    /// for a workspace without a `folder`.
    home_override: Option<PathBuf>,
    /// If set, calling `workspace.list` flips selection to this workspace index
    /// (exposes any TOCTOU race between `workspace.list` and `tab.open`).
    select_after_list: Option<usize>,
    /// Optional reply for `profile.current`.
    profile: Option<Value>,
    children: Vec<Arc<Mutex<Child>>>,
}

struct App {
    socket: PathBuf,
    state: Arc<Mutex<AppState>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl App {
    fn start(dir: &Dir) -> Self {
        let socket = dir.join("s");
        let listener = UnixListener::bind(&socket).expect("a socket");
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(AppState {
            program: "shell".into(),
            run_line: true,
            ..AppState::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen, end) = (Arc::clone(&state), Arc::clone(&stop));
        let bin = dir.join("bin");
        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        script(&bin.join("claude"), STAYS);
        script(
            &bin.join("agy"),
            &format!("if [ \"$1\" = \"models\" ]; then exit 1; fi\n{STAYS}"),
        );
        script(
            &bin.join("codex"),
            &format!(
                "if [ \"$1\" = \"debug\" ] && [ \"$2\" = \"models\" ]; then exit 1; fi\n{STAYS}"
            ),
        );
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let thread = thread::spawn(move || {
            while !end.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut line = String::new();
                if BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap_or(0)
                    == 0
                {
                    continue;
                }
                let request: Value = serde_json::from_str(&line).expect("a request");
                let mut state = seen.lock().unwrap();
                state.requests.push(request.clone());
                let params = &request["params"];
                let reply = match request["method"].as_str().unwrap() {
                    "profile.current" => {
                        let profile = state.profile.clone().unwrap_or_else(|| {
                            json!({
                                "profile_id": "default",
                                "name": "Default",
                                "auth_source": "native",
                                "workspace_count": state.workspaces.len(),
                                "waiting": 0,
                                "auto_nudge": "inherit",
                            })
                        });
                        json!({"id": request["id"], "ok": true, "result": profile})
                    }
                    "workspace.list" => {
                        let listed = json!({ "workspaces": state.workspaces });
                        if let Some(next) = state.select_after_list {
                            for (i, ws) in state.workspaces.iter_mut().enumerate() {
                                ws["selected"] = json!(i == next);
                            }
                        }
                        json!({"id": request["id"], "ok": true, "result": listed})
                    }
                    "tab.list" => {
                        json!({"id": request["id"], "ok": true, "result": { "tabs": state.tabs }})
                    }
                    "tab.open" if state.lost => continue,
                    "tab.open" => {
                        let resolved_ws: Result<Option<&Value>, String> =
                            match params.get("workspace") {
                                None | Some(Value::Null) => Ok(state
                                    .workspaces
                                    .iter()
                                    .find(|w| w["selected"] == true)
                                    .or_else(|| state.workspaces.first())),
                                Some(Value::Number(idx)) => idx
                                    .as_u64()
                                    .and_then(|i| state.workspaces.get(i as usize))
                                    .map(Some)
                                    .ok_or_else(|| format!("workspace not found: {idx}")),
                                Some(Value::String(name)) => state
                                    .workspaces
                                    .iter()
                                    .find(|w| w["name"] == name.as_str())
                                    .or_else(|| {
                                        name.parse::<usize>()
                                            .ok()
                                            .and_then(|i| state.workspaces.get(i))
                                    })
                                    .map(Some)
                                    .ok_or_else(|| format!("workspace not found: {name:?}")),
                                Some(_) => Err("invalid workspace selector".into()),
                            };
                        let win_home = state.home_override.as_deref().unwrap_or(&home);
                        let resolved: Result<(String, PathBuf), String> =
                            resolved_ws.and_then(|ws| {
                                let ws_name = ws
                                    .and_then(|w| w["name"].as_str())
                                    .unwrap_or("ws")
                                    .to_owned();
                                let ws_folder = ws
                                    .and_then(|w| w["folder"].as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(PathBuf::from);
                                let base = ws_folder.as_deref().or(Some(win_home));
                                let cwd = match params["cwd"].as_str() {
                                    Some(raw) => {
                                        let trimmed = raw.trim();
                                        let expanded = if trimmed == "~" {
                                            win_home.to_path_buf()
                                        } else if let Some(rest) = trimmed.strip_prefix("~/") {
                                            win_home.join(rest.trim_start_matches('/'))
                                        } else if trimmed.starts_with('/') {
                                            PathBuf::from(trimmed)
                                        } else if let Some(b) = base {
                                            b.join(trimmed)
                                        } else {
                                            return Err(format!("no base for {trimmed:?}"));
                                        };
                                        let meta = fs::metadata(&expanded).map_err(|e| {
                                            format!("cannot access {expanded:?}: {e}")
                                        })?;
                                        if !meta.is_dir() {
                                            return Err(format!("{expanded:?} is not a directory"));
                                        }
                                        fs::canonicalize(&expanded).map_err(|e| {
                                            format!("cannot resolve {expanded:?}: {e}")
                                        })?
                                    }
                                    None => base
                                        .map(|b| {
                                            fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf())
                                        })
                                        .unwrap_or_else(|| win_home.to_path_buf()),
                                };
                                Ok((ws_name, cwd))
                            });
                        match resolved {
                            Ok((ws_name, cwd)) => {
                                if state.run_line {
                                    if let Some(cmd) = params["cmd"].as_str() {
                                        let mut shell = Command::new("/bin/sh");
                                        shell
                                            .args(["-c", cmd])
                                            .current_dir(&cwd)
                                            .alone()
                                            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                                            .env("HOME", &home)
                                            .env("OUT", &out)
                                            // So that a coverage run sees the program of the line.
                                            .envs(
                                                std::env::var_os("LLVM_PROFILE_FILE")
                                                    .map(|v| ("LLVM_PROFILE_FILE", v)),
                                            )
                                            .envs(state.tab_env.clone())
                                            .stdin(Stdio::null())
                                            .stdout(Stdio::null())
                                            .stderr(Stdio::null());
                                        let child =
                                            Arc::new(Mutex::new(shell.spawn().expect("sh")));
                                        state.children.push(Arc::clone(&child));
                                        // Reaped as a shell reaps its program.
                                        thread::spawn(move || loop {
                                            if !matches!(child.lock().unwrap().try_wait(), Ok(None))
                                            {
                                                break;
                                            }
                                            thread::sleep(Duration::from_millis(10));
                                        });
                                    }
                                }
                                let name = (!state.older).then(|| params["session_name"].clone());
                                let mut result = json!({
                                    "session_id": 7,
                                    "workspace": ws_name,
                                    "path": cwd,
                                    "reused": false,
                                    "session_name": name,
                                });
                                if let Some(auth) = params["auth_source"].as_str() {
                                    result["auth_source"] = json!(auth);
                                }
                                json!({"id": request["id"], "ok": true, "result": result})
                            }
                            Err(err) => {
                                json!({"id": request["id"], "ok": false, "error": err, "outcome": "not_done"})
                            }
                        }
                    }
                    "tab.status" => {
                        let now = if state.states.len() > 1 {
                            state.states.remove(0)
                        } else {
                            state.states.first().copied().unwrap_or("idle")
                        };
                        json!({"id": request["id"], "ok": true, "result": { "session_id": 7, "program": state.program, "status": now }})
                    }
                    other => panic!("unexpected method {other}"),
                };
                let _ = writeln!(stream, "{reply}");
            }
        });
        Self {
            socket,
            state,
            stop,
            thread: Some(thread),
        }
    }

    fn set(&self, change: impl FnOnce(&mut AppState)) {
        change(&mut self.state.lock().unwrap());
    }

    fn methods(&self) -> Vec<String> {
        let state = self.state.lock().unwrap();
        state
            .requests
            .iter()
            .map(|r| r["method"].as_str().unwrap().to_owned())
            .collect()
    }

    fn opened(&self) -> Option<Value> {
        let state = self.state.lock().unwrap();
        state
            .requests
            .iter()
            .find(|r| r["method"] == "tab.open")
            .map(|r| r["params"].clone())
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // Only the stand-ins that this test started.
        if let Ok(state) = self.state.lock() {
            for child in &state.children {
                let _ = child.lock().unwrap().kill();
            }
        }
    }
}

/// A repository `<dir>/repo/main` with an `origin`, and a workspace on it.
struct World {
    app: App,
    dir: Dir,
    main: PathBuf,
    origin: PathBuf,
}

fn workspace(name: &str, folder: &Path, layout: &str) -> Value {
    json!({"index": 0, "name": name, "folder": folder, "selected": true,
           "worktree_layout": layout})
}

impl World {
    fn new() -> Self {
        let dir = Dir::new();
        let app = App::start(&dir);
        let origin = dir.join("origin");
        init(&origin);
        let main = dir.join("repo/main");
        fs::create_dir_all(dir.join("repo")).unwrap();
        git(
            &dir.0,
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                main.to_str().unwrap(),
            ],
        );
        let ws = workspace("ws", &main, "grouped");
        app.set(|s| s.workspaces = vec![ws]);
        Self {
            app,
            dir,
            main,
            origin,
        }
    }

    fn env(&self) -> Env {
        let temp = self.dir.join("tmp");
        fs::create_dir_all(&temp).unwrap();
        Env {
            socket: self.app.socket.clone(),
            cwd: self.main.clone(),
            exe: PathBuf::from(env!("CARGO_BIN_EXE_rusterm")),
            temp,
            git_env: git_env(&self.dir.0),
            fetch_limit: Duration::from_secs(20),
            launch_limit: Duration::from_secs(20),
            settle: Duration::from_millis(400),
            catalog: rusterm::agent_catalog::Env {
                path: Some(OsString::from(self.dir.join("bin"))),
                cache_dir: Some(self.dir.join("home/Library/Application Support/rusterm")),
                auth_source: None,
                claude_program: None,
                timeout: Duration::from_secs(5),
                ttl: Duration::from_secs(24 * 60 * 60),
                now: 1_798_675_200,
                extra_env: Vec::new(),
            },
        }
    }

    fn run(&self, request: &Request) -> Result<Started, String> {
        new_work::run(request, &self.env())
    }

    /// The arguments that `claude` got.
    fn args(&self) -> Vec<String> {
        let path = self.dir.join("out/args");
        let deadline = Instant::now() + Duration::from_secs(20);
        while !path.exists() {
            assert!(Instant::now() < deadline, "claude did not start");
            thread::sleep(Duration::from_millis(10));
        }
        let text = fs::read_to_string(path).unwrap();
        text.split_terminator('\0').map(str::to_owned).collect()
    }

    fn branches(&self) -> String {
        git(&self.main, &["branch", "--format=%(refname:short)"])
    }

    /// No worktree, no branch and no tab.
    fn nothing_made(&self) {
        assert!(!self.dir.join("repo/main-wt/fix").exists());
        assert!(!self.dir.join("repo/fix").exists());
        assert_eq!(self.branches(), "main");
        assert_eq!(self.app.opened(), None);
    }
}

fn request(name: &str) -> Request {
    Request {
        name: name.into(),
        ..Request::default()
    }
}

#[test]
fn a_new_branch_starts_at_the_fetched_main_of_origin() {
    let world = World::new();
    git(
        &world.origin,
        &["commit", "-q", "--allow-empty", "-m", "two"],
    );
    let newest = git(&world.origin, &["rev-parse", "HEAD"]);
    let done = world.run(&request("fix")).expect("started");

    let worktree = world.dir.join("repo/main-wt/fix");
    assert_eq!(done.repository, world.main);
    assert_eq!(done.worktree, worktree);
    assert_eq!(done.branch, "fix");
    assert_eq!(done.base, "origin/main");
    assert_eq!(done.base_commit, newest);
    assert_eq!(done.session_id, 7);
    assert_eq!(done.session_name, "ws:fix");
    assert_eq!(done.agent, "claude");
    assert_eq!(git(&worktree, &["rev-parse", "HEAD"]), newest);
    assert_eq!(git(&worktree, &["branch", "--show-current"]), "fix");
    // It tracks nothing, so a plain push cannot reach main.
    let tracked = git(&world.main, &["config", "--get-regexp", "^branch\\."]);
    assert!(!tracked.contains("branch.fix."), "{tracked}");

    let opened = world.app.opened().expect("a tab");
    assert_eq!(opened["cwd"], json!(worktree));
    assert_eq!(opened["workspace"], "ws");
    assert_eq!(opened.get("focus"), None);
    assert_eq!(opened.get("reuse_existing"), None);
    let args = world.args();
    assert_eq!(args[0], "--name=ws:fix");
    assert_eq!(args[1], "--append-system-prompt");
    assert_eq!(args.len(), 3, "no task, no `--`: {args:?}");
    let cwd = fs::read_to_string(world.dir.join("out/cwd")).unwrap();
    assert_eq!(Path::new(cwd.trim()), worktree);
    let left: Vec<_> = fs::read_dir(world.dir.join("tmp")).unwrap().collect();
    assert!(left.is_empty(), "the arguments stay on disk: {left:?}");

    let text = done.text();
    for part in [
        world.main.to_str().unwrap(),
        worktree.to_str().unwrap(),
        "origin/main",
        &newest[..7],
        "#7",
        "ws:fix",
    ] {
        assert!(text.contains(part), "{part} is not in {text}");
    }
    let json = done.json();
    assert_eq!(json["repository"], json!(world.main));
    assert_eq!(json["worktree"], json!(worktree));
    assert_eq!(json["branch"], "fix");
    assert_eq!(json["base"], "origin/main");
    assert_eq!(json["base_commit"], newest);
    assert_eq!(json["session_id"], 7);
    assert_eq!(json["session_name"], "ws:fix");
}

#[test]
fn the_task_is_one_argument_whatever_is_in_it() {
    let world = World::new();
    let marker = world.dir.join("ran");
    let task = format!(
        "-p it's \"two\" $HOME `touch {m}` $(touch {m}); touch {m}\nsecond line\t\\ 漢字 ",
        m = marker.display()
    );
    let mut wanted = request("fix");
    wanted.prompt = Some(task.clone());
    wanted.model = Some("haiku".into());
    wanted.background = true;
    world.run(&wanted).expect("started");

    let args = world.args();
    assert_eq!(args[..2], ["--name=ws:fix", "--model=haiku"]);
    assert_eq!(args[4..], ["--".to_owned(), task]);
    assert!(!marker.exists());
    assert_eq!(world.app.opened().unwrap()["focus"], false);
    let line = world.app.opened().unwrap()["cmd"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!line.contains("second line") && line.len() < 512, "{line}");
}

/// (#383)
#[test]
fn the_effort_goes_to_claude_beside_the_model() {
    let world = World::new();
    let mut wanted = request("fix");
    wanted.model = Some("sonnet".into());
    wanted.effort = Some("medium".into());
    world.run(&wanted).expect("started");
    assert_eq!(
        world.args()[..3],
        ["--name=ws:fix", "--model=sonnet", "--effort=medium"]
    );
}

/// (#383)
#[test]
fn an_effort_that_claude_does_not_have_makes_nothing() {
    for word in ["", "Medium", "ultracode", "low --x"] {
        let world = World::new();
        let mut wanted = request("fix");
        wanted.effort = Some(word.into());
        let error = world.run(&wanted).expect_err(word);
        for level in ["low", "medium", "high", "xhigh", "max"] {
            assert!(error.contains(level), "{word:?}: {error}");
        }
        assert!(world.app.methods().is_empty(), "{:?}", world.app.methods());
        world.nothing_made();
    }
}

#[test]
fn a_long_task_from_a_file_arrives_whole() {
    let world = World::new();
    let task = "word $x 'y'\n".repeat(16_000);
    assert!(task.len() > 180_000);
    let file = world.dir.join("task.md");
    fs::write(&file, &task).unwrap();
    let mut wanted = request("fix");
    wanted.prompt_file = Some(file);
    world.run(&wanted).expect("started");
    assert_eq!(world.args().last(), Some(&task));
}

#[test]
fn the_brief_is_added_once_and_can_be_turned_off() {
    let world = World::new();
    world.run(&request("fix")).expect("started");
    let args = world.args();
    let added = args
        .iter()
        .filter(|a| *a == "--append-system-prompt")
        .count();
    assert_eq!(added, 1, "{args:?}");
    assert!(args.last().unwrap().contains("Rusterm"), "{args:?}");
    // Rush adds the text to a `claude` that it runs itself. It does not run
    // this one, so there is no second copy.
    let line = world.app.opened().unwrap()["cmd"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!line.starts_with("claude"), "{line}");

    let off = World::new();
    off.app.set(|s| {
        s.tab_env = vec![
            ("RUSTERM_AGENT_CONTEXT".into(), "0".into()),
            ("RUSTERM_CLAUDE_SETTINGS".into(), "{}".into()),
        ];
    });
    off.run(&request("fix")).expect("started");
    assert_eq!(off.args(), ["--name=ws:fix"]);
}

/// Rush passes the settings to a `claude` that it runs. It does not run this one.
#[test]
fn the_settings_of_the_tab_reach_claude() {
    let world = World::new();
    let settings = r#"{"statusLine":{"type":"command","command":"tap"}}"#;
    world
        .app
        .set(|s| s.tab_env = vec![("RUSTERM_CLAUDE_SETTINGS".into(), settings.into())]);
    let mut wanted = request("fix");
    wanted.prompt = Some("a task".into());
    world.run(&wanted).expect("started");
    let args = world.args();
    let at = args.iter().position(|a| a == "--settings");
    let at = at.unwrap_or_else(|| panic!("no --settings: {args:?}"));
    assert_eq!(args[at + 1], settings);
    let end = args.iter().position(|a| a == "--").expect("a task");
    assert!(at < end, "{args:?}");

    let empty = World::new();
    empty
        .app
        .set(|s| s.tab_env = vec![("RUSTERM_CLAUDE_SETTINGS".into(), "".into())]);
    empty.run(&request("fix")).expect("started");
    assert!(!empty.args().iter().any(|a| a == "--settings"));
}

#[test]
fn a_tab_with_its_own_sign_in_starts_the_claude_it_names() {
    let world = World::new();
    let own = world.dir.join("own/claude");
    script(&own, STAYS);
    world.app.set(|s| {
        s.tab_env = vec![
            ("RUSTERM_AUTH_SOURCE".into(), "oauth".into()),
            ("RUSTERM_CLAUDE".into(), own.to_str().unwrap().into()),
        ];
    });
    world.run(&request("fix")).expect("started");
    world.args();
    let program = fs::read_to_string(world.dir.join("out/program")).unwrap();
    assert_eq!(Path::new(&program), own);
}

#[test]
fn alongside_puts_the_worktree_beside_the_main_checkout() {
    let world = World::new();
    let ws = workspace("ws", &world.main, "alongside");
    world.app.set(|s| s.workspaces = vec![ws]);
    let done = world.run(&request("fix")).expect("started");
    assert_eq!(done.worktree, world.dir.join("repo/fix"));
}

#[test]
fn alongside_from_a_linked_worktree_goes_beside_the_main_checkout() {
    let world = World::new();
    let other = world.dir.join("elsewhere/other");
    let path = other.to_str().unwrap();
    git(&world.main, &["worktree", "add", "-q", "-b", "other", path]);
    let ws = workspace("ws", &world.main, "alongside");
    world.app.set(|s| s.workspaces = vec![ws]);
    let mut env = world.env();
    env.cwd = other;
    let done = new_work::run(&request("fix"), &env).expect("started");
    assert_eq!(done.repository, world.main);
    assert_eq!(done.worktree, world.dir.join("repo/fix"));
}

#[test]
fn from_a_linked_worktree_the_main_repository_is_used() {
    let world = World::new();
    let other = world.dir.join("repo/main-wt/other");
    git(
        &world.main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            other.to_str().unwrap(),
        ],
    );
    let mut env = world.env();
    env.cwd = other;
    let done = new_work::run(&request("fix"), &env).expect("started");
    assert_eq!(done.repository, world.main);
    assert_eq!(done.worktree, world.dir.join("repo/main-wt/fix"));
}

#[test]
fn a_repository_that_is_not_of_the_workspace_is_never_used() {
    let world = World::new();
    // Its path starts with the same text as the workspace folder.
    let near = world.dir.join("repo/main-x");
    init(&near);
    let link = world.dir.join("link");
    symlink(&near, &link).unwrap();
    let mut env = world.env();
    env.cwd = link;
    let done = new_work::run(&request("fix"), &env).expect("started");
    assert_eq!(done.repository, world.main);
    assert_eq!(git(&near, &["branch", "--format=%(refname:short)"]), "main");
}

#[test]
fn a_workspace_with_several_repositories_takes_the_one_of_the_folder() {
    let world = World::new();
    let group = world.dir.join("group");
    let api = group.join("api");
    init(&api);
    init(&group.join("web"));
    let ws = workspace("ws", &group, "grouped");
    world.app.set(|s| s.workspaces = vec![ws]);
    let mut env = world.env();
    env.cwd = group.clone();
    let refused = new_work::run(&request("fix"), &env).expect_err("no repository");
    assert!(refused.contains("repository"), "{refused}");
    assert_eq!(world.app.opened(), None);

    env.cwd = api.clone();
    let done = new_work::run(&request("fix"), &env).expect("started");
    assert_eq!(done.repository, api);
    assert_eq!(done.worktree, group.join("api-wt/fix"));
}

#[test]
fn without_a_remote_the_local_main_is_used() {
    let world = World::new();
    git(&world.main, &["remote", "remove", "origin"]);
    git(
        &world.main,
        &["commit", "-q", "--allow-empty", "-m", "local"],
    );
    let done = world.run(&request("fix")).expect("started");
    assert_eq!(done.base, "main");
    assert_eq!(done.base_commit, git(&world.main, &["rev-parse", "main"]));
}

#[test]
fn remotes_without_origin_need_a_base() {
    let world = World::new();
    git(&world.main, &["remote", "rename", "origin", "elsewhere"]);
    let refused = world.run(&request("fix")).expect_err("no origin");
    assert!(refused.contains("--base"), "{refused}");
    world.nothing_made();
}

#[test]
fn a_failed_fetch_makes_nothing() {
    let world = World::new();
    let gone = world.dir.join("gone");
    git(
        &world.main,
        &["remote", "set-url", "origin", gone.to_str().unwrap()],
    );
    let refused = world.run(&request("fix")).expect_err("no fetch");
    assert!(refused.contains("fetch"), "{refused}");
    assert!(refused.contains(world.main.to_str().unwrap()), "{refused}");
    world.nothing_made();

    // With a base nothing is fetched.
    let mut wanted = request("fix");
    wanted.base = Some("main".into());
    let done = world.run(&wanted).expect("started");
    assert_eq!(done.base, "main");
}

#[test]
fn a_fetch_has_a_time_limit_and_asks_for_nothing() {
    let world = World::new();
    git(
        &world.main,
        &["remote", "set-url", "origin", "ssh://example.invalid/x"],
    );
    let seen = world.dir.join("seen");
    let ssh_cmd = format!(
        "/bin/sh -c 'echo \"$GIT_TERMINAL_PROMPT $SSH_ASKPASS_REQUIRE $SSH_ASKPASS\" > {}; exec /bin/sleep 30'",
        seen.display()
    );
    let mut env = world.env();
    env.fetch_limit = Duration::from_millis(1500);
    env.git_env.push(("GIT_SSH_COMMAND".into(), ssh_cmd.into()));
    let began = Instant::now();
    let refused = new_work::run(&request("fix"), &env).expect_err("too long");
    assert!(began.elapsed() < Duration::from_secs(15));
    assert!(refused.contains("fetch"), "{refused}");
    let seen = fs::read_to_string(seen).expect("ssh ran");
    assert_eq!(seen.trim(), "0 force /usr/bin/false");
    world.nothing_made();
}

/// As `tab open --worktree`, also in another process.
#[test]
fn another_worktree_of_the_repository_is_waited_for() {
    let world = World::new();
    let common = fs::File::open(world.main.join(".git")).unwrap();
    // SAFETY: the file is open.
    let locked = unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&common), libc::LOCK_EX) };
    assert_eq!(locked, 0);
    let mut env = world.env();
    env.fetch_limit = Duration::from_secs(1);
    let mut wanted = request("fix");
    wanted.base = Some("main".into());
    let refused = new_work::run(&wanted, &env).expect_err("locked");
    assert!(refused.contains("another worktree"), "{refused}");
    world.nothing_made();
    drop(common);
    world.run(&wanted).expect("started");
}

#[test]
fn an_existing_folder_or_branch_is_an_error_and_nothing_changes() {
    let world = World::new();
    let folder = world.dir.join("repo/main-wt/fix");
    fs::create_dir_all(&folder).unwrap();
    let refused = world.run(&request("fix")).expect_err("the folder exists");
    assert!(refused.contains(folder.to_str().unwrap()), "{refused}");
    assert_eq!(world.branches(), "main");
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
    fs::remove_dir(&folder).unwrap();

    git(&world.main, &["branch", "fix"]);
    let refused = world.run(&request("fix")).expect_err("the branch exists");
    assert!(refused.contains("branch"), "{refused}");
    assert!(!folder.exists());
    assert_eq!(world.app.opened(), None);
}

#[test]
fn what_git_refuses_leaves_nothing_behind() {
    let world = World::new();
    // `main/sub` cannot exist beside `main`.
    let mut wanted = request("fix");
    wanted.branch = Some("main/sub".into());
    let refused = world.run(&wanted).expect_err("git refuses");
    assert!(refused.contains("git worktree add"), "{refused}");
    world.nothing_made();
}

#[test]
fn a_session_name_that_an_open_tab_has_gets_a_number() {
    let world = World::new();
    world
        .app
        .set(|s| s.tabs = vec![json!({"session_name": "ws:fix"})]);
    assert_eq!(world.run(&request("fix")).unwrap().session_name, "ws:fix-2");

    let named = World::new();
    named
        .app
        .set(|s| s.tabs = vec![json!({"session_name": "Review"})]);
    let mut wanted = request("fix");
    wanted.session_name = Some("review".into());
    assert_eq!(named.run(&wanted).unwrap().session_name, "review-2");
    assert_eq!(named.args()[0], "--name=review-2");
}

/// The error of a start that failed after the worktree was made.
fn left_behind(world: &World, env: &Env) -> String {
    let error = new_work::run(&request("fix"), env).expect_err("no agent");
    let worktree = world.dir.join("repo/main-wt/fix");
    assert!(worktree.is_dir(), "nothing is deleted: {error}");
    for part in [worktree.to_str().unwrap(), "branch fix", "#7"] {
        assert!(error.contains(part), "{part} is not in {error}");
    }
    error
}

#[test]
fn an_agent_that_is_not_installed_is_named() {
    let world = World::new();
    fs::remove_file(world.dir.join("bin/claude")).unwrap();
    let error = left_behind(&world, &world.env());
    assert!(error.contains("claude is not installed"), "{error}");
}

#[test]
fn an_agent_that_ends_at_once_is_an_error() {
    let world = World::new();
    script(&world.dir.join("bin/claude"), "exit 3");
    let mut env = world.env();
    env.settle = Duration::from_secs(3);
    let error = left_behind(&world, &env);
    assert!(error.contains("ended"), "{error}");
}

#[test]
fn the_app_that_reports_the_agent_ends_the_wait() {
    let world = World::new();
    world.app.set(|s| s.program = "claude".into());
    let mut env = world.env();
    env.settle = Duration::from_secs(60);
    let began = Instant::now();
    new_work::run(&request("fix"), &env).expect("started");
    assert!(began.elapsed() < Duration::from_secs(15));
}

#[test]
fn a_tab_that_never_runs_the_line_times_out_and_starts_nothing_later() {
    let world = World::new();
    world.app.set(|s| s.run_line = false);
    let mut env = world.env();
    env.launch_limit = Duration::from_millis(500);
    let error = left_behind(&world, &env);
    assert!(error.contains("did not start"), "{error}");
    let line = world.app.opened().unwrap()["cmd"]
        .as_str()
        .unwrap()
        .to_owned();
    let late = Command::new("/bin/sh")
        .args(["-c", &line])
        .alone()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", world.dir.join("bin").display()),
        )
        .env("OUT", world.dir.join("out"))
        .env("HOME", world.dir.join("home"))
        .output()
        .unwrap();
    assert!(!late.status.success());
    assert!(!world.dir.join("out/args").exists());
}

#[test]
fn what_is_wrong_in_the_request_is_said_before_anything_is_asked() {
    let world = World::new();
    let refuse = |change: &dyn Fn(&mut Request), part: &str| {
        let mut wanted = request("fix");
        change(&mut wanted);
        let error = world.run(&wanted).expect_err(part);
        assert!(error.contains(part), "{part} is not in {error}");
    };
    refuse(&|r| r.agent = Some("other".into()), "codex");
    refuse(&|r| r.name = "a/b".into(), "name");
    refuse(&|r| r.name = "-a".into(), "name");
    refuse(&|r| r.name = "a b".into(), "branch");
    refuse(&|r| r.branch = Some("-x".into()), "branch");
    refuse(&|r| r.base = Some("-x".into()), "base");
    refuse(&|r| r.model = Some("-x".into()), "model");
    refuse(&|r| r.prompt = Some(" \n".into()), "empty");
    refuse(&|r| r.prompt = Some("a\0b".into()), "NUL");
    refuse(&|r| r.prompt = Some("mcp".into()), "one word");
    refuse(
        &|r| r.prompt = Some("a ".repeat(new_work::PROMPT_LIMIT)),
        "KiB",
    );
    refuse(
        &|r| r.prompt_file = Some("/nonexistent/x".into()),
        "/nonexistent/x",
    );
    refuse(
        &|r| {
            r.prompt = Some("a b".into());
            r.prompt_file = Some("/x".into());
        },
        "--prompt-file",
    );
    assert!(world.app.methods().is_empty(), "{:?}", world.app.methods());
    world.nothing_made();
}

#[test]
fn a_missing_base_or_workspace_or_app_makes_nothing() {
    let world = World::new();
    let mut wanted = request("fix");
    wanted.base = Some("no-such-ref".into());
    assert!(world.run(&wanted).unwrap_err().contains("no-such-ref"));
    let mut wanted = request("fix");
    wanted.workspace = Some("nowhere".into());
    assert!(world.run(&wanted).unwrap_err().contains("nowhere"));
    let mut env = world.env();
    env.socket = world.dir.join("no-app");
    let refused = new_work::run(&request("fix"), &env).expect_err("no app");
    assert!(refused.contains("not running"), "{refused}");
    world.nothing_made();
}

#[test]
fn the_tool_takes_the_same_request() {
    let args: Map<String, Value> = serde_json::from_value(json!({
        "name": "fix", "workspace": "ws", "branch": "b", "base": "main",
        "agent": "claude", "model": "haiku", "effort": "low",
        "session_name": "n", "prompt": "do it now", "background": true
    }))
    .unwrap();
    let wanted = Request {
        name: "fix".into(),
        workspace: Some("ws".into()),
        workspace_from_env: false,
        branch: Some("b".into()),
        base: Some("main".into()),
        agent: Some("claude".into()),
        role: None,
        writable: false,
        model: Some("haiku".into()),
        effort: Some("low".into()),
        session_name: Some("n".into()),
        prompt: Some("do it now".into()),
        prompt_file: None,
        background: true,
    };
    assert_eq!(new_work::request_from_tool(&args), Ok(wanted));
    let file: Map<String, Value> =
        serde_json::from_value(json!({"name": "fix", "prompt_file": "/t"})).unwrap();
    let read = new_work::request_from_tool(&file).unwrap();
    assert_eq!(read.prompt_file, Some(PathBuf::from("/t")));
    for (wrong, part) in [
        (json!({}), "name"),
        (json!({"name": 3}), "name"),
        (json!({"name": "fix", "background": "yes"}), "background"),
        (json!({"name": "fix", "cmd": "x"}), "cmd"),
    ] {
        let args = serde_json::from_value(wrong).unwrap();
        let error = new_work::request_from_tool(&args).expect_err(part);
        assert!(error.contains(part), "{error}");
    }

    let tools = rusterm::mcp::tool_definitions();
    let tool = tools
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == new_work::TOOL)
        .expect("the tool is listed");
    assert_eq!(tool["inputSchema"]["required"], json!(["name"]));
    assert_eq!(
        tool["inputSchema"]["properties"]["effort"]["type"],
        "string"
    );
    assert!(tool["inputSchema"]["properties"]["effort"]
        .get("enum")
        .is_none());
}

fn words(line: &[&str]) -> Vec<String> {
    line.iter().map(|w| (*w).to_owned()).collect()
}

#[test]
fn the_command_and_its_help() {
    let parsed = |line: &[&str]| rusterm::cli::parse_command(&words(line), None).unwrap();
    for good in [
        &["rusterm", "wt", "new", "fix"][..],
        &[
            "rusterm",
            "wt",
            "new",
            "fix",
            "--ws",
            "ws",
            "--branch=b",
            "--base",
            "main",
            "--agent",
            "claude",
            "--model=haiku",
            "--effort",
            "medium",
            "--session-name",
            "n",
            "--prompt",
            "-do it",
            "--bg",
            "--json",
        ],
        &["rusterm", "wt", "new", "fix", "--prompt-file=/t"],
        &["rusterm", "wt", "new", "fix", "--effort=max"],
        &["rusterm", "wt", "--help"],
        &["rusterm", "wt", "new", "--help"],
        &["rusterm", "help", "wt"],
    ] {
        assert!(parsed(good).is_ok(), "{good:?}: {:?}", parsed(good));
    }
    for (bad, part) in [
        (&["rusterm", "wt"][..], "Usage"),
        (&["rusterm", "wt", "remove", "x"], "remove"),
        (&["rusterm", "wt", "new"], "name"),
        (&["rusterm", "wt", "new", "a", "b"], "'b'"),
        (&["rusterm", "wt", "new", "a", "--force"], "--force"),
        (&["rusterm", "wt", "new", "a", "--prompt"], "--prompt"),
        (&["rusterm", "wt", "exec"], "exec"),
    ] {
        let error = parsed(bad).expect_err(part);
        assert!(error.contains(part), "{bad:?}: {error}");
    }
    let mut out = Vec::new();
    let mut err = Vec::new();
    let socket = Path::new("/nonexistent");
    let line = words(&["rusterm", "--help"]);
    rusterm::cli::run_with_io(&line, socket, None, &mut out, &mut err);
    let help = String::from_utf8(out).unwrap();
    assert!(help.contains("rusterm wt new <name>"), "{help}");
    let mut out = Vec::new();
    let line = words(&["rusterm", "help", "wt"]);
    rusterm::cli::run_with_io(&line, socket, None, &mut out, &mut err);
    let usage = String::from_utf8(out).unwrap();
    assert!(usage.contains("[--effort <level>]"), "{usage}");
    let mut out = Vec::new();
    let line = words(&["rusterm", "help", "agent"]);
    rusterm::cli::run_with_io(&line, socket, None, &mut out, &mut err);
    let guide = String::from_utf8(out).unwrap();
    assert!(guide.contains("--effort medium"), "{guide}");
}

#[test]
fn the_plugin_is_valid_and_its_skill_names_real_commands() {
    let plugin = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin");
    let manifest: Value = serde_json::from_str(
        &fs::read_to_string(plugin.join(".claude-plugin/plugin.json")).expect("a manifest"),
    )
    .expect("JSON");
    assert_eq!(manifest["name"], "rusterm");
    assert!(manifest["description"].as_str().is_some());
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));

    let skill = fs::read_to_string(plugin.join("skills/new-wt/SKILL.md")).expect("the skill");
    let front = skill
        .strip_prefix("---\n")
        .and_then(|s| s.split_once("\n---\n"))
        .expect("frontmatter")
        .0;
    assert!(front.contains("name: new-wt") && front.contains("description: "));

    let mut found = 0;
    let commands = skill
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("rusterm "));
    for command in commands {
        found += 1;
        // Placeholders stand for one word each.
        let line: Vec<String> = command
            .split_whitespace()
            .map(|w| w.trim_matches(['"', '[', ']']).replace(['<', '>'], ""))
            .map(|w| if w == "id" { "3".into() } else { w })
            .collect();
        let parsed = rusterm::cli::parse_command(&line, None).expect(command);
        assert!(parsed.is_ok(), "{command}: {parsed:?}");
    }
    assert!(found >= 2, "the skill shows its commands");
    assert!(skill.contains("rusterm wt new "));
    assert!(skill.contains("--effort <level>"));
}

/// The built program, as it is typed in a shell of the repository.
fn program(world: &World, args: &[&str]) -> Command {
    let env = world.env();
    let mut command = Command::new(&env.exe);
    command
        .args(args)
        .current_dir(&world.main)
        .alone()
        .env("PATH", "/usr/bin:/bin")
        .env("TMPDIR", &env.temp)
        .env("RUSTERM_SOCKET", &world.app.socket)
        .envs(env.git_env)
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)));
    command
}

#[test]
fn the_program_prints_what_it_made_and_why_it_could_not() {
    let world = World::new();
    let out = program(&world, &["wt", "new", "fix", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let made: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(made["branch"], "fix");
    assert_eq!(made["session_id"], 7);

    let again = program(&world, &["wt", "new", "fix"]).output().unwrap();
    assert_eq!(again.status.code(), Some(1));
    let said = String::from_utf8_lossy(&again.stderr);
    assert!(said.starts_with("rusterm wt new: "), "{said}");
    assert!(said.contains("already exists"), "{said}");

    let other = program(&world, &["wt", "new", "more"]).output().unwrap();
    assert!(other.status.success(), "{other:?}");
    let said = String::from_utf8_lossy(&other.stdout);
    assert!(
        said.starts_with("Started claude in a new worktree."),
        "{said}"
    );

    let gone = world.dir.join("gone");
    let late = program(&world, &["wt", "exec", gone.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(late.status.code(), Some(1));
}

/// The app may have opened the tab all the same (#354).
#[test]
fn without_an_answer_about_the_tab_nobody_knows() {
    let world = World::new();
    world.app.set(|s| s.lost = true);
    let out = program(&world, &["wt", "new", "fix", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let said: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(said["outcome"], "unknown");
    let error = said["error"].as_str().unwrap();
    let place = world.dir.join("repo/main-wt/fix");
    for part in [
        "Left in place",
        place.to_str().unwrap(),
        "branch fix",
        "maybe a tab, with or without claude",
        "`rusterm tab list`",
    ] {
        assert!(error.contains(part), "no {part}: {error}");
    }
    assert!(!error.contains("no tab"), "{error}");
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(text.starts_with("rusterm wt new: "), "{text}");
    assert!(text.contains(error), "{text}");

    let out = program(&world, &["wt", "new", "fix", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "it exists now: {out:?}");
    assert!(out.stdout.is_empty(), "as before: {out:?}");
}

#[test]
fn the_mcp_tool_says_whether_it_is_known() {
    let world = World::new();
    world.app.set(|s| s.lost = true);
    let mut child = program(&world, &["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for id in 0..2 {
        let call = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "rusterm_new_worktree", "arguments": {"name": "fix"}}});
        writeln!(stdin, "{call}").unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let outcomes: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .map(|answer| answer["result"]["structuredContent"]["outcome"].clone())
        .collect();
    // The second time the folder is there.
    assert_eq!(outcomes, ["unknown", "not_done"]);
}

#[test]
fn the_mcp_tool_makes_the_same() {
    let world = World::new();
    let mut child = program(&world, &["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for (id, arguments) in [json!({"name": "fix"}), json!({"name": "fix"}), json!(1)]
        .into_iter()
        .enumerate()
    {
        let call = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "rusterm_new_worktree", "arguments": arguments}});
        writeln!(stdin, "{call}").unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let answers: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(answers[0]["result"]["isError"], false, "{answers:?}");
    let text = answers[0]["result"]["content"][0]["text"].as_str().unwrap();
    let made: Value = serde_json::from_str(text).unwrap();
    assert_eq!(made["branch"], "fix");
    assert_eq!(answers[1]["result"]["isError"], true);
    assert!(answers[2].to_string().contains("must be a JSON object"));
}

#[test]
fn a_bad_session_name_task_file_or_destination_makes_nothing() {
    let world = World::new();
    let mut named = request("fix");
    named.session_name = Some("two\nlines".into());
    assert!(world.run(&named).unwrap_err().contains("session name"));

    let mut from_folder = request("fix");
    from_folder.prompt_file = Some(world.dir.0.clone());
    assert!(world.run(&from_folder).unwrap_err().contains("not a file"));

    let long = world.dir.join("long");
    fs::write(&long, "a ".repeat(200_000)).unwrap();
    let mut from_long = request("fix");
    from_long.prompt_file = Some(long);
    assert!(world.run(&from_long).unwrap_err().contains("KiB"));
    world.nothing_made();

    let elsewhere = world.dir.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    symlink(&elsewhere, world.dir.join("repo/main-wt")).unwrap();
    assert!(world.run(&request("fix")).unwrap_err().contains("symlink"));
    assert_eq!(fs::read_dir(elsewhere).unwrap().count(), 0);
    assert_eq!(world.branches(), "main");
}

#[test]
fn workspaces_of_one_name_are_told_to_the_app_by_their_number() {
    let world = World::new();
    let first = workspace("ws", &world.main, "grouped");
    let mut second = first.clone();
    second["index"] = json!(1);
    second["selected"] = json!(false);
    world.app.set(|s| s.workspaces = vec![first, second]);
    world.run(&request("fix")).expect("started");
    assert_eq!(world.app.opened().unwrap()["workspace"], 0);
}

/// A request for an `agy` (#413).
fn agy(name: &str) -> Request {
    Request {
        agent: Some("agy".into()),
        ..request(name)
    }
}

#[test]
fn agy_gets_its_model_effort_and_task_as_one_word_each() {
    let world = World::new();
    let mut asked = agy("fix");
    asked.model = Some("some-model".into());
    asked.effort = Some("xhigh".into());
    let task = "-n \"two\" 'words'\n$HOME `x`";
    asked.prompt = Some(task.into());
    let made = world.run(&asked).expect("started");
    assert_eq!(
        world.args(),
        [
            // What was measured: no shared server, so the tab's own environment.
            "--no-server".to_owned(),
            "--model=some-model".to_owned(),
            "--effort=xhigh".to_owned(),
            format!("--prompt-interactive={task}"),
        ]
    );
    let program = fs::read_to_string(world.dir.join("out/program")).unwrap();
    assert!(program.ends_with("/agy"), "{program}");
    assert_eq!(made.agent, "agy");
}

/// (#422) The text is in the system prompt here, so the hook must not give it
/// a second time. `agy` gets it by the hook, which `wt exec` brings in.
#[test]
fn each_agent_of_new_work_gets_the_text_once() {
    let marked = ("RUSTERM_START_HOOK".to_owned(), "7".to_owned());
    let hook = (
        "RUSTERM_AGENT_ARGS".to_owned(),
        r#"{"agy":{"args":["--add-dir","/a b"]}}"#.to_owned(),
    );
    let claude = World::new();
    claude
        .app
        .set(|s| s.tab_env = vec![marked.clone(), hook.clone()]);
    claude.run(&request("fix")).expect("started");
    let args = claude.args();
    assert_eq!(args[1], "--append-system-prompt");
    assert_eq!(args.len(), 3, "{args:?}");
    let mark = fs::read_to_string(claude.dir.join("out/mark")).unwrap();
    assert_eq!(mark, "unset");

    let other = World::new();
    other
        .app
        .set(|s| s.tab_env = vec![marked.clone(), hook.clone()]);
    other.run(&agy("fix")).expect("started");
    assert_eq!(other.args(), ["--add-dir", "/a b", "--no-server"]);

    let off = World::new();
    off.app.set(|s| {
        s.tab_env = vec![hook.clone(), ("RUSTERM_AGENT_CONTEXT".into(), "0".into())];
    });
    off.run(&agy("fix")).expect("started");
    assert_eq!(off.args(), ["--no-server"]);
}

#[test]
fn agy_without_a_task_gets_no_argument_and_no_brief_of_claude() {
    let world = World::new();
    world
        .app
        .set(|s| s.tab_env = vec![("RUSTERM_CLAUDE_SETTINGS".into(), "{}".into())]);
    world.run(&agy("fix")).expect("started");
    assert_eq!(world.args(), ["--no-server"]);
}

#[test]
fn a_task_of_one_word_is_a_task_for_agy() {
    let world = World::new();
    let mut asked = agy("fix");
    asked.prompt = Some("mcp".into());
    world.run(&asked).expect("started");
    assert_eq!(world.args(), ["--no-server", "--prompt-interactive=mcp"]);
}

/// (#471) A name belongs to the pane, whatever runs in it.
#[test]
fn an_agy_tab_is_named_as_a_claude_tab_is() {
    let world = World::new();
    let made = world.run(&agy("fix")).expect("started");
    assert_eq!(made.session_name, "ws:fix");
    assert_eq!(world.app.opened().unwrap()["session_name"], "ws:fix");
    assert_eq!(made.json()["session_name"], "ws:fix");
    // `agy` itself has no name for a session.
    assert_eq!(world.args(), ["--no-server"]);

    let other = World::new();
    let mut named = agy("fix");
    named.session_name = Some("-x".into());
    assert_eq!(other.run(&named).expect("started").session_name, "-x");
    assert_eq!(other.app.opened().unwrap()["session_name"], "-x");
}

#[test]
fn an_older_window_leaves_an_agy_tab_without_a_name() {
    let world = World::new();
    world.app.set(|s| s.older = true);
    assert_eq!(world.run(&agy("fix")).expect("started").session_name, "");
}

#[test]
fn the_tab_of_a_claude_gets_the_name_that_claude_gets() {
    let world = World::new();
    world.run(&request("fix")).expect("started");
    assert_eq!(world.app.opened().unwrap()["session_name"], "ws:fix");
    assert_eq!(world.args()[0], "--name=ws:fix");
}

#[test]
fn what_agy_does_not_have_makes_nothing() {
    let world = World::new();
    let mut effort = agy("fix");
    effort.effort = Some("huge".into());
    let error = world.run(&effort).unwrap_err();
    assert!(error.contains("low, medium"), "{error}");
    world.nothing_made();
}

#[test]
fn both_agents_take_the_same_levels_and_not_none() {
    let world = World::new();
    for mut asked in [request("fix"), agy("fix")] {
        asked.effort = Some("none".into());
        assert!(world.run(&asked).unwrap_err().contains("effort"));
    }
    world.nothing_made();
}

#[test]
fn an_agy_that_waits_at_a_question_is_said_to_wait() {
    let world = World::new();
    // Its first report is about the sign-in, also when it is signed in.
    world.app.set(|s| {
        s.program = "agy".into();
        s.states = vec!["waiting", "idle", "waiting"];
    });
    let mut env = world.env();
    env.settle = Duration::from_millis(600);
    let made = new_work::run(&agy("fix"), &env).expect("started");
    assert!(made.text().contains("waits for you"), "{}", made.text());
    assert_eq!(made.json()["waits_for_user"], true);
}

#[test]
fn an_agy_that_works_ends_the_wait_at_once() {
    let world = World::new();
    world.app.set(|s| {
        s.program = "agy".into();
        s.states = vec!["waiting", "running"];
    });
    let mut env = world.env();
    env.settle = Duration::from_secs(60);
    let began = Instant::now();
    let made = new_work::run(&agy("fix"), &env).expect("started");
    assert!(began.elapsed() < Duration::from_secs(15));
    assert_eq!(made.json().get("waits_for_user"), None);
}

#[test]
fn an_agy_that_is_not_installed_is_named() {
    let world = World::new();
    fs::remove_file(world.dir.join("bin/agy")).unwrap();
    let error = new_work::run(&agy("fix"), &world.env()).unwrap_err();
    assert!(error.contains("agy is not installed"), "{error}");
}

#[test]
fn the_tool_and_the_command_take_agy() {
    let args: Map<String, Value> =
        serde_json::from_value(json!({"name": "fix", "agent": "agy"})).unwrap();
    let taken = new_work::request_from_tool(&args).unwrap();
    assert_eq!(taken.agent.as_deref(), Some("agy"));
    assert_eq!(&new_work::AGENTS[..], ["claude", "agy", "codex"]);
    let mut out = Vec::new();
    let mut err = Vec::new();
    let line = words(&["rusterm", "help", "wt"]);
    rusterm::cli::run_with_io(&line, Path::new("/nonexistent"), None, &mut out, &mut err);
    let usage = String::from_utf8(out).unwrap();
    assert!(usage.contains("[--agent claude|agy|codex]"), "{usage}");
}

/// A `rusterm mcp` that runs since before #413 writes only the arguments, and
/// the tab starts the new program.
#[test]
fn a_launch_folder_without_an_agent_starts_claude() {
    let world = World::new();
    let launch = world.dir.join("launch");
    fs::create_dir_all(&launch).unwrap();
    fs::write(launch.join("launch.json"), r#"["--name=ws:fix"]"#).unwrap();
    let bin = world.dir.join("bin");
    let status = program(&world, &["wt", "exec", launch.to_str().unwrap()])
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("OUT", world.dir.join("out"))
        .env("RUSTERM_AGENT_CONTEXT", "0")
        .status()
        .expect("runs");
    assert!(status.success(), "{status}");
    assert_eq!(world.args(), ["--name=ws:fix"]);
}

#[test]
fn a_launch_folder_with_an_unknown_agent_starts_nothing() {
    let world = World::new();
    let launch = world.dir.join("launch");
    fs::create_dir_all(&launch).unwrap();
    fs::write(launch.join("launch.json"), "[]").unwrap();
    fs::write(launch.join("agent"), "other").unwrap();
    let status = program(&world, &["wt", "exec", launch.to_str().unwrap()])
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", world.dir.join("bin").display()),
        )
        .status()
        .expect("runs");
    assert_eq!(status.code(), Some(1));
    assert!(!world.dir.join("out/args").exists());
    // The caller is told at once, and what was written.
    let told = fs::read_to_string(launch.join("status")).expect("a status");
    assert!(
        told.starts_with("error ") && told.contains("\"other\""),
        "{told}"
    );
}

fn agy_app(world: &World, states: Vec<&'static str>) {
    world.app.set(|s| {
        s.program = "agy".into();
        s.states = states;
    });
}

#[test]
fn an_agy_is_waited_for_longer_than_the_settle_time() {
    let world = World::new();
    // About 2.5 s of questions: past one settle time, before three.
    let mut states = vec!["waiting"; 25];
    states.push("running");
    agy_app(&world, states);
    let mut env = world.env();
    env.settle = Duration::from_secs(2);
    let made = new_work::run(&agy("fix"), &env).expect("started");
    assert_eq!(made.json().get("waits_for_user"), None, "{}", made.text());
}

#[test]
fn an_agy_that_is_done_ends_the_wait_at_once() {
    let world = World::new();
    agy_app(&world, vec!["waiting", "done"]);
    let mut env = world.env();
    env.settle = Duration::from_secs(60);
    let began = Instant::now();
    let made = new_work::run(&agy("fix"), &env).expect("started");
    assert!(began.elapsed() < Duration::from_secs(15));
    assert_eq!(made.json().get("waits_for_user"), None);
}

#[test]
fn an_agy_that_still_waits_at_the_time_limit_is_said_to_wait() {
    let world = World::new();
    agy_app(&world, vec!["waiting"]);
    let mut env = world.env();
    env.settle = Duration::from_secs(60);
    env.launch_limit = Duration::from_secs(3);
    let made = new_work::run(&agy("fix"), &env).expect("started");
    assert_eq!(made.json()["waits_for_user"], true);
}

#[test]
fn an_agy_that_reports_a_failure_is_said_to_have_failed() {
    let world = World::new();
    agy_app(&world, vec!["failed"]);
    let mut env = world.env();
    env.settle = Duration::from_secs(60);
    let began = Instant::now();
    let error = new_work::run(&agy("fix"), &env).expect_err("failed");
    assert!(began.elapsed() < Duration::from_secs(15));
    assert!(error.contains("agy reported a failure"), "{error}");
    let still = "It may still run in the tab; read the tab before you start the work again.";
    assert!(error.contains(still), "{error}");
    assert!(
        error.contains("#7") && error.contains("branch fix"),
        "{error}"
    );
    assert!(world.dir.join("repo/main-wt/fix").is_dir());
}

/// The sign-in source of a tab names a launcher for `claude`, never for `agy`.
#[test]
fn a_tab_with_its_own_sign_in_still_starts_agy() {
    let world = World::new();
    let launcher = world.dir.join("launcher");
    script(&launcher, STAYS);
    world.app.set(|s| {
        s.tab_env = vec![
            ("RUSTERM_AUTH_SOURCE".into(), "other".into()),
            ("RUSTERM_CLAUDE".into(), launcher.display().to_string()),
        ]
    });
    world.run(&agy("fix")).expect("started");
    world.args();
    let program = fs::read_to_string(world.dir.join("out/program")).unwrap();
    assert!(program.ends_with("/agy"), "{program}");
}

/// A request for a `codex` (#440).
fn codex(name: &str) -> Request {
    Request {
        agent: Some("codex".into()),
        ..request(name)
    }
}

fn codex_app(world: &World, states: Vec<&'static str>) {
    world.app.set(|s| {
        s.program = "codex".into();
        s.states = states;
    });
}

#[test]
fn codex_gets_no_daemon_model_and_task_after_double_dash() {
    let world = World::new();
    let marker = world.dir.join("ran");
    let task = format!(
        "-p it's \"two\" $HOME `touch {m}` $(touch {m}); touch {m}\nsecond line\t\\ 漢字 ",
        m = marker.display()
    );
    let mut asked = codex("fix");
    asked.model = Some("gpt-5".into());
    asked.prompt = Some(task.clone());
    asked.background = true;
    let made = world.run(&asked).expect("started");
    assert_eq!(
        world.args(),
        [
            "--no-daemon".to_owned(),
            "--model=gpt-5".to_owned(),
            "--".to_owned(),
            task,
        ]
    );
    assert!(!marker.exists());
    let program = fs::read_to_string(world.dir.join("out/program")).unwrap();
    assert!(program.ends_with("/codex"), "{program}");
    assert_eq!(made.agent, "codex");
    let line = world.app.opened().unwrap()["cmd"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!line.contains("second line") && line.len() < 512, "{line}");
}

#[test]
fn codex_long_prompt_from_file_arrives_once() {
    let world = World::new();
    let task = "word $x 'y'\n".repeat(16_000);
    assert!(task.len() > 180_000);
    let file = world.dir.join("task.md");
    fs::write(&file, &task).unwrap();
    let mut asked = codex("fix");
    asked.prompt_file = Some(file);
    world.run(&asked).expect("started");
    assert_eq!(
        world.args(),
        ["--no-daemon".to_owned(), "--".to_owned(), task]
    );
}

#[test]
fn codex_single_word_and_subcommand_prompts_stay_prompts() {
    for prompt in ["resume", "fork", "-p"] {
        let world = World::new();
        let mut asked = codex("fix");
        asked.prompt = Some(prompt.into());
        world.run(&asked).expect("started");
        assert_eq!(
            world.args(),
            ["--no-daemon".to_owned(), "--".to_owned(), prompt.to_owned()],
            "{prompt}"
        );
    }
}

#[test]
fn codex_without_task_gets_only_no_daemon_and_no_claude_or_agy_args() {
    let world = World::new();
    let launcher = world.dir.join("launcher");
    script(&launcher, STAYS);
    world.app.set(|s| {
        s.tab_env = vec![
            ("RUSTERM_AUTH_SOURCE".into(), "oauth".into()),
            ("RUSTERM_CLAUDE".into(), launcher.display().to_string()),
            ("RUSTERM_CLAUDE_SETTINGS".into(), "{}".into()),
            ("RUSTERM_START_HOOK".into(), "7".into()),
            (
                "RUSTERM_AGENT_ARGS".into(),
                r#"{"agy":{"args":["--add-dir","/a b"]}}"#.into(),
            ),
        ];
    });
    world.run(&codex("fix")).expect("started");
    assert_eq!(world.args(), ["--no-daemon"]);
    let program = fs::read_to_string(world.dir.join("out/program")).unwrap();
    assert!(program.ends_with("/codex"), "{program}");

    let off = World::new();
    off.app
        .set(|s| s.tab_env = vec![("RUSTERM_AGENT_CONTEXT".into(), "0".into())]);
    off.run(&codex("fix")).expect("started");
    assert_eq!(off.args(), ["--no-daemon"]);
}

#[test]
fn codex_maps_effort_to_config_flag_with_unified_rule() {
    let world = World::new();
    script(
        &world.dir.join("bin/codex"),
        &format!(
            "if [ \"$1\" = \"debug\" ] && [ \"$2\" = \"models\" ]; then\n\
             printf '%s' '{{\"models\":[{{\"slug\":\"gpt-6.3-astra\",\"display_name\":\"Astra\",\"supported_reasoning_levels\":[{{\"effort\":\"low\"}},{{\"effort\":\"medium\"}},{{\"effort\":\"persistent\"}}]}},{{\"slug\":\"gpt-5\",\"display_name\":\"GPT-5\",\"supported_reasoning_levels\":[{{\"effort\":\"low\"}},{{\"effort\":\"high\"}}]}}]}}'\n\
             exit 0\nfi\n{STAYS}"
        ),
    );
    world.app.set(|s| {
        s.program = "codex".into();
        s.states = vec!["running"];
    });
    let mut asked = codex("fix");
    asked.model = Some("gpt-6.3-astra".into());
    asked.effort = Some("persistent".into());
    let started = world.run(&asked).expect("supported persistent allowed");
    assert_eq!(
        world.args(),
        [
            "--no-daemon",
            "--model=gpt-6.3-astra",
            "-c",
            "model_reasoning_effort=persistent",
        ]
    );
    assert!(started.warnings.is_empty(), "{:?}", started.warnings);

    // Fresh list refuses unsupported effort and names the program.
    let mut bad = codex("fix-two");
    bad.model = Some("gpt-5".into());
    bad.effort = Some("persistent".into());
    let error = world
        .run(&bad)
        .expect_err("fresh list lacks persistent on gpt-5");
    assert!(
        error.contains("persistent") && error.contains("low") && error.contains("codex"),
        "{error}"
    );

    // Without --model, a valid lowercase effort is allowed with a "not verified" warning.
    let no_model_world = World::new();
    no_model_world.app.set(|s| {
        s.program = "codex".into();
        s.states = vec!["running"];
    });
    let mut no_model = codex("fix");
    no_model.effort = Some("persistent".into());
    let made = no_model_world
        .run(&no_model)
        .expect("effort without model allowed with warning");
    assert!(
        made.warnings.iter().any(|w| w.contains("not verified")),
        "{:?}",
        made.warnings
    );
    assert!(
        !made.text().contains("warning:"),
        "plain text must not duplicate warnings printed to stderr: {}",
        made.text()
    );
}

/// Invalid `codex --effort` is refused before invoking `git` or any app RPC.
#[test]
fn codex_refuses_invalid_effort_before_calling_git_or_rpc() {
    let world = World::new();
    let fake_bin = world.dir.join("fake-git-bin");
    let marker = world.dir.join("git-called");
    script(
        &fake_bin.join("git"),
        &format!("printf called > '{}'\nexit 99", marker.display()),
    );
    let out = program(
        &world,
        &["wt", "new", "fix", "--agent", "codex", "--effort", "Medium"],
    )
    .env("PATH", &fake_bin)
    .output()
    .expect("runs");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("effort"), "{stderr}");
    assert!(
        !marker.exists(),
        "git must not be invoked before refusing invalid --effort for codex"
    );
    assert!(world.app.methods().is_empty(), "{:?}", world.app.methods());
    world.nothing_made();
}

#[test]
fn a_codex_tab_is_named_as_a_claude_tab_is() {
    let world = World::new();
    let made = world.run(&codex("fix")).expect("started");
    assert_eq!(made.session_name, "ws:fix");
    assert_eq!(world.app.opened().unwrap()["session_name"], "ws:fix");
    assert_eq!(made.json()["session_name"], "ws:fix");
    assert_eq!(world.args(), ["--no-daemon"]);

    let other = World::new();
    let mut named = codex("fix");
    named.session_name = Some("-x".into());
    assert_eq!(other.run(&named).expect("started").session_name, "-x");
    assert_eq!(other.app.opened().unwrap()["session_name"], "-x");

    let older = World::new();
    older.app.set(|s| s.older = true);
    assert_eq!(older.run(&codex("fix")).expect("started").session_name, "");
}

#[test]
fn a_codex_that_waits_at_a_trust_prompt_is_said_to_wait_without_answering() {
    let world = World::new();
    codex_app(&world, vec!["idle", "waiting"]);
    let mut env = world.env();
    env.settle = Duration::from_millis(600);
    let made = new_work::run(&codex("fix"), &env).expect("started");
    assert!(made.waits);
    assert!(made.text().contains("waits for you"), "{}", made.text());
    assert_eq!(made.json()["waits_for_user"], true);
    let methods = world.app.methods();
    assert!(
        !methods.iter().any(|m| m == "tab.send" || m == "msg.send"),
        "Rusterm never answers a trust prompt: {methods:?}"
    );
}

#[test]
fn a_codex_that_works_or_is_done_ends_the_wait_at_once() {
    for end in ["running", "done"] {
        let world = World::new();
        codex_app(&world, vec!["waiting", end]);
        let mut env = world.env();
        env.settle = Duration::from_secs(60);
        let began = Instant::now();
        let made = new_work::run(&codex("fix"), &env).expect("started");
        assert!(began.elapsed() < Duration::from_secs(15), "{end}");
        assert_eq!(made.json().get("waits_for_user"), None, "{end}");
    }
}

#[test]
fn a_codex_that_reports_a_failure_is_said_to_have_failed() {
    let world = World::new();
    codex_app(&world, vec!["failed"]);
    let mut env = world.env();
    env.settle = Duration::from_secs(60);
    let began = Instant::now();
    let error = new_work::run(&codex("fix"), &env).expect_err("failed");
    assert!(began.elapsed() < Duration::from_secs(15));
    assert!(error.contains("codex reported a failure"), "{error}");
    let still = "It may still run in the tab; read the tab before you start the work again.";
    assert!(error.contains(still), "{error}");
    assert!(
        error.contains("#7") && error.contains("branch fix"),
        "{error}"
    );
    assert!(world.dir.join("repo/main-wt/fix").is_dir());
}

#[test]
fn a_codex_that_is_not_installed_or_exits_at_once_is_an_error() {
    let world = World::new();
    fs::remove_file(world.dir.join("bin/codex")).unwrap();
    let error = new_work::run(&codex("fix"), &world.env()).unwrap_err();
    assert!(error.contains("codex is not installed"), "{error}");
    assert!(
        error.contains("#7") && error.contains("branch fix"),
        "{error}"
    );

    let exits = World::new();
    script(&exits.dir.join("bin/codex"), "exit 2");
    let mut env = exits.env();
    env.settle = Duration::from_secs(3);
    let error = new_work::run(&codex("fix"), &env).unwrap_err();
    assert!(error.contains("codex ended"), "{error}");
    assert!(
        error.contains("#7") && error.contains("branch fix"),
        "{error}"
    );
}

#[test]
fn the_tool_cli_help_and_skill_take_codex() {
    let args: Map<String, Value> = serde_json::from_value(json!({
        "name": "fix",
        "agent": "codex",
        "model": "gpt-5",
        "prompt": "do it"
    }))
    .unwrap();
    let taken = new_work::request_from_tool(&args).unwrap();
    assert_eq!(taken.agent.as_deref(), Some("codex"));
    assert_eq!(taken.model.as_deref(), Some("gpt-5"));
    assert_eq!(taken.prompt.as_deref(), Some("do it"));

    let tools = rusterm::mcp::tool_definitions();
    let tool = tools
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == new_work::TOOL)
        .expect("the tool is listed");
    assert_eq!(
        tool["inputSchema"]["properties"]["agent"]["enum"],
        json!(["claude", "agy", "codex"])
    );
    let desc = tool["description"].as_str().unwrap().to_lowercase();
    assert!(desc.contains("codex"), "{desc}");

    let mut out = Vec::new();
    let mut err = Vec::new();
    let line = words(&["rusterm", "help", "agent"]);
    rusterm::cli::run_with_io(&line, Path::new("/nonexistent"), None, &mut out, &mut err);
    let guide = String::from_utf8(out).unwrap();
    assert!(guide.contains("--agent claude|agy|codex"), "{guide}");

    let skill = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin/skills/new-wt/SKILL.md"),
    )
    .expect("the skill");
    assert!(skill.contains("codex"), "{skill}");
}

/// (#444) Codex and `agy` do not auto-discover Claude Code's plugin skills;
/// `rusterm help wt` exposes the embedded `SKILL.md` offline (no window, no
/// agent settings) with explicit `--agent` examples and no `--effort` on codex.
#[test]
fn help_wt_exposes_embedded_skill_offline_for_all_agents() {
    let raw_skill = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin/skills/new-wt/SKILL.md"),
    )
    .expect("SKILL.md");
    let body = raw_skill
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .expect("YAML frontmatter")
        .1
        .trim();

    let mut out = Vec::new();
    let mut err = Vec::new();
    let line = words(&["rusterm", "help", "wt"]);
    let code =
        rusterm::cli::run_with_io(&line, Path::new("/nonexistent"), None, &mut out, &mut err);
    assert_eq!(code, Some(0));
    let help = String::from_utf8(out).unwrap();
    assert!(
        help.contains(body),
        "`rusterm help wt` must include the embedded SKILL.md body"
    );

    // Explicit `--agent` examples for all three agents, including codex `--effort`.
    assert!(body.contains("--agent claude"), "{body}");
    assert!(body.contains("--agent agy"), "{body}");
    let codex_line = body
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("rusterm wt new ") && line.contains("--agent codex"))
        .expect("SKILL.md must include an explicit `rusterm wt new ... --agent codex` example");
    assert!(
        codex_line.contains("--effort"),
        "codex example should include --effort: {codex_line}"
    );
    let lower = body.to_lowercase();
    assert!(
        lower.contains("authorized") || lower.contains("requested"),
        "SKILL.md must require authorization: {body}"
    );
}

#[test]
fn wt_exec_starts_codex_once_and_never_falls_back_to_claude_after_cleanup() {
    let world = World::new();
    let launch = world.dir.join("launch");
    fs::create_dir_all(&launch).unwrap();
    fs::write(launch.join("agent"), "codex").unwrap();
    fs::write(
        launch.join("launch.json"),
        r#"["--no-daemon","--","resume"]"#,
    )
    .unwrap();
    let bin = world.dir.join("bin");
    let status = program(&world, &["wt", "exec", launch.to_str().unwrap()])
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("OUT", world.dir.join("out"))
        .status()
        .expect("runs");
    assert!(status.success(), "{status}");
    assert_eq!(world.args(), ["--no-daemon", "--", "resume"]);
    let program_ran = fs::read_to_string(world.dir.join("out/program")).unwrap();
    assert!(program_ran.ends_with("/codex"), "{program_ran}");

    // Second exec after launch.json is consumed starts nothing, even if agent is gone.
    fs::remove_file(world.dir.join("out/args")).unwrap();
    fs::remove_file(world.dir.join("out/program")).unwrap();
    let _ = fs::remove_file(launch.join("agent"));
    let second = program(&world, &["wt", "exec", launch.to_str().unwrap()])
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("OUT", world.dir.join("out"))
        .status()
        .expect("runs");
    assert_eq!(second.code(), Some(1));
    assert!(!world.dir.join("out/program").exists());
}

/// (#441, #444, #422) `wt exec` deduplicates isolation flags listed in
/// `once_flags`, injects start hooks once when integration is on, keeps
/// isolation without hooks when integration is off, and never mistakes a task
/// after `--` for an isolation flag.
#[test]
fn wt_new_agy_and_codex_deduplicate_isolation_and_inject_hook_once() {
    let agent_args = json!({
        "agy": {
            "args": ["--no-server", "--add-dir", "/a b"],
            "once_flags": ["--no-server"],
            "flags": ["--no-server"],
            "values": [],
            "task": false
        },
        "codex": {
            "args": ["--no-daemon"],
            "once_flags": ["--no-daemon"],
            "more": {
                "args": ["-c", "hooks.SessionStart=[{hooks=[{type=\"command\",command=\"sh '/a b/start' codex\"}]}]"],
                "unless": ["hooks"]
            },
            "flags": ["--no-daemon"],
            "values": ["-c"],
            "task": true
        }
    })
    .to_string();

    // agy: integration ON -> `--add-dir` once, `--no-server` once (not duplicated).
    let agy_on = World::new();
    agy_on.app.set(|s| {
        s.tab_env = vec![("RUSTERM_AGENT_ARGS".into(), agent_args.clone())];
    });
    let mut agy_req = agy("fix");
    agy_req.prompt = Some("--no-server".into());
    agy_on.run(&agy_req).expect("started");
    assert_eq!(
        agy_on.args(),
        [
            "--add-dir",
            "/a b",
            "--no-server",
            "--prompt-interactive=--no-server",
        ]
    );

    // agy: integration OFF -> keeps `--no-server`, no `--add-dir`.
    let agy_off = World::new();
    agy_off.app.set(|s| {
        s.tab_env = vec![
            ("RUSTERM_AGENT_ARGS".into(), agent_args.clone()),
            ("RUSTERM_AGENT_CONTEXT".into(), "0".into()),
        ];
    });
    agy_off.run(&agy("fix")).expect("started");
    assert_eq!(agy_off.args(), ["--no-server"]);

    // codex: integration ON -> `-c hooks.SessionStart=...` once, `--no-daemon` once,
    // task `--no-daemon` after `--` preserved intact.
    let codex_on = World::new();
    codex_on.app.set(|s| {
        s.tab_env = vec![("RUSTERM_AGENT_ARGS".into(), agent_args.clone())];
    });
    let mut codex_req = codex("fix");
    codex_req.model = Some("gpt-5".into());
    codex_req.prompt = Some("--no-daemon".into());
    codex_on.run(&codex_req).expect("started");
    assert_eq!(
        codex_on.args(),
        [
            "-c",
            "hooks.SessionStart=[{hooks=[{type=\"command\",command=\"sh '/a b/start' codex\"}]}]",
            "--no-daemon",
            "--model=gpt-5",
            "--",
            "--no-daemon",
        ]
    );

    // codex: integration OFF -> keeps `--no-daemon`, no `-c` hook.
    let codex_off = World::new();
    codex_off.app.set(|s| {
        s.tab_env = vec![
            ("RUSTERM_AGENT_ARGS".into(), agent_args.clone()),
            ("RUSTERM_AGENT_CONTEXT".into(), "0".into()),
        ];
    });
    codex_off.run(&codex_req).expect("started");
    assert_eq!(
        codex_off.args(),
        ["--no-daemon", "--model=gpt-5", "--", "--no-daemon"]
    );

    // wt exec directly with task `--no-daemon` only after `--`: must NOT treat
    // the task after `--` as an existing `--no-daemon` flag.
    let world = World::new();
    let launch = world.dir.join("launch-task");
    fs::create_dir_all(&launch).unwrap();
    fs::write(launch.join("agent"), "codex").unwrap();
    fs::write(launch.join("launch.json"), r#"["--","--no-daemon"]"#).unwrap();
    let bin = world.dir.join("bin");
    let status = program(&world, &["wt", "exec", launch.to_str().unwrap()])
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("OUT", world.dir.join("out"))
        .env("RUSTERM_AGENT_ARGS", &agent_args)
        .status()
        .expect("runs");
    assert!(status.success(), "{status}");
    assert_eq!(
        world.args(),
        [
            "--no-daemon",
            "-c",
            "hooks.SessionStart=[{hooks=[{type=\"command\",command=\"sh '/a b/start' codex\"}]}]",
            "--",
            "--no-daemon",
        ]
    );
}

/// (#494) `rusterm tab open --cwd <dir> --agent claude|agy|codex` starts each
/// agent in an existing plain folder or linked worktree without calling `git`.
#[test]
fn tab_open_agent_starts_all_three_in_plain_and_worktree_dirs_without_calling_git() {
    let agent_args = json!({
        "agy": {
            "args": ["--no-server", "--add-dir", "/a b"],
            "once_flags": ["--no-server"],
            "flags": ["--no-server"],
            "values": [],
            "task": false
        },
        "codex": {
            "args": ["--no-daemon"],
            "once_flags": ["--no-daemon"],
            "more": {
                "args": ["-c", "hooks.SessionStart=[{hooks=[{type=\"command\",command=\"sh '/a b/start' codex\"}]}]"],
                "unless": ["hooks"]
            },
            "flags": ["--no-daemon"],
            "values": ["-c"],
            "task": true
        }
    })
    .to_string();

    for (agent, expected_prefix) in [
        ("claude", vec!["--name=existing-pane", "--append-system-prompt"]),
        ("agy", vec!["--add-dir", "/a b", "--no-server"]),
        (
            "codex",
            vec![
                "-c",
                "hooks.SessionStart=[{hooks=[{type=\"command\",command=\"sh '/a b/start' codex\"}]}]",
                "--no-daemon",
            ],
        ),
    ] {
        let world = World::new();
        let plain = world.dir.join("plain-folder");
        fs::create_dir_all(&plain).unwrap();
        let fake_git = world.dir.join("fake-git");
        let git_marker = world.dir.join("git-called");
        script(
            &fake_git.join("git"),
            &format!("printf called > '{}'\nexit 99", git_marker.display()),
        );
        world.app.set(|s| {
            s.program = agent.into();
            s.states = vec!["running"];
            s.tab_env = vec![("RUSTERM_AGENT_ARGS".into(), agent_args.clone())];
        });
        let out = program(
            &world,
            &[
                "tab",
                "open",
                "--cwd",
                plain.to_str().unwrap(),
                "--agent",
                agent,
                "--ws",
                "ws",
                "--auth-source",
                "native",
                "--session-name",
                "existing-pane",
                "--bg",
                "--json",
            ],
        )
        .env("PATH", &fake_git)
        .output()
        .unwrap();
        assert!(out.status.success(), "{agent}: {out:?}");
        assert!(!git_marker.exists(), "{agent} must not invoke git");
        let made: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(made["session_id"], 7);
        assert_eq!(made["workspace"], "ws");
        assert_eq!(made["reused"], false);
        assert_eq!(made["auth_source"], "native");
        assert_eq!(made["session_name"], "existing-pane");
        assert_eq!(made["agent"], agent);
        assert_eq!(made["path"], json!(plain));

        let opened = world.app.opened().expect("tab.open");
        assert_eq!(opened["cwd"], json!(plain));
        assert_eq!(opened["focus"], false);
        assert_eq!(opened["auth_source"], "native");
        assert_eq!(opened["session_name"], "existing-pane");
        assert_eq!(opened.get("reuse_existing"), None);
        assert_eq!(opened.get("worktree"), None);

        let args = world.args();
        assert_eq!(&args[..expected_prefix.len()], expected_prefix.as_slice(), "{agent}: {args:?}");
        let cwd = fs::read_to_string(world.dir.join("out/cwd")).unwrap();
        assert_eq!(Path::new(cwd.trim()), plain);
        let ran = fs::read_to_string(world.dir.join("out/program")).unwrap();
        assert!(ran.ends_with(&format!("/{agent}")), "{ran}");
    }

    // Linked Git worktree with integration OFF (`RUSTERM_AGENT_CONTEXT=0`) and
    // no `--session-name`: `claude` omits `--name`, `codex` keeps `--no-daemon`
    // with no hook, and branch/worktree are untouched.
    let world = World::new();
    let linked = world.dir.join("linked-wt");
    git(
        &world.main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked",
            linked.to_str().unwrap(),
        ],
    );
    let head_before = git(&linked, &["rev-parse", "HEAD"]);
    world.app.set(|s| {
        s.program = "codex".into();
        s.states = vec!["running"];
        s.tab_env = vec![
            ("RUSTERM_AGENT_ARGS".into(), agent_args),
            ("RUSTERM_AGENT_CONTEXT".into(), "0".into()),
        ];
    });
    let out = program(
        &world,
        &[
            "tab",
            "open",
            "--cwd",
            linked.to_str().unwrap(),
            "--agent",
            "codex",
            "--json",
        ],
    )
    .output()
    .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(world.args(), ["--no-daemon"]);
    assert_eq!(git(&linked, &["branch", "--show-current"]), "linked");
    assert_eq!(git(&linked, &["rev-parse", "HEAD"]), head_before);
}

/// (#494) Long and special-character prompts arrive once via `wt exec`.
#[test]
fn tab_open_agent_delivers_long_and_special_prompt_once() {
    let world = World::new();
    let plain = world.dir.join("plain");
    fs::create_dir_all(&plain).unwrap();
    let marker = world.dir.join("ran");
    let task = format!(
        "-p it's \"two\" $HOME `touch {m}`\nsecond line\t\\ 漢字\n",
        m = marker.display()
    ) + &"word 'x'\n".repeat(20_000);
    assert!(task.len() > 180_000);
    let file = world.dir.join("task.md");
    fs::write(&file, &task).unwrap();
    world.app.set(|s| {
        s.program = "codex".into();
        s.states = vec!["running"];
    });
    let out = program(
        &world,
        &[
            "tab",
            "open",
            "--cwd",
            plain.to_str().unwrap(),
            "--agent",
            "codex",
            "--model",
            "gpt-5",
            "--prompt-file",
            file.to_str().unwrap(),
            "--json",
        ],
    )
    .output()
    .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!marker.exists());
    assert_eq!(
        world.args(),
        [
            "--no-daemon".to_owned(),
            "--model=gpt-5".to_owned(),
            "--".to_owned(),
            task,
        ]
    );
    let line = world.app.opened().unwrap()["cmd"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!line.contains("second line") && line.len() < 512, "{line}");
    let left: Vec<_> = fs::read_dir(world.dir.join("tmp")).unwrap().collect();
    assert!(left.is_empty(), "launch dir must be cleaned: {left:?}");
}

/// (#494) Missing/invalid cwd, conflicting flags, and bad options fail before
/// any RPC or side effect.
#[test]
fn tab_open_agent_rejects_missing_or_invalid_cwd_and_conflicts_before_rpc() {
    let world = World::new();
    let plain = world.dir.join("plain");
    fs::create_dir_all(&plain).unwrap();
    let file = world.dir.join("not-a-dir");
    fs::write(&file, "x").unwrap();
    let p = plain.to_str().unwrap();
    let f = file.to_str().unwrap();

    for (args, expected) in [
        (&["tab", "open", "--agent", "codex"][..], "cwd"),
        (&["tab", "open", "--cwd", "", "--agent", "codex"], "cwd"),
        (&["tab", "open", "--cwd", "   ", "--agent", "codex"], "cwd"),
        (
            &[
                "tab",
                "open",
                "--cwd",
                "/nonexistent/rusterm-494",
                "--agent",
                "codex",
            ],
            "cwd",
        ),
        (
            &["tab", "open", "--cwd", f, "--agent", "codex"],
            "directory",
        ),
        (
            &["tab", "open", "--cwd", p, "--agent", "codex", "--cmd", "ls"],
            "--cmd",
        ),
        (
            &["tab", "open", "--cwd", p, "--agent", "codex", "--reuse"],
            "--reuse",
        ),
        (
            &[
                "tab",
                "open",
                "--cwd",
                p,
                "--agent",
                "codex",
                "--worktree",
                "wt",
            ],
            "--worktree",
        ),
        (
            &[
                "tab", "open", "--cwd", p, "--agent", "codex", "--branch", "b",
            ],
            "--branch",
        ),
        (
            &[
                "tab", "open", "--cwd", p, "--agent", "codex", "--base", "main",
            ],
            "--base",
        ),
        (&["tab", "open", "--cwd", p, "--agent", "other"], "codex"),
        (
            &[
                "tab", "open", "--cwd", p, "--agent", "codex", "--effort", "Medium",
            ],
            "effort",
        ),
        (&["tab", "open", "--cwd", p, "--model", "gpt-5"], "--agent"),
        (&["tab", "open", "--cwd", p, "--effort", "low"], "--agent"),
        (&["tab", "open", "--cwd", p, "--prompt", "hi"], "--agent"),
        (
            &[
                "tab",
                "open",
                "--cwd",
                p,
                "--agent",
                "codex",
                "--prompt",
                "a",
                "--prompt-file",
                f,
            ],
            "--prompt-file",
        ),
    ] {
        let out = program(&world, args).output().unwrap();
        assert!(!out.status.success(), "{args:?}: {out:?}");
        let err = String::from_utf8_lossy(&out.stderr).to_lowercase();
        assert!(err.contains(expected), "{args:?}: {err}");
    }
    assert!(world.app.methods().is_empty(), "{:?}", world.app.methods());
}

/// (#494) Waiting, timeout, failure, missing executable, and unknown outcome reporting.
#[test]
fn tab_open_agent_reports_waiting_failure_missing_bin_and_unknown() {
    // Waiting at trust prompt -> waits_for_user: true, no input sent.
    let waiting = World::new();
    let plain = waiting.dir.join("plain");
    fs::create_dir_all(&plain).unwrap();
    codex_app(&waiting, vec!["idle", "waiting"]);
    let mut env = waiting.env();
    env.settle = Duration::from_millis(600);
    let req = new_work::TabOpenRequest {
        cwd: plain.to_str().unwrap().into(),
        agent: Some("codex".into()),
        ..new_work::TabOpenRequest::default()
    };
    let made = new_work::open_in_folder(&req, &env).expect("started");
    assert!(made.waits);
    assert_eq!(made.json()["waits_for_user"], true);
    assert!(made.text().contains("waits for you"), "{}", made.text());
    assert!(
        !waiting
            .app
            .methods()
            .iter()
            .any(|m| m == "tab.send" || m == "msg.send"),
        "{:?}",
        waiting.app.methods()
    );

    // Timeout when tab never runs the line -> error naming tab, launch dir cleaned.
    let timed_out = World::new();
    let plain = timed_out.dir.join("plain");
    fs::create_dir_all(&plain).unwrap();
    timed_out.app.set(|s| s.run_line = false);
    let mut env = timed_out.env();
    env.launch_limit = Duration::from_millis(500);
    let req = new_work::TabOpenRequest {
        cwd: plain.to_str().unwrap().into(),
        agent: Some("codex".into()),
        ..new_work::TabOpenRequest::default()
    };
    let err = new_work::open_in_folder(&req, &env).expect_err("timed out");
    assert!(err.contains("did not start") && err.contains("#7"), "{err}");
    let late_line = timed_out.app.opened().unwrap()["cmd"]
        .as_str()
        .unwrap()
        .to_owned();
    let late = Command::new("/bin/sh")
        .args(["-c", &late_line])
        .alone()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", timed_out.dir.join("bin").display()),
        )
        .env("OUT", timed_out.dir.join("out"))
        .env("HOME", timed_out.dir.join("home"))
        .output()
        .unwrap();
    assert!(!late.status.success());
    assert!(!timed_out.dir.join("out/args").exists());

    // Reported failure -> exit 1 naming tab, folder stays intact.
    let failed = World::new();
    let plain = failed.dir.join("plain");
    fs::create_dir_all(&plain).unwrap();
    codex_app(&failed, vec!["failed"]);
    let out = program(
        &failed,
        &[
            "tab",
            "open",
            "--cwd",
            plain.to_str().unwrap(),
            "--agent",
            "codex",
        ],
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("codex reported a failure") && err.contains("#7"),
        "{err}"
    );
    assert!(plain.is_dir());

    // Missing executable -> exit 1 naming missing binary and tab.
    let missing = World::new();
    let plain = missing.dir.join("plain");
    fs::create_dir_all(&plain).unwrap();
    fs::remove_file(missing.dir.join("bin/codex")).unwrap();
    let out = program(
        &missing,
        &[
            "tab",
            "open",
            "--cwd",
            plain.to_str().unwrap(),
            "--agent",
            "codex",
        ],
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("codex is not installed") && err.contains("#7"),
        "{err}"
    );

    // Lost tab.open -> exit 3 with outcome: unknown.
    let lost = World::new();
    let plain = lost.dir.join("plain");
    fs::create_dir_all(&plain).unwrap();
    lost.app.set(|s| s.lost = true);
    let out = program(
        &lost,
        &[
            "tab",
            "open",
            "--cwd",
            plain.to_str().unwrap(),
            "--agent",
            "codex",
            "--json",
        ],
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let said: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(said["outcome"], "unknown");
}

/// (#494) MCP `rusterm_open_tab` supports `agent` with CLI parity while keeping
/// plain `rusterm_open_tab` unchanged.
#[test]
fn mcp_open_tab_with_agent_matches_cli_and_preserves_plain_open_tab() {
    let tools = rusterm::mcp::tool_definitions();
    let tool = tools
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "rusterm_open_tab")
        .expect("rusterm_open_tab listed");
    let props = &tool["inputSchema"]["properties"];
    assert_eq!(props["agent"]["enum"], json!(["claude", "agy", "codex"]));
    assert!(props["model"].is_object());
    assert_eq!(props["effort"]["type"], "string");
    assert!(props["effort"].get("enum").is_none());
    assert!(props["prompt"].is_object());

    let world = World::new();
    let plain = world.dir.join("plain");
    fs::create_dir_all(&plain).unwrap();
    world.app.set(|s| {
        s.program = "codex".into();
        s.states = vec!["running"];
    });
    let mut child = program(&world, &["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for (id, arguments) in [
        // 0: valid agent launch with integer workspace selector
        json!({
            "workspace": 0,
            "cwd": plain,
            "agent": "codex",
            "model": "gpt-5",
            "prompt": "-p\nline2",
            "session_name": "mcp-ex",
            "focus": false
        }),
        // 1: missing cwd -> not_done
        json!({"agent": "codex"}),
        // 2: conflict with reuse_existing -> not_done
        json!({"cwd": plain, "agent": "codex", "reuse_existing": true}),
        // 3: conflict with cmd -> not_done
        json!({"cwd": plain, "agent": "codex", "cmd": "ls"}),
        // 4: codex + invalid non-lowercase effort -> not_done
        json!({"cwd": plain, "agent": "codex", "effort": "Medium"}),
        // 5: wrong type -> not_done
        json!({"cwd": plain, "agent": 3}),
        // 6: model without agent -> not_done
        json!({"cwd": plain, "model": "gpt-5"}),
        // 7: plain rusterm_open_tab without agent still works
        json!({"cwd": plain, "focus": false}),
    ]
    .into_iter()
    .enumerate()
    {
        let call = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": "rusterm_open_tab", "arguments": arguments}
        });
        writeln!(stdin, "{call}").unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let answers: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(answers.len(), 8, "{answers:?}");
    assert_eq!(answers[0]["result"]["isError"], false, "{:?}", answers[0]);
    let made: Value =
        serde_json::from_str(answers[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(made["session_id"], 7);
    assert_eq!(made["agent"], "codex");
    assert_eq!(made["session_name"], "mcp-ex");
    assert_eq!(
        world.args(),
        ["--no-daemon", "--model=gpt-5", "--", "-p\nline2"]
    );
    for (idx, answer) in answers[1..=6].iter().enumerate() {
        let case = idx + 1;
        assert_eq!(answer["result"]["isError"], true, "case {case}: {answer:?}");
        assert_eq!(
            answer["result"]["structuredContent"]["outcome"], "not_done",
            "case {case}: {answer:?}"
        );
    }
    assert_eq!(answers[7]["result"]["isError"], false, "{:?}", answers[7]);
}

/// (#494) Help, guide, brief and SKILL.md cover both `wt new` and `tab open --agent`.
#[test]
fn help_guide_brief_and_skill_cover_tab_open_agent_and_model_scope() {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let line = words(&["rusterm", "help", "tab"]);
    rusterm::cli::run_with_io(&line, Path::new("/nonexistent"), None, &mut out, &mut err);
    let tab_help = String::from_utf8(out).unwrap();
    assert!(tab_help.contains("--agent claude|agy|codex"), "{tab_help}");

    // Ordinary `tab open` without `--agent` stays a normal RPC.
    let parsed = rusterm::cli::parse_command(
        &words(&[
            "rusterm", "tab", "open", "--cwd", "/tmp", "--cmd", "echo hi", "--reuse", "--bg",
            "--json",
        ]),
        None,
    )
    .unwrap()
    .unwrap();
    assert!(matches!(parsed, rusterm::cli::Command::Rpc(_)));

    let skill = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin/skills/new-wt/SKILL.md"),
    )
    .expect("SKILL.md");
    let lower = skill.to_lowercase();
    assert!(
        lower.contains("optional") || lower.contains("omit"),
        "SKILL.md should state model/effort are optional: {skill}"
    );
    assert!(
        lower.contains("pick one") || lower.contains("one of"),
        "SKILL.md should state to run one of the three examples: {skill}"
    );
}

/// (#494) Relative `cwd` resolves against target `workspace.folder` (matching
/// `tab.open`), never the caller's process directory.
#[test]
fn tab_open_agent_resolves_relative_cwd_against_target_workspace_not_caller() {
    let world = World::new();
    let caller_dir = world.dir.join("caller");
    let ws_dir = world.dir.join("target-ws");
    fs::create_dir_all(caller_dir.join("shared")).unwrap();
    fs::create_dir_all(ws_dir.join("shared")).unwrap();
    let ws = workspace("ws", &ws_dir, "grouped");
    world.app.set(|s| {
        s.workspaces = vec![ws];
        s.program = "codex".into();
        s.states = vec!["running"];
    });

    // CLI from `caller_dir` asking for relative `shared` in workspace `ws`.
    let out = program(
        &world,
        &[
            "tab", "open", "--ws", "ws", "--cwd", "shared", "--agent", "codex", "--prompt",
            "check", "--json",
        ],
    )
    .current_dir(&caller_dir)
    .output()
    .unwrap();
    assert!(out.status.success(), "{out:?}");
    let expected = fs::canonicalize(ws_dir.join("shared")).unwrap();
    let made: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(made["path"], json!(expected));
    assert_eq!(world.args(), ["--no-daemon", "--", "check"]);
    let actual_cwd = fs::read_to_string(world.dir.join("out/cwd")).unwrap();
    assert_eq!(Path::new(actual_cwd.trim()), expected);

    // MCP from `caller_dir` asking for relative `shared` in workspace `ws`.
    let mcp_world = World::new();
    let caller2 = mcp_world.dir.join("caller");
    let ws2 = mcp_world.dir.join("target-ws");
    fs::create_dir_all(caller2.join("shared")).unwrap();
    fs::create_dir_all(ws2.join("shared")).unwrap();
    let ws_entry = workspace("ws", &ws2, "grouped");
    mcp_world.app.set(|s| {
        s.workspaces = vec![ws_entry];
        s.program = "codex".into();
        s.states = vec!["running"];
    });
    let mut child = program(&mcp_world, &["mcp"])
        .current_dir(&caller2)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let call = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "rusterm_open_tab",
            "arguments": {
                "workspace": "ws",
                "cwd": "shared",
                "agent": "codex",
                "prompt": "mcp-check"
            }
        }
    });
    writeln!(stdin, "{call}").unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["result"]["isError"], false, "{answer:?}");
    let made2: Value =
        serde_json::from_str(answer["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let expected2 = fs::canonicalize(ws2.join("shared")).unwrap();
    assert_eq!(made2["path"], json!(expected2));
    assert_eq!(mcp_world.args(), ["--no-daemon", "--", "mcp-check"]);
    let actual_cwd2 = fs::read_to_string(mcp_world.dir.join("out/cwd")).unwrap();
    assert_eq!(Path::new(actual_cwd2.trim()), expected2);
}

/// (#494) Raw or symlink-resolved paths with trailing whitespace are rejected
/// before opening a tab so `tab.open` cannot trim them into a sibling folder.
#[test]
fn tab_open_agent_rejects_trailing_whitespace_dir_and_symlink_target() {
    let world = World::new();
    let plain = world.dir.join("dir");
    let spaced = world.dir.join("dir ");
    let link = world.dir.join("link-to-spaced");
    fs::create_dir_all(&plain).unwrap();
    fs::create_dir_all(&spaced).unwrap();
    symlink(&spaced, &link).unwrap();

    for path in [&spaced, &link] {
        let out = program(
            &world,
            &[
                "tab",
                "open",
                "--cwd",
                path.to_str().unwrap(),
                "--agent",
                "codex",
            ],
        )
        .output()
        .unwrap();
        assert!(!out.status.success(), "{path:?}: {out:?}");
        let err = String::from_utf8_lossy(&out.stderr).to_lowercase();
        assert!(err.contains("whitespace"), "{path:?}: {err}");
    }

    // Same via MCP for both raw trailing-space path and symlink to it.
    let mut child = program(&world, &["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for (id, path) in [&spaced, &link].into_iter().enumerate() {
        let call = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": "rusterm_open_tab",
                "arguments": {"cwd": path, "agent": "codex"}
            }
        });
        writeln!(stdin, "{call}").unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let answers: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(answers.len(), 2, "{answers:?}");
    for answer in &answers {
        assert_eq!(answer["result"]["isError"], true, "{answer:?}");
        assert_eq!(
            answer["result"]["structuredContent"]["outcome"], "not_done",
            "{answer:?}"
        );
    }
    assert_eq!(world.app.opened(), None);
}

/// (#494) `~//tmp` must stay under `HOME` (matching `expand_dir_path`), never
/// drop `HOME` and open `/tmp`.
#[test]
fn tab_open_agent_tilde_double_slash_stays_under_home_never_tmp() {
    let world = World::new();
    let empty_home = world.dir.join("empty-home");
    fs::create_dir_all(&empty_home).unwrap();

    let out = program(
        &world,
        &["tab", "open", "--cwd", "~//tmp", "--agent", "codex"],
    )
    .env("HOME", &empty_home)
    .output()
    .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(world.app.opened(), None);

    let mut child = program(&world, &["mcp"])
        .env("HOME", &empty_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let call = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "rusterm_open_tab",
            "arguments": {"cwd": "~//tmp", "agent": "codex"}
        }
    });
    writeln!(stdin, "{call}").unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["result"]["isError"], true, "{answer:?}");
    assert_eq!(answer["result"]["structuredContent"]["outcome"], "not_done");
    assert_eq!(world.app.opened(), None);
}

/// (#494) Immediate exit on CLI and unknown outcome on MCP `rusterm_open_tab`.
#[test]
fn tab_open_agent_reports_immediate_exit_and_mcp_unknown_outcome() {
    // Immediate exit -> exit 1 naming agent and tab, folder untouched.
    let exits = World::new();
    let plain = exits.dir.join("plain");
    fs::create_dir_all(&plain).unwrap();
    script(&exits.dir.join("bin/codex"), "exit 2");
    let out = program(
        &exits,
        &[
            "tab",
            "open",
            "--cwd",
            plain.to_str().unwrap(),
            "--agent",
            "codex",
        ],
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("codex ended") && err.contains("#7"), "{err}");
    assert!(plain.is_dir());

    // Lost tab.open via MCP -> isError: true with outcome: unknown.
    let lost = World::new();
    let plain = lost.dir.join("plain");
    fs::create_dir_all(&plain).unwrap();
    lost.app.set(|s| s.lost = true);
    let mut child = program(&lost, &["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let call = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "rusterm_open_tab",
            "arguments": {"cwd": plain, "agent": "codex"}
        }
    });
    writeln!(stdin, "{call}").unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["result"]["isError"], true, "{answer:?}");
    assert_eq!(
        answer["result"]["structuredContent"]["outcome"], "unknown",
        "{answer:?}"
    );
}

/// (#494) Integer workspace `1` selects index 1, never a workspace named `"1"`.
#[test]
fn tab_open_agent_integer_workspace_beats_same_named_workspace() {
    let world = World::new();
    let named_one = world.dir.join("ws-named-1");
    let index_one = world.dir.join("ws-index-1");
    fs::create_dir_all(named_one.join("sub")).unwrap();
    fs::create_dir_all(index_one.join("sub")).unwrap();
    let ws0 = json!({"index": 0, "name": "1", "folder": named_one, "selected": true, "worktree_layout": "grouped"});
    let ws1 = json!({"index": 1, "name": "real-one", "folder": index_one, "selected": false, "worktree_layout": "grouped"});
    world.app.set(|s| {
        s.workspaces = vec![ws0, ws1];
        s.program = "codex".into();
        s.states = vec!["running"];
    });

    // CLI `--ws 1` sends integer `1` directly to `tab.open` (no workspace.list).
    let out = program(
        &world,
        &[
            "tab", "open", "--ws", "1", "--cwd", "sub", "--agent", "codex", "--json",
        ],
    )
    .output()
    .unwrap();
    assert!(out.status.success(), "{out:?}");
    let expected = fs::canonicalize(index_one.join("sub")).unwrap();
    let made: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(made["workspace"], "real-one");
    assert_eq!(made["path"], json!(expected));
    let _ = world.args();
    let actual_cwd = fs::read_to_string(world.dir.join("out/cwd")).unwrap();
    assert_eq!(Path::new(actual_cwd.trim()), expected);
    assert!(
        !world.app.methods().iter().any(|m| m == "workspace.list"),
        "must not issue extra workspace.list: {:?}",
        world.app.methods()
    );

    // MCP `workspace: 1` selects index 1 too.
    let mcp_world = World::new();
    let n1 = mcp_world.dir.join("ws-named-1");
    let i1 = mcp_world.dir.join("ws-index-1");
    fs::create_dir_all(n1.join("sub")).unwrap();
    fs::create_dir_all(i1.join("sub")).unwrap();
    let ws0 = json!({"index": 0, "name": "1", "folder": n1, "selected": true, "worktree_layout": "grouped"});
    let ws1 = json!({"index": 1, "name": "real-one", "folder": i1, "selected": false, "worktree_layout": "grouped"});
    mcp_world.app.set(|s| {
        s.workspaces = vec![ws0, ws1];
        s.program = "codex".into();
        s.states = vec!["running"];
    });
    let mut child = program(&mcp_world, &["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let call = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "rusterm_open_tab",
            "arguments": {"workspace": 1, "cwd": "sub", "agent": "codex"}
        }
    });
    writeln!(stdin, "{call}").unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["result"]["isError"], false, "{answer:?}");
    let made: Value =
        serde_json::from_str(answer["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let expected2 = fs::canonicalize(i1.join("sub")).unwrap();
    assert_eq!(made["workspace"], "real-one");
    assert_eq!(made["path"], json!(expected2));
    let _ = mcp_world.args();
    let actual_cwd = fs::read_to_string(mcp_world.dir.join("out/cwd")).unwrap();
    assert_eq!(Path::new(actual_cwd.trim()), expected2);
    assert!(
        !mcp_world
            .app
            .methods()
            .iter()
            .any(|m| m == "workspace.list"),
        "{:?}",
        mcp_world.app.methods()
    );
}

/// (#494) Relative `cwd` without `--ws` does not call `workspace.list` before
/// `tab.open`, so a focus/sort change cannot race between two RPCs.
#[test]
fn tab_open_agent_relative_cwd_avoids_workspace_list_focus_race() {
    let world = World::new();
    let ws_a = world.dir.join("ws-a");
    let ws_b = world.dir.join("ws-b");
    fs::create_dir_all(ws_a.join("sub")).unwrap();
    fs::create_dir_all(ws_b.join("sub")).unwrap();
    let w0 = json!({"index": 0, "name": "ws-a", "folder": ws_a, "selected": true, "worktree_layout": "grouped"});
    let w1 = json!({"index": 1, "name": "ws-b", "folder": ws_b, "selected": false, "worktree_layout": "grouped"});
    world.app.set(|s| {
        s.workspaces = vec![w0, w1];
        s.select_after_list = Some(1);
        s.program = "codex".into();
        s.states = vec!["running"];
    });
    let out = program(
        &world,
        &["tab", "open", "--cwd", "sub", "--agent", "codex", "--json"],
    )
    .output()
    .unwrap();
    assert!(out.status.success(), "{out:?}");
    let expected = fs::canonicalize(ws_a.join("sub")).unwrap();
    let _ = world.args();
    let actual_cwd = fs::read_to_string(world.dir.join("out/cwd")).unwrap();
    assert_eq!(Path::new(actual_cwd.trim()), expected);
    assert!(
        !world.app.methods().iter().any(|m| m == "workspace.list"),
        "{:?}",
        world.app.methods()
    );
}

/// (#494) When the target workspace has no `folder`, relative `cwd` falls back
/// to the window's `HOME` (matching `shell_commands.rs:193`), instead of failing.
#[test]
fn tab_open_agent_relative_cwd_falls_back_to_home_when_workspace_has_no_folder() {
    let world = World::new();
    let win_home = world.dir.join("win-home");
    fs::create_dir_all(win_home.join("sub")).unwrap();
    let ws_no_folder = json!({"index": 0, "name": "ws", "selected": true});
    world.app.set(|s| {
        s.workspaces = vec![ws_no_folder];
        s.home_override = Some(win_home.clone());
        s.program = "codex".into();
        s.states = vec!["running"];
    });
    let out = program(
        &world,
        &["tab", "open", "--cwd", "sub", "--agent", "codex", "--json"],
    )
    .output()
    .unwrap();
    assert!(out.status.success(), "{out:?}");
    let expected = fs::canonicalize(win_home.join("sub")).unwrap();
    let made: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(made["path"], json!(expected));
    let _ = world.args();
    let actual_cwd = fs::read_to_string(world.dir.join("out/cwd")).unwrap();
    assert_eq!(Path::new(actual_cwd.trim()), expected);
}

/// (#494) Timeout path with short `Env.launch_limit`: does not retry `tab.open`
/// and removes the launch dir so a late `wt exec` starts nothing.
#[test]
fn tab_open_agent_timeout_does_not_retry_and_cleans_launch_dir() {
    let world = World::new();
    let plain = world.dir.join("plain");
    fs::create_dir_all(&plain).unwrap();
    world.app.set(|s| s.run_line = false);
    let mut env = world.env();
    env.launch_limit = Duration::from_millis(500);
    let req = new_work::TabOpenRequest {
        cwd: plain.to_str().unwrap().into(),
        agent: Some("codex".into()),
        ..new_work::TabOpenRequest::default()
    };
    let err = new_work::open_in_folder(&req, &env).expect_err("timed out");
    assert!(
        err.contains("did not start") && err.contains("#7") && err.contains("Folder untouched"),
        "{err}"
    );
    let opens = world
        .app
        .methods()
        .into_iter()
        .filter(|m| m == "tab.open")
        .count();
    assert_eq!(opens, 1, "must not retry tab.open automatically");
    let late_line = world.app.opened().unwrap()["cmd"]
        .as_str()
        .unwrap()
        .to_owned();
    let late = Command::new("/bin/sh")
        .args(["-c", &late_line])
        .alone()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", world.dir.join("bin").display()),
        )
        .env("OUT", world.dir.join("out"))
        .env("HOME", world.dir.join("home"))
        .output()
        .unwrap();
    assert!(!late.status.success());
    assert!(!world.dir.join("out/args").exists());
}

/// (#456) Stand-in `agy` run through `wt exec`: leaves Rush's shim folder out
/// of `PATH` (including a symlinked second spelling) and resets `SHELL` only
/// when it points into the shim folder, unless settings allow both folders or
/// `RUSH_SHIM_DIR` is unset. `claude` and `codex` are never changed.
#[test]
fn wt_exec_leaves_rush_out_of_agy_path_without_read_rules() {
    let dir = Dir::new();
    let home = dir.join("home");
    let agy_settings_dir = home.join(".gemini/antigravity-cli");
    fs::create_dir_all(&agy_settings_dir).unwrap();
    let shims = home.join(".rusterm/rush/shims");
    let shims_alias = dir.join("shims-alias");
    let real_bin = home.join(".rusterm/rush/bin/0.9.4");
    let bin = dir.join("bin");
    let tail = dir.join("tail");
    fs::create_dir_all(&shims).unwrap();
    fs::create_dir_all(&real_bin).unwrap();
    fs::create_dir_all(&tail).unwrap();
    symlink(&shims, &shims_alias).unwrap();
    let rush = real_bin.join("rush");
    script(&rush, "exit 0");
    symlink(&rush, shims.join("zsh")).unwrap();

    let print_env = r#"printf '%s' "$PATH" > "$OUT/path"
printf '%s' "${SHELL-unset}" > "$OUT/shell""#;
    script(&bin.join("agy"), print_env);
    script(&bin.join("claude"), print_env);
    script(&bin.join("codex"), print_env);

    let full_path = std::env::join_paths([&shims, &bin, &shims_alias, &tail]).unwrap();
    let expected_stripped = std::env::join_paths([&bin, &tail]).unwrap();

    let run_exec = |agent: &str, shim_dir: Option<&Path>, shell: &str| {
        let out = dir.join("out");
        let _ = fs::remove_dir_all(&out);
        fs::create_dir_all(&out).unwrap();
        let launch = dir.join(&format!("launch-{agent}"));
        let _ = fs::remove_dir_all(&launch);
        fs::create_dir_all(&launch).unwrap();
        fs::write(launch.join("agent"), agent).unwrap();
        fs::write(launch.join("launch.json"), "[]").unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rusterm"));
        cmd.args(["wt", "exec"])
            .arg(&launch)
            .alone()
            .env("HOME", &home)
            .env("OUT", &out)
            .env("PATH", &full_path)
            .env("SHELL", shell)
            .env("RUSH_LOGIN_SHELL", "/bin/bash");
        if let Some(sd) = shim_dir {
            cmd.env("RUSH_SHIM_DIR", sd);
        }
        let status = cmd.status().unwrap();
        assert!(status.success(), "{agent} exited with {status}");
        (
            fs::read_to_string(out.join("path")).unwrap(),
            fs::read_to_string(out.join("shell")).unwrap(),
        )
    };

    // 1. agy with RUSH_SHIM_DIR, no settings -> strips both spellings, resets SHELL.
    let (got_path, got_shell) = run_exec("agy", Some(&shims), shims.join("rush").to_str().unwrap());
    assert_eq!(got_path, expected_stripped.to_string_lossy());
    assert_eq!(got_shell, "/bin/bash");

    // 2. agy with SHELL outside shims -> strips PATH, keeps SHELL.
    let (got_path, got_shell) = run_exec("agy", Some(&shims), "/bin/sh");
    assert_eq!(got_path, expected_stripped.to_string_lossy());
    assert_eq!(got_shell, "/bin/sh");

    // 3. agy without RUSH_SHIM_DIR -> unchanged.
    let (got_path, got_shell) = run_exec("agy", None, shims.join("rush").to_str().unwrap());
    assert_eq!(got_path, full_path.to_string_lossy());
    assert_eq!(got_shell, shims.join("rush").to_string_lossy());

    // 4. claude and codex with no settings -> unchanged.
    for other in ["claude", "codex"] {
        let (got_path, got_shell) =
            run_exec(other, Some(&shims), shims.join("rush").to_str().unwrap());
        assert_eq!(got_path, full_path.to_string_lossy(), "{other}");
        assert_eq!(got_shell, shims.join("rush").to_string_lossy(), "{other}");
    }

    // 5. agy with allow rules for both folders -> unchanged.
    let allow = json!({
        "permissions": {
            "allow": [
                format!("read_file({})", shims.display()),
                format!("read_file({})", real_bin.display()),
            ]
        }
    });
    fs::write(agy_settings_dir.join("settings.json"), allow.to_string()).unwrap();
    let (got_path, got_shell) = run_exec("agy", Some(&shims), shims.join("rush").to_str().unwrap());
    assert_eq!(got_path, full_path.to_string_lossy());
    assert_eq!(got_shell, shims.join("rush").to_string_lossy());
}

/// (#456) When `RUSH_SHIM_DIR` contains no resolvable shim, `wt exec` leaves
/// that folder out of `agy`'s `PATH` even if settings allow `read_file(*)`.
#[test]
fn wt_exec_leaves_rush_out_when_shim_dir_has_no_resolvable_shim() {
    let dir = Dir::new();
    let home = dir.join("home");
    let agy_settings_dir = home.join(".gemini/antigravity-cli");
    fs::create_dir_all(&agy_settings_dir).unwrap();
    fs::write(
        agy_settings_dir.join("settings.json"),
        r#"{"permissions":{"allow":["read_file(*)"]}}"#,
    )
    .unwrap();
    let empty_shims = home.join(".rusterm/rush/shims");
    let bin = dir.join("bin");
    let tail = dir.join("tail");
    let out = dir.join("out");
    fs::create_dir_all(&empty_shims).unwrap();
    fs::create_dir_all(&tail).unwrap();
    fs::create_dir_all(&out).unwrap();
    script(
        &bin.join("agy"),
        r#"printf '%s' "$PATH" > "$OUT/path"
printf '%s' "${SHELL-unset}" > "$OUT/shell""#,
    );
    let full_path = std::env::join_paths([&empty_shims, &bin, &tail]).unwrap();
    let expected_stripped = std::env::join_paths([&bin, &tail]).unwrap();
    let launch = dir.join("launch-agy");
    fs::create_dir_all(&launch).unwrap();
    fs::write(launch.join("agent"), "agy").unwrap();
    fs::write(launch.join("launch.json"), "[]").unwrap();

    let status = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .args(["wt", "exec"])
        .arg(&launch)
        .alone()
        .env("HOME", &home)
        .env("OUT", &out)
        .env("PATH", &full_path)
        .env("RUSH_SHIM_DIR", &empty_shims)
        .env("SHELL", empty_shims.join("zsh"))
        .env("RUSH_LOGIN_SHELL", "/bin/bash")
        .status()
        .unwrap();
    assert!(status.success(), "agy exited with {status}");
    assert_eq!(
        fs::read_to_string(out.join("path")).unwrap(),
        expected_stripped.to_string_lossy()
    );
    assert_eq!(fs::read_to_string(out.join("shell")).unwrap(), "/bin/bash");
}

// ---- Profile role defaults & --role launch (#519) ----
// Socket tests: compiled with `cargoq test --tests --no-run`, run outside sandbox.

#[test]
fn wt_new_role_worker_resolves_profile_without_touching_console_tab_id() {
    let world = World::new();
    world.app.set(|s| {
        s.workspaces[0]["console_tab_id"] = json!("console-uuid-keep");
        s.program = "agy".into();
        s.states = vec!["running"];
        s.profile = Some(json!({
            "profile_id": "default",
            "name": "Default",
            "auth_source": "native",
            "roles": {
                "worker": {
                    "agent": "agy",
                    "model": "gemini-4-neon",
                    "effort": "medium",
                    "source": "profile"
                }
            }
        }));
    });
    script(
        &world.dir.join("bin/agy"),
        &format!(
            "if [ \"$1\" = \"models\" ]; then\n\
               printf 'gemini-4-neon-medium\\tGemini 4 Neon (Medium)\\n'\n\
               exit 0\n\
             fi\n\
             {STAYS}"
        ),
    );
    let req = Request {
        name: "role-worker".into(),
        role: Some("worker".into()),
        ..Request::default()
    };
    let started = world.run(&req).expect("role worker starts");
    assert_eq!(started.agent, "agy");
    assert_eq!(started.role, Some(rusterm::roles::AgentRole::Worker));
    let json = started.json();
    assert_eq!(json["role"], "worker");
    assert!(json.get("read_only").is_none());
    let args = world.args();
    assert!(
        args.iter().any(|a| a == "--model=gemini-4-neon"),
        "{args:?}"
    );
    assert!(args.iter().any(|a| a == "--effort=medium"), "{args:?}");
    // Verify console_tab_id was never touched and no console mutation RPC occurred.
    assert!(world.app.methods().iter().all(|m| m != "workspace.update"));
}

#[test]
fn tab_open_role_console_resolves_profile_and_reviewer_reports_read_only_false() {
    let world = World::new();
    let plain = world.dir.join("plain");
    fs::create_dir_all(&plain).unwrap();
    world.app.set(|s| {
        s.workspaces[0]["console_tab_id"] = json!("console-uuid-keep");
        s.program = "claude".into();
        s.states = vec!["running"];
        s.profile = Some(json!({
            "profile_id": "default",
            "name": "Default",
            "auth_source": "native",
            "roles": {
                "console": {
                    "agent": "claude",
                    "model": "sonnet",
                    "effort": "high",
                    "source": "profile"
                }
            }
        }));
    });
    let req = new_work::TabOpenRequest {
        cwd: plain.to_str().unwrap().into(),
        role: Some("console".into()),
        ..new_work::TabOpenRequest::default()
    };
    let opened = new_work::open_in_folder(&req, &world.env()).expect("role console opens");
    assert_eq!(opened.agent, "claude");
    assert_eq!(opened.role, Some(rusterm::roles::AgentRole::Console));
    assert_eq!(opened.json()["role"], "console");
    let args = world.args();
    assert!(args.iter().any(|a| a == "--model=sonnet"), "{args:?}");
    assert!(args.iter().any(|a| a == "--effort=high"), "{args:?}");

    // Reviewer role reports read_only: false in both text and JSON, and warns about persistent.
    let rev_world = World::new();
    let rev_dir = rev_world.dir.join("rev");
    fs::create_dir_all(&rev_dir).unwrap();
    rev_world.app.set(|s| {
        s.program = "codex".into();
        s.states = vec!["running"];
    });
    script(
        &rev_world.dir.join("bin/codex"),
        &format!(
            "if [ \"$1\" = \"debug\" ] && [ \"$2\" = \"models\" ]; then\n\
               printf '%s' '{{\"models\":[{{\"slug\":\"gpt-6.3-astra\",\"display_name\":\"Astra\",\"supported_reasoning_levels\":[{{\"effort\":\"low\"}},{{\"effort\":\"persistent\"}}]}}]}}'\n\
               exit 0\n\
             fi\n\
             {STAYS}"
        ),
    );
    let rev_req = new_work::TabOpenRequest {
        cwd: rev_dir.to_str().unwrap().into(),
        role: Some("reviewer".into()),
        writable: true,
        ..new_work::TabOpenRequest::default()
    };
    let rev_opened =
        new_work::open_in_folder(&rev_req, &rev_world.env()).expect("role reviewer opens");
    assert_eq!(rev_opened.agent, "codex");
    assert_eq!(rev_opened.json()["role"], "reviewer");
    assert_eq!(rev_opened.json()["read_only"], false);
    assert!(
        rev_opened.text().contains("read_only: false"),
        "{}",
        rev_opened.text()
    );
    assert!(
        rev_opened
            .warnings
            .iter()
            .any(|w| w.contains("persistent") && w.contains("queue")),
        "{:?}",
        rev_opened.warnings
    );
    let codex_args = rev_world.args();
    assert!(
        codex_args.iter().any(|a| a == "--model=gpt-6.3-astra"),
        "{codex_args:?}"
    );
    assert!(
        codex_args
            .iter()
            .any(|a| a == "model_reasoning_effort=persistent"),
        "{codex_args:?}"
    );
}

#[test]
fn wt_new_role_agent_override_drops_model_effort_and_missing_cli_stops_before_git() {
    let world = World::new();
    world.app.set(|s| {
        s.program = "claude".into();
        s.states = vec!["running"];
        s.profile = Some(json!({
            "profile_id": "default",
            "name": "Default",
            "auth_source": "native",
            "roles": {
                "worker": {
                    "agent": "agy",
                    "model": "gemini-helium",
                    "effort": "high",
                    "source": "profile"
                }
            }
        }));
    });
    let req = Request {
        name: "override-agent".into(),
        role: Some("worker".into()),
        agent: Some("claude".into()),
        ..Request::default()
    };
    let started = world.run(&req).expect("override agent starts");
    assert_eq!(started.agent, "claude");
    let args = world.args();
    assert!(
        !args.iter().any(|a| a.contains("gemini-helium")),
        "{args:?}"
    );
    assert!(!args.iter().any(|a| a.starts_with("--effort=")), "{args:?}");

    // Missing CLI stops before creating any worktree or calling tab.open.
    let missing = World::new();
    fs::remove_file(missing.dir.join("bin/agy")).unwrap();
    let req = Request {
        name: "missing-agy".into(),
        role: Some("worker".into()),
        ..Request::default()
    };
    let err = missing.run(&req).expect_err("missing binary must stop");
    assert!(err.contains("agy is not installed"), "{err}");
    assert!(
        !missing.app.methods().iter().any(|m| m == "tab.open"),
        "{:?}",
        missing.app.methods()
    );
    assert!(!missing.dir.join("repo/main-wt/missing-agy").exists());

    // Invalid saved agent stops before creating any worktree or calling tab.open.
    let invalid = World::new();
    invalid.app.set(|s| {
        s.profile = Some(json!({
            "profile_id": "default",
            "name": "Default",
            "auth_source": "native",
            "roles": {
                "console": {
                    "agent": "not-an-agent",
                    "model": "m",
                    "effort": "e",
                    "source": "profile"
                }
            }
        }));
    });
    let req = Request {
        name: "bad-role".into(),
        role: Some("console".into()),
        ..Request::default()
    };
    let err = invalid.run(&req).expect_err("invalid agent must stop");
    assert!(err.contains("not-an-agent"), "{err}");
    assert!(
        !invalid.app.methods().iter().any(|m| m == "tab.open"),
        "{:?}",
        invalid.app.methods()
    );
}

#[test]
fn wt_new_without_role_never_calls_profile_current() {
    let world = World::new();
    let req = Request {
        name: "no-role".into(),
        ..Request::default()
    };
    let started = world.run(&req).expect("no-role starts");
    assert!(started.role.is_none());
    assert!(started.json().get("role").is_none());
    assert!(started.json().get("read_only").is_none());
    assert!(
        !world.app.methods().iter().any(|m| m == "profile.current"),
        "{:?}",
        world.app.methods()
    );
}

#[test]
fn review_point_1_role_launch_pins_profile_id_across_rpcs() {
    let world = World::new();
    world.app.set(|s| {
        s.program = "agy".into();
        s.states = vec!["running"];
        s.profile = Some(json!({
            "profile_id": "profile-aaa",
            "name": "Work",
            "auth_source": "native",
            "roles": {
                "worker": {
                    "agent": "agy",
                    "model": "gemini-4-neon",
                    "effort": "medium",
                    "source": "profile"
                }
            }
        }));
    });
    script(
        &world.dir.join("bin/agy"),
        &format!(
            "if [ \"$1\" = \"models\" ]; then\n\
               printf 'gemini-4-neon-medium\\tGemini 4 Neon (Medium)\\n'\n\
               exit 0\n\
             fi\n\
             {STAYS}"
        ),
    );
    let req = Request {
        name: "pinned-wt".into(),
        role: Some("worker".into()),
        ..Request::default()
    };
    world.run(&req).expect("pinned wt new starts");
    let requests = world.app.state.lock().unwrap().requests.clone();
    for method in ["workspace.list", "tab.list", "tab.open"] {
        let req = requests
            .iter()
            .find(|r| r["method"] == method)
            .unwrap_or_else(|| panic!("missing {method}"));
        assert_eq!(
            req["params"]["profile_id"], "profile-aaa",
            "{method} must pin profile_id: {req}"
        );
    }

    // Same pin on `tab open --cwd --role`.
    let tab_world = World::new();
    let plain = tab_world.dir.join("plain");
    fs::create_dir_all(&plain).unwrap();
    tab_world.app.set(|s| {
        s.program = "claude".into();
        s.states = vec!["running"];
        s.profile = Some(json!({
            "profile_id": "profile-bbb",
            "name": "Personal",
            "auth_source": "native"
        }));
    });
    let tab_req = new_work::TabOpenRequest {
        cwd: plain.to_str().unwrap().into(),
        role: Some("console".into()),
        ..new_work::TabOpenRequest::default()
    };
    new_work::open_in_folder(&tab_req, &tab_world.env()).expect("pinned tab open starts");
    let opened = tab_world
        .app
        .state
        .lock()
        .unwrap()
        .requests
        .iter()
        .find(|r| r["method"] == "tab.open")
        .cloned()
        .unwrap();
    assert_eq!(opened["params"]["profile_id"], "profile-bbb", "{opened}");
}

#[test]
fn review_point_3_missing_executable_never_calls_git_or_creates_worktree() {
    let world = World::new();
    let git_log = world.dir.join("out/git.log");
    let real_git = Command::new("/usr/bin/which")
        .arg("git")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|| "/usr/bin/git".to_owned());
    let spy_dir = world.dir.join("spy");
    script(
        &spy_dir.join("git"),
        &format!(
            "printf '%s\\n' \"$*\" >> {}\nexec {} \"$@\"",
            git_log.display(),
            real_git
        ),
    );
    // Run `rusterm wt new --role worker` with PATH containing only spy `git` and NO `agy`.
    let out = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .args(["wt", "new", "no-git-call", "--role", "worker"])
        .current_dir(&world.main)
        .alone()
        .env("RUSTERM_SOCKET", &world.app.socket)
        .env("PATH", format!("{}:/usr/bin:/bin", spy_dir.display()))
        .env("HOME", world.dir.join("home"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("agy is not installed"), "{stderr}");
    assert!(!world.dir.join("repo/main-wt/no-git-call").exists());
    assert!(!world.app.methods().iter().any(|m| m == "tab.open"));
    assert!(
        !git_log.exists(),
        "git should not have been called: {:?}",
        fs::read_to_string(&git_log)
    );

    // Non-native profile with missing RUSTERM_CLAUDE also stops before git/tab.open.
    let custom_world = World::new();
    let custom_git_log = custom_world.dir.join("out/git.log");
    let custom_spy = custom_world.dir.join("spy");
    script(
        &custom_spy.join("git"),
        &format!(
            "printf '%s\\n' \"$*\" >> {}\nexec {} \"$@\"",
            custom_git_log.display(),
            real_git
        ),
    );
    custom_world.app.set(|s| {
        s.profile = Some(json!({
            "profile_id": "profile-oauth",
            "name": "Work",
            "auth_source": "oauth"
        }));
    });
    let out = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .args(["wt", "new", "missing-profile-claude", "--role", "console"])
        .current_dir(&custom_world.main)
        .alone()
        .env("RUSTERM_SOCKET", &custom_world.app.socket)
        .env("PATH", format!("{}:/usr/bin:/bin", custom_spy.display()))
        .env("HOME", custom_world.dir.join("home"))
        .env(
            "RUSTERM_CLAUDE",
            custom_world.dir.join("own/missing-claude"),
        )
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("claude is not installed"), "{stderr}");
    assert!(!custom_world.app.methods().iter().any(|m| m == "tab.open"));
    assert!(!custom_world
        .dir
        .join("repo/main-wt/missing-profile-claude")
        .exists());
    assert!(
        !custom_git_log.exists(),
        "git should not have been called for missing RUSTERM_CLAUDE: {:?}",
        fs::read_to_string(&custom_git_log)
    );
}

#[test]
fn review_point_8_and_10_reviewer_failure_and_mcp_report_read_only_false() {
    // 1. CLI --json and text report read_only: false when reviewer tab opens then fails.
    let fail_world = World::new();
    let plain = fail_world.dir.join("plain");
    fs::create_dir_all(&plain).unwrap();
    fail_world.app.set(|s| {
        s.program = "codex".into();
        s.states = vec!["failed"];
    });
    script(
        &fail_world.dir.join("bin/codex"),
        &format!(
            "if [ \"$1\" = \"debug\" ] && [ \"$2\" = \"models\" ]; then\n\
               printf '%s' '{{\"models\":[{{\"slug\":\"gpt-6.3-astra\",\"display_name\":\"Astra\",\"supported_reasoning_levels\":[{{\"effort\":\"persistent\"}}]}}]}}'\n\
               exit 0\n\
             fi\n\
             {STAYS}"
        ),
    );
    let out = program(
        &fail_world,
        &[
            "tab",
            "open",
            "--cwd",
            plain.to_str().unwrap(),
            "--role",
            "reviewer",
            "--writable",
            "--json",
        ],
    )
    .env(
        "PATH",
        format!("{}:/usr/bin:/bin", fail_world.dir.join("bin").display()),
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stderr.contains("read_only: false"), "{stderr}");
    let err_json: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("expected JSON on stdout for reviewer failure ({e}): {stdout}"));
    assert_eq!(err_json["read_only"], false, "{err_json}");
    assert_eq!(err_json["role"], "reviewer", "{err_json}");

    // 2. Real `rusterm mcp` `tools/call` for `rusterm_open_tab` with `role: "reviewer"`
    // returns `read_only: false` on failure AND on success.
    let call_mcp = |world: &World, cwd: &Path| -> Value {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rusterm"))
            .arg("mcp")
            .alone()
            .env("RUSTERM_SOCKET", &world.app.socket)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", world.dir.join("bin").display()),
            )
            .env("HOME", world.dir.join("home"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "rusterm_open_tab",
                "arguments": {
                    "cwd": cwd.to_str().unwrap(),
                    "role": "reviewer",
                    "writable": true
                }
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
        serde_json::from_str(&line).expect("MCP JSON reply")
    };

    // Failure case via MCP.
    let mcp_fail = call_mcp(&fail_world, &plain);
    assert_eq!(mcp_fail["result"]["isError"], true, "{mcp_fail}");
    assert_eq!(
        mcp_fail["result"]["structuredContent"]["read_only"], false,
        "{mcp_fail}"
    );
    assert!(
        mcp_fail["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("read_only: false"),
        "{mcp_fail}"
    );

    // Success case via MCP.
    let ok_world = World::new();
    let ok_dir = ok_world.dir.join("ok");
    fs::create_dir_all(&ok_dir).unwrap();
    ok_world.app.set(|s| {
        s.program = "codex".into();
        s.states = vec!["running"];
    });
    script(
        &ok_world.dir.join("bin/codex"),
        &format!(
            "if [ \"$1\" = \"debug\" ] && [ \"$2\" = \"models\" ]; then\n\
               printf '%s' '{{\"models\":[{{\"slug\":\"gpt-6.3-astra\",\"display_name\":\"Astra\",\"supported_reasoning_levels\":[{{\"effort\":\"persistent\"}}]}}]}}'\n\
               exit 0\n\
             fi\n\
             {STAYS}"
        ),
    );
    let mcp_ok = call_mcp(&ok_world, &ok_dir);
    assert_eq!(mcp_ok["result"]["isError"], false, "{mcp_ok}");
    let body: Value =
        serde_json::from_str(mcp_ok["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["role"], "reviewer", "{body}");
    assert_eq!(body["read_only"], false, "{body}");
}

#[test]
fn review_point_9_offline_checks_run_before_profile_current() {
    // Bad --agent on wt new stops before calling profile.current.
    let world = World::new();
    let req = Request {
        name: "bad-agent".into(),
        role: Some("worker".into()),
        agent: Some("bogus".into()),
        ..Request::default()
    };
    let err = world.run(&req).expect_err("bad --agent must fail");
    assert!(err.contains("unknown agent"), "{err}");
    assert!(
        !world.app.methods().iter().any(|m| m == "profile.current"),
        "{:?}",
        world.app.methods()
    );

    // Non-existent --cwd on tab open --role stops before calling profile.current.
    let tab_world = World::new();
    let missing = tab_world.dir.join("does-not-exist");
    let tab_req = new_work::TabOpenRequest {
        cwd: missing.to_str().unwrap().into(),
        role: Some("console".into()),
        ..new_work::TabOpenRequest::default()
    };
    assert!(new_work::open_in_folder(&tab_req, &tab_world.env()).is_err());
    assert!(
        !tab_world
            .app
            .methods()
            .iter()
            .any(|m| m == "profile.current"),
        "{:?}",
        tab_world.app.methods()
    );
}

#[test]
fn round2_point_1_without_role_bare_rusterm_claude_uses_path_like_main() {
    let world = World::new();
    let custom = world.dir.join("bin/my-claude");
    script(&custom, STAYS);
    world.app.set(|s| {
        s.program = "claude".into();
        s.states = vec!["running"];
        s.tab_env = vec![
            ("RUSTERM_AUTH_SOURCE".into(), "oauth".into()),
            ("RUSTERM_CLAUDE".into(), "my-claude".into()),
        ];
    });
    let req = Request {
        name: "bare-claude".into(),
        ..Request::default()
    };
    let started = world
        .run(&req)
        .expect("bare RUSTERM_CLAUDE launches via PATH");
    assert_eq!(started.agent, "claude");
    let args = world.args();
    assert!(!args.is_empty());
    assert_eq!(
        fs::canonicalize(fs::read_to_string(world.dir.join("out/program")).unwrap()).unwrap(),
        fs::canonicalize(&custom).unwrap()
    );
}

#[test]
fn round2_point_2_custom_profile_launcher_checks_real_claude_binary() {
    // Place a non-executable (0644) file at HOME/.local/bin/claude so
    // `auth::binary()` always selects it first on every machine (regardless of
    // /opt/homebrew/bin/claude), and verify `--role console` stops before git
    // and tab.open. Removing the real-binary check must make this test fail.
    let world = World::new();
    let launcher = world.dir.join("own/launcher");
    script(&launcher, "exit 0");
    let non_exec_claude = world.dir.join("home/.local/bin/claude");
    fs::create_dir_all(non_exec_claude.parent().unwrap()).unwrap();
    fs::write(&non_exec_claude, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&non_exec_claude, fs::Permissions::from_mode(0o644)).unwrap();

    world.app.set(|s| {
        s.profile = Some(json!({
            "profile_id": "profile-oauth",
            "name": "Work",
            "auth_source": "oauth"
        }));
    });
    let spy_dir = world.dir.join("spy");
    let git_log = world.dir.join("out/git.log");
    let real_git = Command::new("/usr/bin/which")
        .arg("git")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|| "/usr/bin/git".to_owned());
    script(
        &spy_dir.join("git"),
        &format!(
            "printf '%s\\n' \"$*\" >> {}\nexec {} \"$@\"",
            git_log.display(),
            real_git
        ),
    );
    let out = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .args(["wt", "new", "no-real-claude", "--role", "console"])
        .current_dir(&world.main)
        .alone()
        .env("RUSTERM_SOCKET", &world.app.socket)
        .env("PATH", format!("{}:/usr/bin:/bin", spy_dir.display()))
        .env("HOME", world.dir.join("home"))
        .env("RUSTERM_CLAUDE", &launcher)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("not executable"), "{stderr}");
    assert!(!world.app.methods().iter().any(|m| m == "tab.open"));
    assert!(!git_log.exists(), "git should not have been called");
}

#[test]
fn round2_point_3_wait_for_agent_pins_profile_id_on_tab_status() {
    let world = World::new();
    world.app.set(|s| {
        s.program = "agy".into();
        s.states = vec!["running"];
        s.profile = Some(json!({
            "profile_id": "profile-pin-status",
            "name": "Work",
            "auth_source": "native"
        }));
    });
    script(
        &world.dir.join("bin/agy"),
        &format!(
            "if [ \"$1\" = \"models\" ]; then\n\
               printf 'gemini-helium-high\\tGemini Helium (High)\\n'\n\
               exit 0\n\
             fi\n\
             {STAYS}"
        ),
    );
    let req = Request {
        name: "pin-status".into(),
        role: Some("worker".into()),
        ..Request::default()
    };
    world.run(&req).expect("role worker starts");
    let status_reqs: Vec<_> = world
        .app
        .state
        .lock()
        .unwrap()
        .requests
        .iter()
        .filter(|r| r["method"] == "tab.status")
        .cloned()
        .collect();
    assert!(!status_reqs.is_empty(), "expected at least one tab.status");
    for req in status_reqs {
        assert_eq!(
            req["params"]["profile_id"], "profile-pin-status",
            "tab.status must pin profile_id: {req}"
        );
    }
}

#[test]
fn round2_point_5_model_flag_checked_offline_and_no_role_preserves_error_order() {
    // `--role worker --model=-x` rejects offline before calling `profile.current`.
    let world = World::new();
    let req = Request {
        name: "bad-model".into(),
        role: Some("worker".into()),
        model: Some("-x".into()),
        ..Request::default()
    };
    let err = world.run(&req).expect_err("bad --model must fail");
    assert!(err.contains("not a valid model"), "{err}");
    assert!(
        !world.app.methods().iter().any(|m| m == "profile.current"),
        "{:?}",
        world.app.methods()
    );

    // Without `--role`, bad cwd + bad agent reports `unknown agent` first (matching main).
    let tab_world = World::new();
    let missing = tab_world.dir.join("does-not-exist");
    let tab_req = new_work::TabOpenRequest {
        cwd: missing.to_str().unwrap().into(),
        agent: Some("bogus".into()),
        ..new_work::TabOpenRequest::default()
    };
    let err = new_work::open_in_folder(&tab_req, &tab_world.env())
        .expect_err("bad agent must fail before cwd");
    assert!(err.contains("unknown agent"), "{err}");
}

#[test]
fn round2_point_6_reviewer_lost_tab_open_reply_reports_read_only_false() {
    let world = World::new();
    let plain = world.dir.join("plain");
    fs::create_dir_all(&plain).unwrap();
    world.app.set(|s| {
        s.lost = true;
    });
    script(
        &world.dir.join("bin/codex"),
        &format!(
            "if [ \"$1\" = \"debug\" ] && [ \"$2\" = \"models\" ]; then\n\
               printf '%s' '{{\"models\":[{{\"slug\":\"gpt-6.3-astra\",\"display_name\":\"Astra\",\"supported_reasoning_levels\":[{{\"effort\":\"persistent\"}}]}}]}}'\n\
               exit 0\n\
             fi\n\
             {STAYS}"
        ),
    );
    let out = program(
        &world,
        &[
            "tab",
            "open",
            "--cwd",
            plain.to_str().unwrap(),
            "--role",
            "reviewer",
            "--writable",
            "--json",
        ],
    )
    .env(
        "PATH",
        format!("{}:/usr/bin:/bin", world.dir.join("bin").display()),
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stderr.contains("read_only: false"), "{stderr}");
    let err_json: Value = serde_json::from_str(&stdout).expect("JSON on stdout");
    assert_eq!(err_json["outcome"], "unknown", "{err_json}");
    assert_eq!(err_json["read_only"], false, "{err_json}");
    assert_eq!(err_json["role"], "reviewer", "{err_json}");
}

#[test]
fn round3_point_4_without_role_preserves_main_error_order() {
    // `wt new a/b --agent bad` reports unknown agent before worktree name error.
    let world = World::new();
    let req = Request {
        name: "a/b".into(),
        agent: Some("bad".into()),
        ..Request::default()
    };
    let err = world.run(&req).expect_err("must fail");
    assert!(err.contains("unknown agent"), "{err}");

    // `tab open --cwd /nonexistent --agent codex --model gpt-5 --effort persistent`
    // reports unsupported effort before missing cwd (CLI and MCP).
    let tab_world = World::new();
    script(
        &tab_world.dir.join("bin/codex"),
        "if [ \"$1\" = \"debug\" ] && [ \"$2\" = \"models\" ]; then\n\
           printf '%s' '{\"models\":[{\"slug\":\"gpt-5\",\"display_name\":\"GPT-5\",\"supported_reasoning_levels\":[{\"effort\":\"low\"},{\"effort\":\"high\"}]}]}'\n\
           exit 0\n\
         fi\nexit 0",
    );
    let missing = tab_world.dir.join("does-not-exist");
    let tab_req = new_work::TabOpenRequest {
        cwd: missing.to_str().unwrap().into(),
        agent: Some("codex".into()),
        model: Some("gpt-5".into()),
        effort: Some("persistent".into()),
        ..new_work::TabOpenRequest::default()
    };
    let err = new_work::open_in_folder(&tab_req, &tab_world.env()).expect_err("must fail");
    assert!(
        err.contains("persistent") && err.contains("not supported"),
        "{err}"
    );

    // Same order via `rusterm mcp`.
    let mut child = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .arg("mcp")
        .alone()
        .env("RUSTERM_SOCKET", &tab_world.app.socket)
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", tab_world.dir.join("bin").display()),
        )
        .env("HOME", tab_world.dir.join("home"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "rusterm_open_tab",
            "arguments": {
                "cwd": missing.to_str().unwrap(),
                "agent": "codex",
                "model": "gpt-5",
                "effort": "persistent"
            }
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
    let reply: Value = serde_json::from_str(&line).unwrap();
    let text = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        text.contains("persistent") && text.contains("not supported"),
        "{reply}"
    );
}

#[test]
fn round3_point_5_role_rejects_empty_prompt_and_bad_effort_before_profile_current() {
    let world = World::new();
    let req = Request {
        name: "empty-prompt".into(),
        role: Some("worker".into()),
        prompt: Some(String::new()),
        ..Request::default()
    };
    let err = world.run(&req).expect_err("empty prompt must fail");
    assert!(err.contains("empty"), "{err}");
    assert!(
        !world.app.methods().iter().any(|m| m == "profile.current"),
        "{:?}",
        world.app.methods()
    );

    let req = Request {
        name: "bad-effort".into(),
        role: Some("worker".into()),
        effort: Some("123".into()),
        ..Request::default()
    };
    let err = world.run(&req).expect_err("bad effort must fail");
    assert!(err.contains("effort"), "{err}");
    assert!(
        !world.app.methods().iter().any(|m| m == "profile.current"),
        "{:?}",
        world.app.methods()
    );
}

#[test]
fn round4_point_1_tab_open_role_resolves_symlink_cwd_once() {
    let dir = Dir::new();
    let dir_a = dir.join("dir-a");
    let dir_b = dir.join("dir-b");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    let link = dir.join("target-link");
    symlink(&dir_a, &link).unwrap();

    let bin = dir.join("bin");
    script(
        &bin.join("codex"),
        "if [ \"$1\" = \"debug\" ] && [ \"$2\" = \"models\" ]; then\n\
           printf '%s' '{\"models\":[{\"slug\":\"gpt-6.3-astra\",\"display_name\":\"Astra\",\"supported_reasoning_levels\":[{\"effort\":\"persistent\"}]}]}'\n\
           exit 0\n\
         fi\n\
         exit 0",
    );

    let socket = dir.join("flip.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let link_bg = link.clone();
    let dir_b_bg = dir_b.clone();
    let server = thread::spawn(move || {
        let mut opened_cwd = None;
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let reply = match req["method"].as_str().unwrap() {
                "profile.current" => {
                    // Flip the symlink while `profile.current` is in flight.
                    let _ = fs::remove_file(&link_bg);
                    symlink(&dir_b_bg, &link_bg).unwrap();
                    json!({
                        "id": req["id"],
                        "ok": true,
                        "result": {
                            "profile_id": "default",
                            "name": "Default",
                            "auth_source": "native"
                        }
                    })
                }
                "tab.open" => {
                    opened_cwd = req["params"]["cwd"].as_str().map(str::to_owned);
                    json!({
                        "id": req["id"],
                        "ok": false,
                        "error": "stop-after-capture",
                        "outcome": "not_done"
                    })
                }
                other => panic!("unexpected RPC {other}"),
            };
            writeln!(stream, "{reply}").unwrap();
        }
        opened_cwd
    });

    let env = Env {
        socket,
        cwd: dir.0.clone(),
        exe: PathBuf::from(env!("CARGO_BIN_EXE_rusterm")),
        temp: dir.0.clone(),
        git_env: Vec::new(),
        fetch_limit: Duration::from_secs(5),
        launch_limit: Duration::from_secs(5),
        settle: Duration::from_millis(200),
        catalog: rusterm::agent_catalog::Env {
            path: Some(OsString::from(&bin)),
            cache_dir: Some(dir.join("cache")),
            auth_source: None,
            claude_program: None,
            timeout: Duration::from_secs(5),
            ttl: Duration::from_secs(24 * 60 * 60),
            now: 1_798_675_200,
            extra_env: Vec::new(),
        },
    };
    let req = new_work::TabOpenRequest {
        cwd: link.to_str().unwrap().into(),
        role: Some("reviewer".into()),
        writable: true,
        ..new_work::TabOpenRequest::default()
    };
    let _ = new_work::open_in_folder(&req, &env);
    let opened_cwd = server.join().unwrap().expect("tab.open called");
    assert_eq!(
        PathBuf::from(opened_cwd),
        fs::canonicalize(&dir_a).unwrap(),
        "tab.open must use the directory resolved before profile.current"
    );
}

#[test]
fn round4_point_3_wt_new_without_role_reports_effort_before_empty_prompt() {
    let world = World::new();
    script(
        &world.dir.join("bin/codex"),
        "if [ \"$1\" = \"debug\" ] && [ \"$2\" = \"models\" ]; then\n\
           printf '%s' '{\"models\":[{\"slug\":\"gpt-5\",\"display_name\":\"GPT-5\",\"supported_reasoning_levels\":[{\"effort\":\"low\"},{\"effort\":\"high\"}]}]}'\n\
           exit 0\n\
         fi\nexit 0",
    );
    let req = Request {
        name: "fix".into(),
        agent: Some("codex".into()),
        model: Some("gpt-5".into()),
        effort: Some("persistent".into()),
        prompt: Some(String::new()),
        ..Request::default()
    };
    let err = world.run(&req).expect_err("must fail");
    assert!(
        err.contains("persistent") && err.contains("not supported"),
        "{err}"
    );

    // Same order via `rusterm mcp` `rusterm_new_worktree`.
    let mut child = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .arg("mcp")
        .alone()
        .env("RUSTERM_SOCKET", &world.app.socket)
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", world.dir.join("bin").display()),
        )
        .env("HOME", world.dir.join("home"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let rpc = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "rusterm_new_worktree",
            "arguments": {
                "name": "fix",
                "agent": "codex",
                "model": "gpt-5",
                "effort": "persistent",
                "prompt": ""
            }
        }
    });
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "{rpc}").unwrap();
        stdin.flush().unwrap();
    }
    drop(child.stdin.take());
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    let _ = child.wait();
    let reply: Value = serde_json::from_str(&line).unwrap();
    let text = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        text.contains("persistent") && text.contains("not supported"),
        "{reply}"
    );
}

#[test]
fn wt_new_and_tab_open_role_planner_launch_claude_opus_high_and_report_read_only_false() {
    // 1. wt new --role planner uses built-in default (claude, opus, high) and
    // reports read_only: false in both text and JSON.
    let wt_world = World::new();
    wt_world.app.set(|s| {
        s.program = "claude".into();
        s.states = vec!["running"];
    });
    let wt_req = Request {
        name: "role-planner".into(),
        role: Some("planner".into()),
        ..Request::default()
    };
    let started = wt_world.run(&wt_req).expect("role planner starts");
    assert_eq!(started.agent, "claude");
    assert_eq!(started.role, Some(rusterm::roles::AgentRole::Planner));
    assert_eq!(started.json()["role"], "planner");
    assert_eq!(started.json()["read_only"], false);
    assert!(
        started.text().contains("read_only: false"),
        "{}",
        started.text()
    );
    assert!(
        !started.text().contains("until #515"),
        "planner output must not say until #515: {}",
        started.text()
    );
    let wt_args = wt_world.args();
    assert!(wt_args.iter().any(|a| a == "--model=opus"), "{wt_args:?}");
    assert!(wt_args.iter().any(|a| a == "--effort=high"), "{wt_args:?}");

    // 2. tab open --cwd --role planner uses the same default and reports read_only: false.
    let tab_world = World::new();
    let plain = tab_world.dir.join("plain");
    fs::create_dir_all(&plain).unwrap();
    tab_world.app.set(|s| {
        s.program = "claude".into();
        s.states = vec!["running"];
    });
    let tab_req = new_work::TabOpenRequest {
        cwd: plain.to_str().unwrap().into(),
        role: Some("planner".into()),
        ..new_work::TabOpenRequest::default()
    };
    let opened =
        new_work::open_in_folder(&tab_req, &tab_world.env()).expect("tab open role planner");
    assert_eq!(opened.agent, "claude");
    assert_eq!(opened.role, Some(rusterm::roles::AgentRole::Planner));
    assert_eq!(opened.json()["role"], "planner");
    assert_eq!(opened.json()["read_only"], false);
    assert!(
        opened.text().contains("read_only: false"),
        "{}",
        opened.text()
    );
    assert!(
        !opened.text().contains("until #515"),
        "planner output must not say until #515: {}",
        opened.text()
    );
    let tab_args = tab_world.args();
    assert!(tab_args.iter().any(|a| a == "--model=opus"), "{tab_args:?}");
    assert!(
        tab_args.iter().any(|a| a == "--effort=high"),
        "{tab_args:?}"
    );

    // 3. Profile override and flag override apply in the same order as other roles.
    let ov_world = World::new();
    let ov_dir = ov_world.dir.join("ov");
    fs::create_dir_all(&ov_dir).unwrap();
    ov_world.app.set(|s| {
        s.program = "claude".into();
        s.states = vec!["running"];
        s.profile = Some(json!({
            "profile_id": "default",
            "name": "Default",
            "auth_source": "native",
            "roles": {
                "planner": {
                    "agent": "claude",
                    "model": "sonnet",
                    "effort": "medium",
                    "source": "profile"
                }
            }
        }));
    });
    let ov_req = new_work::TabOpenRequest {
        cwd: ov_dir.to_str().unwrap().into(),
        role: Some("planner".into()),
        effort: Some("low".into()),
        ..new_work::TabOpenRequest::default()
    };
    let ov_opened = new_work::open_in_folder(&ov_req, &ov_world.env()).expect("override opens");
    assert_eq!(ov_opened.json()["role"], "planner");
    assert_eq!(ov_opened.json()["read_only"], false);
    let ov_args = ov_world.args();
    assert!(ov_args.iter().any(|a| a == "--model=sonnet"), "{ov_args:?}");
    assert!(ov_args.iter().any(|a| a == "--effort=low"), "{ov_args:?}");

    // 4. Failure after tab open reports read_only: false for planner too.
    let fail_world = World::new();
    let fail_dir = fail_world.dir.join("fail");
    fs::create_dir_all(&fail_dir).unwrap();
    fail_world.app.set(|s| {
        s.program = "shell".into();
        s.states = vec!["idle"];
    });
    script(&fail_world.dir.join("bin/claude"), "exit 1");
    let out = program(
        &fail_world,
        &[
            "tab",
            "open",
            "--cwd",
            fail_dir.to_str().unwrap(),
            "--role",
            "planner",
            "--json",
        ],
    )
    .env(
        "PATH",
        format!("{}:/usr/bin:/bin", fail_world.dir.join("bin").display()),
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stderr.contains("read_only: false"), "{stderr}");
    assert!(
        !stderr.contains("until #515"),
        "planner failure must not say until #515: {stderr}"
    );
    let err_json: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("expected JSON on stdout for planner failure ({e}): {stdout}"));
    assert_eq!(err_json["read_only"], false, "{err_json}");
    assert_eq!(err_json["role"], "planner", "{err_json}");
}
