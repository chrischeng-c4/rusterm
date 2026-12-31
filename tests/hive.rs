//! Real CLI, daemon, SQLite and Git. Only providers are fixtures. No login,
//! live Rusterm socket, external repository or hosted model is used.
#[path = "support/home.rs"]
mod home;

use home::Alone;
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static N: AtomicUsize = AtomicUsize::new(0);

const FAKE: &str = r#"#!/bin/sh
set -e
test -z "$ANTHROPIC_API_KEY$OPENAI_API_KEY$GEMINI_API_KEY" || exit 66
p=$(basename "$0")
case "$p $1" in
    'claude auth') echo '{"loggedIn":true}'; exit 0 ;;
    'codex login'|'agy login') exit 0 ;;
    'claude -p'|'codex exec'|'agy --input-format') ;;
    *) exit 48 ;;
esac
body=$(cat)
verdict=done
case "$body" in
    *NO_PERMISSION*) echo 'Tool requires approval in headless mode' >&2 ;;
    *MISSING_FIELDS*) echo '{"event":"result","result":{"status":"SUCCESS"}}'; exit 0 ;;
    *CHECK_QUOTA*) echo 'rate limit' >&2; exit 1 ;;
    *NEED_USER*) case "$body" in *proceed-now*) : ;; *) verdict=blocked ;; esac ;;
esac
case "$PWD" in
    *-backend) echo backend > backend.txt; sleep .3 ;;
    *-frontend) echo frontend > frontend.txt; sleep .3 ;;
    *-left) echo left > original.txt ;;
    *-right) echo right > original.txt ;;
    *-badref) git -c user.name=fake -c user.email=fake@example.org commit --allow-empty -qm other ;;
    *-dwell) { sleep .3; echo "$$"; } > "$HOME/worker-pid.new"; mv "$HOME/worker-pid.new" "$HOME/worker-pid"; sleep 20 ;;
    *-rogue) echo forbidden > illegal.txt ;;
    *-delay) sleep .35 ;;
    *-slow) sleep 1.5 ;;
    *-develop) case "$body" in *'evidence reject'*|*'Check exit status: 1'*) echo corrected >> change.txt ;; *) echo initial > change.txt ;; esac ;;
    *-review) case "$body" in *PERMANENT*) verdict=reject ;; *REVISE*) grep -q corrected change.txt || verdict=reject ;; esac ;;
esac
reply="{\"status\":\"$verdict\",\"summary\":\"$p evidence $verdict\"}"
case $p in
    claude)
        echo '{"type":"system","subtype":"init"}'
        echo "{\"type\":\"result\",\"subtype\":\"success\",\"structured_output\":$reply}"
        ;;
    codex)
        echo '{"type":"item.completed","item":{"type":"agent_message","text":"{\"status\":\"done\",\"summary\":\"codex evidence\"}"}}'
        echo '{"type":"turn.completed"}'
        ;;
    agy)
        echo "{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"structured_output\":$reply}}"
        ;;
esac
"#;

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    server: Option<Child>,
}

impl Fixture {
    fn new() -> Self {
        // The window runs in this process. Set this before it is opened.
        static ENABLE: std::sync::Once = std::sync::Once::new();
        ENABLE.call_once(|| std::env::set_var("RUSTERM_HIVE", "1"));
        let root = PathBuf::from(format!(
            "/private/tmp/ht-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let repo = root.join("example repo");
        fs::create_dir(&repo).unwrap();
        let mut this = Self {
            root,
            repo,
            server: None,
        };
        let bin = this.root.join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        for name in ["claude", "codex", "agy"] {
            let path = bin.join(name);
            fs::write(&path, FAKE).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        this.git(&["init", "-q"]);
        fs::write(this.repo.join("original.txt"), "unchanged").unwrap();
        this.git(&["add", "."]);
        this.git(&["commit", "-qm", "initial"]);
        this.start();
        this
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("/usr/bin/git")
            .alone()
            .env("HOME", &self.root)
            .env("PATH", "/usr/bin:/bin")
            .args(["-c", "user.name=Local", "-c", "user.email=test@example.org"])
            .current_dir(&self.repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }
    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_rusterm"));
        c.current_dir(&self.repo)
            .alone()
            .env("HOME", &self.root)
            .env("PATH", "/usr/bin:/bin")
            .env("RUSTERM_PTY_SOCKET", self.root.join("socket"))
            .env("RUSTERM_HIVE_HOME", self.root.join("store"))
            .env("RUSTERM_HIVE", "1");
        if let Some(path) = std::env::var_os("LLVM_PROFILE_FILE") {
            c.env("LLVM_PROFILE_FILE", path);
        }
        for name in ["ANTHROPIC_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY"] {
            c.env(name, "sentinel");
        }
        c
    }

    fn start(&mut self) {
        let mut child = self.command().args(["daemon", "serve"]).spawn().unwrap();
        let start = Instant::now();
        while !self.root.join("socket").exists() {
            assert!(child.try_wait().unwrap().is_none() && start.elapsed().as_secs() < 5);
            std::thread::sleep(Duration::from_millis(20));
        }
        self.server = Some(child);
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.server.take() {
            let _ = self.command().args(["daemon", "stop"]).output();
            let _ = child.wait();
        }
    }

    fn call(&self, args: &[&str]) -> Result<Value, String> {
        let out = self.command().arg("pipeline").args(args).output().unwrap();
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned());
        }
        Ok(serde_json::from_slice(&out.stdout).unwrap())
    }

    fn request(&self, args: &[&str]) -> Value {
        self.call(args).unwrap()
    }

    fn init(&self, provider: &str, script: &str) -> Value {
        self.request(&[
            "init",
            "--provider",
            provider,
            "--",
            "/bin/sh",
            "-c",
            script,
        ])
    }

    fn submit(&self, tasks: Value, key: &str) -> String {
        let path = self.root.join("pipeline.json");
        fs::write(&path, json!({"name":"sample","tasks":tasks}).to_string()).unwrap();
        self.request(&["submit", path.to_str().unwrap(), "--key", key])["id"]
            .as_str()
            .unwrap()
            .into()
    }

    fn wait(&self, id: &str, status: &str) -> Value {
        let start = Instant::now();
        loop {
            let result = self.request(&["status", id]);
            if result["status"] == status {
                return result;
            }
            assert!(
                matches!(result["status"].as_str(), Some("running" | "queued"))
                    && start.elapsed().as_secs() < 20,
                "wanted {status}: {result:#}"
            );
            std::thread::sleep(Duration::from_millis(35));
        }
    }

    /// Waits until the attempt of `task` is saved as `status`. The engine drops
    /// the worker from its list before it saves the end, so after this a
    /// resume is allowed. A fixed sleep here would only be a guess.
    fn wait_attempt(&self, id: &str, task: &str, status: &str) -> Value {
        let start = Instant::now();
        loop {
            let run = self.request(&["status", id]);
            let saved = run["attempts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["task"] == task && a["status"] == status);
            if saved {
                return run;
            }
            assert!(
                start.elapsed().as_secs() < 20,
                "the attempt of {task} did not reach {status}: {run:#}"
            );
            std::thread::sleep(Duration::from_millis(35));
        }
    }

    /// Waits until a resume that the window sends on a thread of its own has
    /// arrived. Until then the run is paused as before, which [`Self::wait`]
    /// takes for the end. A request that is lost fails here.
    fn wait_resumed(&self, id: &str) {
        let start = Instant::now();
        loop {
            let run = self.request(&["status", id]);
            if run["status"] != "paused" || run["attempts"].as_array().unwrap().len() > 1 {
                return;
            }
            assert!(
                start.elapsed().as_secs() < 20,
                "the resume request did not arrive: {run:#}"
            );
            std::thread::sleep(Duration::from_millis(35));
        }
    }

    fn mcp(&self, name: &str, arguments: Value) -> Value {
        let result = self.mcp_result(name, arguments);
        assert_eq!(result["isError"], false, "{result}");
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }
    fn mcp_result(&self, name: &str, arguments: Value) -> Value {
        let mut child = self
            .command()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(),"{}",json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}})).unwrap();
        let response: Value =
            serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap();
        response["result"].clone()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop();
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn parallel_cross_provider_dispatch_is_idempotent_and_detached() {
    let mut f = Fixture::new();
    let setup = f.init("claude", "test -f backend.txt && test -f frontend.txt");
    let mut cfg = setup["config"].clone();
    cfg["roles"]["dev"]["profile"] = json!("codex");
    cfg["roles"]["reviewer"]["profile"] = json!("agy");
    fs::write(setup["path"].as_str().unwrap(), cfg.to_string()).unwrap();
    let tasks = json!([
        {"id":"spec","role":"sa"},
        {"id":"backend","role":"dev","needs":["spec"]},
        {"id":"frontend","role":"dev","needs":["spec"]},
        {"id":"test","check":"project-tests","needs":["backend","frontend"]},
        {"id":"review","role":"reviewer","needs":["test"]}
    ]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let id = f.submit(tasks.clone(), "same");
    assert_eq!(id, f.submit(tasks, "same"));
    let done = f.wait(&id, "passed");
    let attempts = done["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 5);
    assert_eq!(attempts[1]["start_head"], attempts[2]["start_head"]);
    assert_eq!(attempts[1]["profile"], "codex");
    assert_eq!(attempts[4]["profile"], "agy");
    let result = PathBuf::from(done["result"].as_str().unwrap());
    for name in ["frontend.txt", "backend.txt"] {
        assert!(result.join(name).is_file());
        assert!(!f.repo.join(name).exists());
    }
    assert_eq!(base, f.git(&["rev-parse", "HEAD"]));
    assert!(f.git(&["status", "--porcelain"]).is_empty());
    f.stop();
    f.start();
    assert_eq!(done, f.request(&["status", &id]));
    assert_eq!(f.mcp("rusterm_pipeline_list", json!({}))[0]["id"], id);
    // An error does not claim that nothing was done: nobody has said so.
    let error = f.mcp_result("rusterm_pipeline_cancel", json!({"id": "nothing"}));
    assert_eq!(error["isError"], true, "{error}");
    assert_eq!(error["structuredContent"], Value::Null, "{error}");
    assert!(f.call(&["resume", &id]).is_err());
}

#[test]
fn single_profile_template_correction_and_budget() {
    let f = Fixture::new();
    f.init("claude", "test -f change.txt");
    for (goal, state, rounds) in [("REVISE", "passed", 1), ("PERMANENT", "failed", 2)] {
        let run = f.mcp(
            "rusterm_pipeline_submit",
            json!({"project":f.repo,"template":"crew-ship-local","goal":goal}),
        );
        let done = f.wait(run["id"].as_str().unwrap(), state);
        assert_eq!(done["corrections"], rounds);
        assert_eq!(done["attempts"].as_array().unwrap().len(), 5 + rounds * 3);
    }
}

#[test]
fn invalid_submissions_pause_permission_and_decision() {
    let f = Fixture::new();
    f.init("agy", "exit 0");
    assert!(f.call(&["init", "--provider", "agy"]).is_err());
    assert_eq!(
        f.request(&["profiles", "--probe", "agy"])["available"],
        true
    );
    for tasks in [
        json!([{"id":"dup","role":"dev"},{"id":"dup","role":"dev"}]),
        json!([{"id":"x","role":"sa","needs":["y"]},{"id":"y","role":"sa","needs":["x"]}]),
        json!([{"id":"x","role":"dev"}]),
        json!([{"id":"x","check":"nope"}]),
        json!([{"id":"x","role":"sa","command":"whoami"}]),
    ] {
        let path = f.root.join("invalid.json");
        fs::write(&path, json!({"name":"bad","tasks":tasks}).to_string()).unwrap();
        assert!(f.call(&["submit", path.to_str().unwrap()]).is_err());
    }
    assert_eq!(f.request(&["list"]), json!([]));
    for (prompt, reason) in [
        ("NO_PERMISSION", "permission"),
        ("MISSING_FIELDS", "verdict"),
        ("CHECK_QUOTA", "Quota"),
    ] {
        let id = f.submit(json!([{"id":"a","role":"sa","prompt":prompt}]), prompt);
        let paused = f.wait(&id, "paused");
        assert!(
            paused["reason"].as_str().unwrap().contains(reason),
            "{paused}"
        );
        assert_eq!(f.request(&["cancel", &id])["status"], "cancelled");
    }
    let id = f.submit(json!([{"id":"rogue","role":"sa"}]), "readonly");
    assert!(f.wait(&id, "paused")["reason"]
        .as_str()
        .unwrap()
        .contains("Read-only"));
    let id=f.submit(json!([{"id":"unchanged","role":"dev"},{"id":"t","check":"project-tests","needs":["unchanged"]},{"id":"r","role":"reviewer","needs":["t"]}]),"no-changes");
    assert!(f.wait(&id, "paused")["reason"]
        .as_str()
        .unwrap()
        .contains("no changes"));
    let id = f.submit(
        json!([{"id":"a","role":"sa","prompt":"NEED_USER"}]),
        "decision",
    );
    f.wait(&id, "paused");
    f.request(&["resume", &id, "--answer", "proceed-now"]);
    assert_eq!(
        f.wait(&id, "passed")["attempts"].as_array().unwrap().len(),
        2
    );
}

#[test]
fn cancel_reaps_groups_and_restart_requires_explicit_retry() {
    let mut f = Fixture::new();
    f.init("claude", "true");
    let id = f.submit(json!([{"id":"dwell","role":"sa"}]), "dwell");
    let file = f.root.join("worker-pid");
    let start = Instant::now();
    while !file.exists() {
        assert!(start.elapsed().as_secs() < 8);
        std::thread::sleep(Duration::from_millis(30));
    }
    let pid: i32 = fs::read_to_string(&file).unwrap().trim().parse().unwrap();
    f.stop();
    // SAFETY: signal zero tests existence without sending a signal.
    assert_ne!(unsafe { libc::kill(pid, 0) }, 0);
    f.start();
    let paused = f.wait(&id, "paused");
    assert_eq!(paused["attempts"][0]["status"], "paused");
    assert_eq!(f.request(&["cancel", &id])["status"], "cancelled");
    let next = f.submit(
        json!([{"id":"slow","role":"sa"},{"id":"after","role":"sa","needs":["slow"]}]),
        "pause",
    );
    f.wait(&next, "running");
    f.request(&["pause", &next]);
    f.wait_attempt(&next, "slow", "passed");
    let paused = f.wait(&next, "paused");
    assert_eq!(paused["states"]["after"], "queued");
    f.request(&["resume", &next]);
    f.wait(&next, "passed");
}

use weave_desktop::testing::Harness;

impl Fixture {
    fn ui(&self) -> Harness {
        let socket = self.root.join("socket");
        let client = rusterm::daemon_client::DaemonClient::connect(&socket).unwrap();
        let mut opts = rusterm::terminal::SpawnOptions::new("/bin/sh", &self.repo)
            .args(["-c", "read wait"])
            .env("PATH", "/usr/bin:/bin");
        opts.alone();
        client
            .spawn_session(rusterm::daemon::SpawnSessionRequest::from_options(
                "fixture".into(),
                opts,
                true,
            ))
            .unwrap();
        let mut ui = Harness::open(1024., 680., move |wake| {
            rusterm::live_app_with_daemon(
                move || wake.wake(),
                || unreachable!(),
                surface_platform::Clipboard::memory(),
                None,
                std::sync::Arc::new(rusterm::notify::NoopNotifier),
                socket,
            )
        });
        ui.draw();
        ui.draw();
        ui
    }
}

fn wait_id(h: &mut Harness, id: &str) {
    h.wait(id, Duration::from_secs(6), |h| {
        h.runtime().dom().by_id(id).is_some()
    });
    h.draw();
}

fn click(h: &mut Harness, id: &str) {
    wait_id(h, id);
    let bounds = |id: &str| {
        let node = h.runtime().dom().by_id(id).unwrap();
        h.runtime().computed().unwrap().nodes[node.index()].bounds
    };
    let r = bounds(id);
    assert!(r.width > 0. && r.height > 0., "{id} collapsed {r:?}");
    if h.runtime().dom().by_id("hive-dialog").is_some() {
        let b = bounds("hive-dialog");
        assert!(
            r.x >= b.x
                && r.y >= b.y
                && r.x + r.width <= b.x + b.width + 1.
                && r.y + r.height <= b.y + b.height + 1.,
            "{id} outside panel {r:?} {b:?}"
        );
    }
    h.runtime_mut().activate(id).unwrap();
    h.draw();
}

fn wait_text(h: &mut Harness, needle: &str) {
    h.wait(needle, Duration::from_secs(5), |h| {
        let dom = h.runtime().dom();
        let mut stack = vec![dom.by_id("hive-dialog").unwrap()];
        while let Some(node) = stack.pop() {
            let item = dom.get(node).unwrap();
            if item.name().contains(needle) {
                return true;
            }
            stack.extend(dom.children(node));
        }
        false
    });
}

#[test]
fn native_profiles_are_local_and_save_selected_role_limits() {
    let f = Fixture::new();
    let mut h = f.ui();
    click(&mut h, "app-settings-button");
    click(&mut h, "app-agent-profiles");
    click(&mut h, "hive-init-codex");
    click(&mut h, "hive-less");
    click(&mut h, "hive-profile-0");
    click(&mut h, "hive-more");
    click(&mut h, "hive-role-config");
    click(&mut h, "hive-project-less");
    click(&mut h, "hive-project-more");
    click(&mut h, "hive-assign-0");
    click(&mut h, "hive-access-0");
    click(&mut h, "hive-save");
    wait_text(&mut h, "Agent profiles saved");
    let cfg = f.request(&["profiles"])["config"].clone();
    assert_eq!(cfg["profiles"]["codex"]["max_parallel"], 1);
    assert_eq!(cfg["profiles"]["agy"]["max_parallel"], 3);
    assert_eq!(cfg["roles"]["dev"]["profile"], "agy");
    assert_eq!(cfg["roles"]["dev"]["access"], "review");
    click(&mut h, "hive-config-path");
    click(&mut h, "hive-switch");
    wait_text(&mut h, "No local runs");
    click(&mut h, "hive-close");
    assert!(h.runtime().dom().by_id("hive-dialog").is_none());
}

#[test]
fn native_board_reads_reports_and_resumes_without_a_gui_control_socket() {
    let f = Fixture::new();
    f.init("claude", "true");
    let id = f.submit(
        json!([{"id":"ask","role":"sa","prompt":"NEED_USER"}]),
        "ask",
    );
    f.wait(&id, "paused");
    let mut h = f.ui();
    click(&mut h, "hive-button");
    click(&mut h, "hive-run-0");
    click(&mut h, "hive-task-0");
    click(&mut h, "hive-copy-output");
    click(&mut h, "hive-view-output");
    click(&mut h, "hive-copy-attempt");
    click(&mut h, "hive-copy-report");
    click(&mut h, "hive-back");
    click(&mut h, "hive-copy-id");
    click(&mut h, "hive-copy-head");
    click(&mut h, "hive-cancel");
    click(&mut h, "hive-keep");
    for _ in 0..24 {
        if h.runtime().focused() == Some("hive-answer") {
            break;
        }
        h.runtime_mut()
            .dispatch(surface_app::Event::FocusNext { reverse: false })
            .unwrap();
        h.draw();
    }
    assert_eq!(h.runtime().focused(), Some("hive-answer"));
    h.runtime_mut()
        .dispatch(surface_app::Event::Text("proceed-now".into()))
        .unwrap();
    h.draw();
    click(&mut h, "hive-resume");
    f.wait_resumed(&id);
    f.wait(&id, "passed");
    click(&mut h, "hive-refresh");
    wait_text(&mut h, "passed");
    click(&mut h, "hive-view-output");
    click(&mut h, "hive-older");
    wait_text(&mut h, "Attempt 1 / 2");
    click(&mut h, "hive-newer");
    wait_text(&mut h, "Attempt 2 / 2");
    click(&mut h, "hive-back");
    click(&mut h, "hive-switch");
    click(&mut h, "hive-profile-1");
    click(&mut h, "hive-probe");
    wait_text(&mut h, "claude login available");
    click(&mut h, "hive-close");
}

#[test]
fn conflicts_preserve_the_users_dirty_checkout_and_all_attempts() {
    let f = Fixture::new();
    f.init("claude", "false");
    fs::write(f.repo.join("original.txt"), "uncommitted changes").unwrap();
    let id = f.submit(
        json!([
            {"id":"left","role":"dev"},
            {"id":"right","role":"dev"},
            {"id":"test","check":"project-tests","needs":["left","right"]},
            {"id":"verify","role":"reviewer","needs":["test"]}
        ]),
        "conflict",
    );
    let run = f.wait(&id, "paused");
    assert!(
        run["reason"].as_str().unwrap().contains("merge-tree"),
        "{run}"
    );
    assert_eq!(run["attempts"].as_array().unwrap().len(), 2);
    assert_eq!(run["states"]["test"], "queued");
    let paused = run["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["status"] == "paused")
        .unwrap();
    assert!(PathBuf::from(paused["worktree"].as_str().unwrap())
        .join("original.txt")
        .is_file());
    assert_eq!(
        f.git(&["rev-parse", &format!("refs/rusterm/hive/{id}")])
            .trim(),
        run["head"].as_str().unwrap()
    );
    assert_eq!(
        fs::read_to_string(f.repo.join("original.txt")).unwrap(),
        "uncommitted changes"
    );
    let changed = f.submit(json!([{"id":"badref","role":"sa"}]), "changed-head");
    assert!(f.wait(&changed, "paused")["reason"]
        .as_str()
        .unwrap()
        .contains("Git HEAD"));
}

#[test]
fn slots_apply_across_runs_cancel_releases_capacity_and_policy_changes_pause() {
    let f = Fixture::new();
    let settings = f.init("claude", "true");
    let mut cfg = settings["config"].clone();
    let path = settings["path"].as_str().unwrap();
    cfg["profiles"]["claude"]["max_parallel"] = json!(1);
    fs::write(path, cfg.to_string()).unwrap();
    let dwell = f.submit(json!([{"id":"dwell","role":"sa"}]), "first");
    let deadline = Instant::now() + Duration::from_secs(6);
    while !f.root.join("worker-pid").exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(40));
    }
    let waiting = f.submit(json!([{"id":"second","role":"sa"}]), "next");
    let collision = f.call(&[
        "submit",
        f.root.join("pipeline.json").to_str().unwrap(),
        "--key",
        "first",
    ]);
    assert!(collision.unwrap_err().contains("different pipeline"));
    assert_eq!(
        f.mcp("rusterm_pipeline_status", json!({"id":waiting}))["status"],
        "queued"
    );
    f.mcp("rusterm_pipeline_pause", json!({"id":dwell}));
    assert!(f.call(&["resume", &dwell]).unwrap_err().contains("settle"));
    f.mcp("rusterm_pipeline_cancel", json!({"id":dwell}));
    f.wait(&waiting, "passed");
    assert!(f.call(&["cancel", &dwell]).is_err());
    assert!(f.call(&["pause", &waiting]).is_err());
    assert!(f.call(&["status", "bogus"]).is_err());
    assert_eq!(
        f.request(&["list", "--project", "."])
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let a = f.submit(
        json!([{"id":"delay","role":"sa"},{"id":"dependent","role":"sa","needs":["delay"]}]),
        "pin",
    );
    f.wait(&a, "running");
    let previous = cfg.clone();
    cfg["roles"]["sa"]["profile"] = json!("agy");
    fs::write(path, cfg.to_string()).unwrap();
    let blocked = f.wait(&a, "paused");
    assert!(blocked["reason"]
        .as_str()
        .unwrap()
        .contains("configuration changed"));
    assert!(f.call(&["resume", &a]).is_err());
    fs::write(path, previous.to_string()).unwrap();
    f.mcp("rusterm_pipeline_resume", json!({"id":a}));
    f.wait(&a, "passed");
}

#[test]
fn check_retry_and_no_cli_fallback_on_failed_probe() {
    let f = Fixture::new();
    let setup = f.init("claude", "grep -q corrected change.txt");
    let id = f.request(&[
        "submit",
        "--template",
        "crew-ship-local",
        "--goal",
        "Update a file",
    ])["id"]
        .as_str()
        .unwrap()
        .to_string();
    let run = f.wait(&id, "passed");
    assert_eq!(run["corrections"], 1);
    let mut cfg = setup["config"].clone();
    cfg["profiles"]["claude"]["binary"] = json!("/usr/bin/false");
    fs::write(setup["path"].as_str().unwrap(), cfg.to_string()).unwrap();
    let id = f.submit(json!([{"id":"auth","role":"sa"}]), "probe");
    let run = f.wait(&id, "paused");
    assert!(run["reason"]
        .as_str()
        .unwrap()
        .contains("login unavailable"));
    assert_eq!(run["attempts"].as_array().unwrap().len(), 1);
    assert_eq!(run["attempts"][0]["profile"], "claude");
}

#[test]
fn custom_template_and_stdin_submission_work_even_without_gui() {
    let f = Fixture::new();
    let setup = f.init("codex", "true");
    let mut cfg = setup["config"].clone();
    cfg["templates"]["investigate"] =
        json!({"name":"Validation","tasks":[{"id":"audit","role":"qa"}]});
    fs::write(setup["path"].as_str().unwrap(), cfg.to_string()).unwrap();
    let roles = f.mcp("rusterm_pipeline_profiles", json!({"project":f.repo}));
    assert!(roles["templates"]
        .as_array()
        .unwrap()
        .contains(&json!("crew-ship-local")));
    assert_eq!(
        roles["roles"]["dev"],
        json!({"access":"write","profile":"codex"})
    );
    assert!(roles["templates"]
        .as_array()
        .unwrap()
        .contains(&json!("investigate")));
    assert!(roles.get("binary").is_none());
    let report = f.request(&[
        "submit",
        "--template",
        "investigate",
        "--goal",
        "Review local changes",
    ]);
    f.wait(report["id"].as_str().unwrap(), "passed");
    let mut cli = f
        .command()
        .args(["pipeline", "submit", "-", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        cli.stdin.take().unwrap(),
        "{}",
        json!({"name":"Read","tasks":[{"id":"summary","role":"planner"}]})
    )
    .unwrap();
    let response: Value = serde_json::from_slice(&cli.wait_with_output().unwrap().stdout).unwrap();
    f.wait(response["id"].as_str().unwrap(), "passed");
    for bad in [
        &["init", "--"][..],
        &["status"],
        &["not-real", "id"],
        &["submit"],
        &["list", "--project", ".", "--project", "."],
        &["list", "--unknown", "x"],
        &["submit", "--template", "nope"],
        &["profiles", "--probe", "not-an-account"],
    ] {
        assert!(f.call(bad).is_err(), "{bad:?}");
    }
    let plan = f.root.join("big");
    fs::write(&plan, vec![b' '; 257 * 1024]).unwrap();
    assert!(f.call(&["submit", plan.to_str().unwrap()]).is_err());
}

#[test]
fn compact_native_panels_page_through_long_runs_and_project_settings() {
    let f = Fixture::new();
    let setup = f.init("claude", "for i in $(seq 1 28); do echo long-log-$i; done");
    let mut cfg = setup["config"].clone();
    for i in 0..4 {
        cfg["profiles"][format!("work-{i}")] = cfg["profiles"]["claude"].clone();
    }
    fs::write(setup["path"].as_str().unwrap(), cfg.to_string()).unwrap();
    let id = f.request(&[
        "submit",
        "--template",
        "crew-ship-local",
        "--goal",
        "Check compact layout",
    ])["id"]
        .as_str()
        .unwrap()
        .to_string();
    f.wait(&id, "passed");
    let mut h = f.ui();
    h.resize(760., 500.);
    click(&mut h, "hive-button");
    click(&mut h, "hive-tasks-next");
    click(&mut h, "hive-task-3");
    click(&mut h, "hive-view-output");
    wait_text(&mut h, "long-log-1");
    click(&mut h, "hive-report-next");
    click(&mut h, "hive-report-prev");
    click(&mut h, "hive-back");
    click(&mut h, "hive-tasks-prev");
    click(&mut h, "hive-copy-result");
    click(&mut h, "hive-switch");
    click(&mut h, "hive-profiles-next");
    click(&mut h, "hive-profiles-prev");
    click(&mut h, "hive-role-config");
    click(&mut h, "hive-roles-next");
    click(&mut h, "hive-roles-prev");
    click(&mut h, "hive-save");
    wait_text(&mut h, "Agent profiles saved");
    click(&mut h, "hive-close");
}

#[test]
fn workers_cannot_reenter_the_pipeline_client_and_unsafe_sockets_are_left_alone() {
    let f = Fixture::new();
    let path = f.root.join("not-a-socket");
    fs::write(&path, "important").unwrap();
    let output = f
        .command()
        .env("RUSTERM_PTY_SOCKET", &path)
        .args(["pipeline", "list"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unsafe daemon socket"));
    assert_eq!(fs::read_to_string(&path).unwrap(), "important");
    let output = f
        .command()
        .env("RUSTERM_HIVE_WORKER", "1")
        .args(["pipeline", "list"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("worker cannot control"));

    let client = rusterm::daemon_client::DaemonClient::connect(f.root.join("socket")).unwrap();
    let mut options = rusterm::terminal::SpawnOptions::new("/bin/sh", &f.repo)
        .args(["-c", "echo \"$RUSTERM_PTY_SOCKET\" > socket-name"]);
    options.alone();
    client
        .spawn_session(rusterm::daemon::SpawnSessionRequest::from_options(
            "local".into(),
            options,
            true,
        ))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let got = fs::read_to_string(f.repo.join("socket-name")).unwrap_or_default();
        if got.trim() == f.root.join("socket").to_str().unwrap() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "tab used the wrong rustermd: {got}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn a_tab_gets_no_daemon_socket_variables_while_hive_is_off() {
    let mut f = Fixture::new();
    f.stop();
    let mut child = f
        .command()
        .env_remove("RUSTERM_HIVE")
        .args(["daemon", "serve"])
        .spawn()
        .unwrap();
    let start = Instant::now();
    while rusterm::daemon_client::DaemonClient::connect(f.root.join("socket")).is_err() {
        assert!(child.try_wait().unwrap().is_none() && start.elapsed().as_secs() < 5);
        std::thread::sleep(Duration::from_millis(20));
    }
    f.server = Some(child);
    let client = rusterm::daemon_client::DaemonClient::connect(f.root.join("socket")).unwrap();
    let mut options = rusterm::terminal::SpawnOptions::new("/bin/sh", &f.repo).args([
        "-c",
        "echo \"${RUSTERM_PTY_SOCKET-unset} ${RUSTERM_TAB_PTY_SOCKET-unset}\" > names",
    ]);
    options.alone();
    client
        .spawn_session(rusterm::daemon::SpawnSessionRequest::from_options(
            "local".into(),
            options,
            true,
        ))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let got = fs::read_to_string(f.repo.join("names")).unwrap_or_default();
        if !got.is_empty() {
            assert_eq!(got.trim(), "unset unset");
            break;
        }
        assert!(Instant::now() < deadline, "the tab did not run");
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn claude_profile_owns_the_launch_and_the_pipeline_across_retries() {
    use rusterm::{
        daemon::SpawnSessionRequest,
        daemon_client::DaemonClient,
        profiles::{AuthSource, Binding},
        terminal::SpawnOptions,
    };
    let f = Fixture::new();
    f.init("claude", "true");
    let fake = FAKE.replace(
        "'claude auth') echo '{\"loggedIn\":true}'; exit 0 ;;",
        r#"'claude auth') echo '{"loggedIn":true,"authMethod":"claude.ai"}'; exit 0 ;;
    'claude --resume') { sleep .3; echo "resume:$2"; } > "$HOME/observed.new"; mv "$HOME/observed.new" "$HOME/observed"; exit 0 ;;"#,
    );
    fs::write(f.root.join(".local/bin/claude"), fake).unwrap();
    let plan = json!([{"id":"read","role":"sa"}]);
    let native = f.submit(plan, "same-key");
    f.wait(&native, "passed");
    let bind = Binding {
        profile_id: "0123456789abcdef0123456789abcdef".into(),
        auth_source: AuthSource::OAuth,
    };
    let client = DaemonClient::connect(f.root.join("socket")).unwrap();
    let opts = SpawnOptions::new("/bin/sh", &f.repo).args([
        "-c",
        r#"
        test -z "$ANTHROPIC_API_KEY$CLAUDE_CODE_OAUTH_TOKEN" || exit 32
        test "$RUSTERM_AUTH_SOURCE" = oauth || exit 33
        test "$(command -v claude)" = "$RUSTERM_CLAUDE" || exit 34
        unset OPENAI_API_KEY GEMINI_API_KEY
        ANTHROPIC_API_KEY=should_be_stripped claude --resume test-id || exit 35
        read line
    "#,
    ]);
    let mut req = SpawnSessionRequest::from_options("shared".into(), opts, true);
    req.binding = bind.clone();
    let info = client.spawn_session(req).unwrap();
    assert_eq!(info.binding, bind);
    let target = f.root.join("observed");
    let start = Instant::now();
    while !target.exists() {
        let current = client.program_status(info.id).unwrap();
        assert!(
            current.exit.is_none() && start.elapsed() < Duration::from_secs(8),
            "shim not executed {current:?}"
        );
        std::thread::sleep(Duration::from_millis(25))
    }
    assert!(bind.config(&f.root).is_dir());
    assert_eq!(fs::read_to_string(target).unwrap().trim(), "resume:test-id");
    let scoped = |args: &[&str]| {
        let out = f
            .command()
            .env("RUSTERM_PROFILE_ID", &bind.profile_id)
            .env("RUSTERM_SESSION_ID", info.id.to_string())
            .env("RUSTERM_AUTH_SOURCE", "oauth")
            .arg("pipeline")
            .args(args)
            .output()
            .unwrap();
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).to_string());
        }
        Ok(serde_json::from_slice::<Value>(&out.stdout).unwrap())
    };
    let json_path = f.root.join("pipeline.json");
    let args = ["submit", json_path.to_str().unwrap(), "--key", "same-key"];
    let submitted = scoped(&args).unwrap();
    assert_eq!(submitted["binding"]["profile_id"], bind.profile_id);
    assert_eq!(submitted["binding"]["auth_source"], "oauth");
    let id = submitted["id"].as_str().unwrap();
    assert_ne!(id, native);
    assert_eq!(scoped(&args).unwrap()["id"], id);
    assert!(scoped(&["status", &native]).is_err());
    assert!(f.call(&["status", id]).is_err());
    assert_eq!(f.request(&["list"]).as_array().unwrap().len(), 1);
    assert_eq!(scoped(&["list"]).unwrap().as_array().unwrap().len(), 1);
    let start = Instant::now();
    loop {
        let run = scoped(&["status", id]).unwrap();
        if run["status"] == "passed" {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10) && run["status"] != "failed",
            "{run}"
        );
        std::thread::sleep(Duration::from_millis(20))
    }
    client.close_session(info.id).unwrap();
}

#[test]
fn daemon_recovery_keeps_same_named_workspaces_and_live_tab_sources_separate() {
    use rusterm::{
        daemon::SpawnSessionRequest,
        daemon_client::DaemonClient,
        profiles::{AuthSource, Binding},
        terminal::SpawnOptions,
    };
    let f = Fixture::new();
    let socket = f.root.join("socket");
    let client = DaemonClient::connect(&socket).unwrap();
    let profile = "c".repeat(32);
    let spawn = |id: &str, source| {
        let opts = SpawnOptions::new("/bin/sh", &f.repo).args(["-c", "read wait"]);
        let mut request = SpawnSessionRequest::from_options("shared".into(), opts, true);
        request.binding = Binding {
            profile_id: id.to_string(),
            auth_source: source,
        };
        client.spawn_session(request)
    };
    assert!(spawn("default", AuthSource::ApiKey).is_err());
    let native = spawn("default", AuthSource::Native).unwrap();
    let login = spawn(&profile, AuthSource::OAuth).unwrap();
    let api = spawn(&profile, AuthSource::ApiKey).unwrap();
    let open = || {
        let socket = socket.clone();
        let mut h = Harness::open(1050., 680., move |wake| {
            rusterm::sign_in_env_of_the_next_window(vec![], Duration::from_secs(1));
            rusterm::live_app_with_daemon(
                move || wake.wake(),
                || panic!("reattachment should reuse live shells"),
                surface_platform::Clipboard::memory(),
                None,
                std::sync::Arc::new(rusterm::notify::NoopNotifier),
                socket,
            )
        });
        h.draw();
        h.draw();
        h
    };
    {
        let mut h = open();
        wait_id(&mut h, &format!("terminal-grid-{}", native.id));
        click(&mut h, "profile-menu-button");
        click(&mut h, "profile-pick-1");
        wait_id(&mut h, &format!("terminal-grid-{}", login.id));
        click(&mut h, "session-1");
        wait_id(&mut h, &format!("terminal-grid-{}", api.id));
        click(&mut h, "info-profile");
        click(&mut h, "profile-auto-nudge-on");
        click(&mut h, "profile-close");
    }
    let status = client.status().unwrap();
    let mut layout = status.layout.unwrap();
    assert_eq!(layout.workspaces.len(), 2);
    assert_eq!(layout.workspaces[1].tabs[1].live, Some(api.id));
    let snapshot = layout.snapshot.as_mut().unwrap();
    assert_eq!(snapshot["profile"]["id"], profile);
    assert_eq!(snapshot["profile"]["features"]["auto_nudge"], "on");
    assert_eq!(snapshot["inactive"][0]["profile"]["id"], "default");
    // Simulate names changing before a detached window has applied its sort.
    // The slot corresponding to session 1 must still be the API Key tab.
    let ws = &mut snapshot["workspaces"][0];
    ws["tab_sort"] = json!("name");
    ws["tabs"][0]["session_name"] = json!("z");
    ws["tabs"][1]["session_name"] = json!("a");
    client.save_layout(layout).unwrap();
    {
        let mut h = open();
        wait_id(&mut h, &format!("terminal-grid-{}", api.id));
        let d = h.runtime().dom();
        assert!(d
            .get(d.by_id("info-profile").unwrap())
            .unwrap()
            .name()
            .contains("API Key"));
        click(&mut h, "session-0");
        wait_id(&mut h, &format!("terminal-grid-{}", login.id));
        click(&mut h, "profile-menu-button");
        click(&mut h, "profile-pick-0");
        wait_id(&mut h, &format!("terminal-grid-{}", native.id));
    }
    for id in [native.id, login.id, api.id] {
        client.close_session(id).unwrap();
    }
}

#[test]
fn a_failing_check_is_repaired_with_the_users_decision_and_may_leave_reports() {
    let f = Fixture::new();
    f.init(
        "claude",
        "grep -q corrected change.txt || { echo 'EACCES: Permission denied' >&2; exit 1; }; echo ok > coverage.xml",
    );
    let id = f.request(&[
        "submit",
        "--template",
        "crew-ship-local",
        "--goal",
        "NEED_USER",
    ])["id"]
        .as_str()
        .unwrap()
        .to_string();
    f.wait(&id, "paused");
    f.request(&["resume", &id, "--answer", "proceed-now"]);
    // Workers block again if a correction forgets the answer.
    let run = f.wait(&id, "passed");
    assert_eq!(run["corrections"], 1);
    assert!(run["decisions"].as_str().unwrap().contains("proceed-now"));
    for a in run["attempts"].as_array().unwrap() {
        if a["status"] == "passed" {
            assert!(!PathBuf::from(a["worktree"].as_str().unwrap()).exists());
        }
    }
    assert!(!PathBuf::from(run["result"].as_str().unwrap())
        .join("coverage.xml")
        .exists());
}

#[test]
fn a_tab_of_another_daemon_is_an_external_pipeline_client() {
    let f = Fixture::new();
    let list = |owner: PathBuf| {
        f.command()
            .env("RUSTERM_PROFILE_ID", "default")
            .env("RUSTERM_AUTH_SOURCE", "native")
            .env("RUSTERM_SESSION_ID", "12")
            .env("RUSTERM_TAB_PTY_SOCKET", owner)
            .args(["pipeline", "list"])
            .output()
            .unwrap()
    };
    assert!(list("/tmp/rusterm-another-daemon.sock".into())
        .status
        .success());
    let out = list(f.root.join("socket"));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Unknown pipeline caller"));
}

#[test]
fn hive_is_off_and_invisible_unless_the_process_enables_it() {
    let mut f = Fixture::new();
    f.stop();
    // An existing journal must not start a scheduler either.
    fs::create_dir_all(f.root.join("store")).unwrap();
    fs::write(f.root.join("store/runs.sqlite3"), "untouched").unwrap();
    let off = |args: &[&str]| {
        let mut c = f.command();
        c.env_remove("RUSTERM_HIVE").args(args);
        c
    };
    let mut daemon = off(&["daemon", "serve"]).spawn().unwrap();
    let start = Instant::now();
    while !f.root.join("socket").exists() {
        assert!(start.elapsed().as_secs() < 5);
        std::thread::sleep(Duration::from_millis(20));
    }
    let text = |mut c: Command| {
        let out = c.output().unwrap();
        (
            out.status.success(),
            String::from_utf8([out.stdout, out.stderr].concat()).unwrap(),
        )
    };
    let (ok, said) = text(off(&["pipeline", "list"]));
    assert!(!ok && said.contains("are off"), "{said}");
    // An enabled client cannot turn it on in this daemon.
    let (ok, said) = text({
        let mut c = f.command();
        c.args(["pipeline", "list"]);
        c
    });
    assert!(!ok && said.contains("are off"), "{said}");
    for topic in [&["help"][..], &["help", "agent"]] {
        let (ok, said) = text(off(topic));
        assert!(ok && !said.contains("pipeline"), "{said}");
        let mut on = f.command();
        on.args(topic);
        let (_, said) = text(on);
        assert!(said.contains("rusterm pipeline"));
        let codes = said.contains("'pipeline' ends with 1 for each error");
        assert_eq!(codes, topic.len() == 1, "{said}");
    }
    let mcp = |mut c: Command| {
        let mut child = c
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        for (id, method, params) in [
            (1, "initialize", json!({})),
            (2, "tools/list", json!({})),
            (
                3,
                "tools/call",
                json!({"name":"rusterm_pipeline_list","arguments":{}}),
            ),
        ] {
            writeln!(
                input,
                "{}",
                json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
            )
            .unwrap();
        }
        drop(input);
        String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
    };
    let hidden = mcp(off(&[]));
    assert!(hidden.contains("Unknown tool: rusterm_pipeline_list"));
    assert_eq!(hidden.matches("pipeline").count(), 1, "{hidden}");
    assert!(mcp(f.command()).contains("rusterm_pipeline_submit"));
    assert_eq!(
        fs::read_to_string(f.root.join("store/runs.sqlite3")).unwrap(),
        "untouched"
    );
    assert!(off(&["daemon", "stop"]).status().unwrap().success());
    daemon.wait().unwrap();
}

#[test]
fn a_worktree_that_git_cannot_add_pauses_the_run_with_gits_own_words() {
    let f = Fixture::new();
    f.init("claude", "true");
    // What another `git worktree add` leaves for a moment, here for good.
    let half = f.repo.join(".git/worktrees/half");
    fs::create_dir_all(&half).unwrap();
    fs::write(half.join("gitdir"), "/nowhere/.git\n").unwrap();
    fs::write(half.join("commondir"), "").unwrap();
    let id = f.submit(json!([{"id":"a","role":"sa"}]), "half");
    let paused = f.wait(&id, "paused");
    assert!(
        paused["reason"]
            .as_str()
            .unwrap()
            .contains("half/commondir"),
        "{paused}"
    );
}

#[test]
fn a_stop_while_hive_works_ends_the_worker_and_a_stubborn_tab() {
    let mut f = Fixture::new();
    f.init("claude", "true");
    f.submit(json!([{"id":"dwell","role":"sa"}]), "dwell");
    let tab = f.root.join("tab-pid");
    let mut options = rusterm::terminal::SpawnOptions::new("/bin/sh", &f.repo)
        .args([
            "-c",
            "trap '' HUP; echo $$ > \"$1.new\"; mv \"$1.new\" \"$1\"; exec /bin/sleep 60",
            "sh",
            tab.to_str().unwrap(),
        ])
        .env("PATH", "/usr/bin:/bin");
    options.alone();
    rusterm::daemon_client::DaemonClient::connect(f.root.join("socket"))
        .unwrap()
        .spawn_session(rusterm::daemon::SpawnSessionRequest::from_options(
            "stop".into(),
            options,
            false,
        ))
        .unwrap();
    let worker = f.root.join("worker-pid");
    let start = Instant::now();
    while !(worker.exists() && tab.exists()) {
        assert!(start.elapsed().as_secs() < 8);
        std::thread::sleep(Duration::from_millis(30));
    }
    let pids: Vec<i32> = [worker, tab]
        .iter()
        .map(|file| fs::read_to_string(file).unwrap().trim().parse().unwrap())
        .collect();
    f.stop();
    for pid in pids {
        let start = Instant::now();
        // SAFETY: signal zero tests existence without sending a signal.
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(start.elapsed().as_secs() < 2, "{pid} still runs");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
