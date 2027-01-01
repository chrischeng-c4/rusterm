//! Window tests for the four agent roles in Profile settings (#518 PR 2).
//! Every test uses isolated homes and reusable stand-in scripts reading answer
//! files beside them; real `claude`, `agy`, and `codex` are never started.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::control::send_request;
use rusterm::roles::AgentRole;
use rusterm::terminal::SpawnOptions;
use rusterm::{Launch, Program, Rusterm, Session, Status, Workspace};
use serde_json::{json, Value};
use surface::Rect;
use surface_app::{Event, Key, KeyPress, Modifiers};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Run each test that touches `agent-catalog-*.json` in a child process with
/// its own temporary `HOME` so neither parallel runs nor a late-finishing
/// loader thread (including after a panic) can overwrite another test's cache.
fn in_own_home(test_name: &str, body: impl FnOnce()) {
    const CHILD: &str = "RUSTERM_TEST_ROLES_VIEW_CHILD";
    if std::env::var_os(CHILD).is_some() {
        body();
        return;
    }
    let home_dir = TempDir::new(&format!("home-{test_name}"));
    let exe = std::env::current_exe().expect("current test executable");
    let output = Command::new(exe)
        .args(["--exact", test_name, "--nocapture"])
        .env(CHILD, "1")
        .env("HOME", home_dir.path())
        .env("RUSTERM_TEST_HOME", home_dir.path())
        .output()
        .expect("run isolated profile_roles_view test");
    assert!(
        output.status.success(),
        "{test_name} failed in isolated HOME:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

struct TempDir(PathBuf);
impl TempDir {
    fn new(label: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rusterm-roles-view-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(fs::canonicalize(&dir).unwrap())
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

/// Stand-in agents that read their responses from data files in `data_dir` so
/// macOS checks each executable only once per test.
fn install_standins(bins: &Path, data: &Path) {
    fs::create_dir_all(data).unwrap();
    fs::write(
        data.join("claude.auth"),
        r#"{"loggedIn":true,"authMethod":"claude.ai"}"#,
    )
    .unwrap();
    fs::write(data.join("claude.auth.rc"), "0").unwrap();
    fs::write(
        data.join("agy.auth"),
        "Signed in as dev@example.invalid (Google OAuth).",
    )
    .unwrap();
    fs::write(data.join("agy.auth.rc"), "0").unwrap();
    fs::write(
        data.join("agy.models"),
        "gemini-helium-low\tGemini Helium (Low)\n\
         gemini-helium-medium\tGemini Helium (Medium)\n\
         gemini-helium-high\tGemini Helium (High)\n\
         gemini-helium-xhigh\tGemini Helium (XHigh)\n\
         orchestrator-neon\tOrchestrator (Neon)\n",
    )
    .unwrap();
    fs::write(data.join("agy.models.rc"), "0").unwrap();
    fs::write(data.join("codex.auth"), "Logged in using ChatGPT").unwrap();
    fs::write(data.join("codex.auth.rc"), "0").unwrap();
    fs::write(
        data.join("codex.models"),
        json!({
            "models": [
                {
                    "slug": "gpt-6.3-astra",
                    "display_name": "GPT-6.3-Astra",
                    "supported_reasoning_levels": [
                        {"effort": "low"},
                        {"effort": "medium"},
                        {"effort": "high"},
                        {"effort": "xhigh"},
                        {"effort": "persistent"}
                    ],
                    "default_reasoning_level": "high"
                },
                {
                    "slug": "gpt-6.2-sol",
                    "display_name": "GPT-6.2-Sol",
                    "supported_reasoning_levels": [
                        {"effort": "low"},
                        {"effort": "medium"},
                        {"effort": "high"}
                    ],
                    "default_reasoning_level": "medium"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(data.join("codex.models.rc"), "0").unwrap();

    let d = data.display();
    write_script(
        bins,
        "claude",
        &format!(
            r#"case "$*" in
  'auth status --json') /bin/cat '{d}/claude.auth'; exit "$(/bin/cat '{d}/claude.auth.rc')";;
  *) exit 1;;
esac"#
        ),
    );
    write_script(
        bins,
        "agy",
        &format!(
            r#"case "$*" in
  'login --status') /bin/cat '{d}/agy.auth'; exit "$(/bin/cat '{d}/agy.auth.rc')";;
  'models')
    if [ -f '{d}/agy.models.wait' ]; then
      echo started > '{d}/agy.models.started'
      while [ -f '{d}/agy.models.wait' ]; do /bin/sleep 0.05; done
    fi
    echo x >> '{d}/agy.models.count'
    /bin/cat '{d}/agy.models'; exit "$(/bin/cat '{d}/agy.models.rc')";;
  *) exit 1;;
esac"#
        ),
    );
    write_script(
        bins,
        "codex",
        &format!(
            r#"case "$*" in
  'login status') /bin/cat '{d}/codex.auth' >&2; exit "$(/bin/cat '{d}/codex.auth.rc')";;
  'debug models')
    if [ -f '{d}/codex.models.wait' ]; then
      echo started > '{d}/codex.models.started'
      while [ -f '{d}/codex.models.wait' ]; do /bin/sleep 0.05; done
    fi
    echo x >> '{d}/codex.models.count'
    /bin/cat '{d}/codex.models'; exit "$(/bin/cat '{d}/codex.models.rc')";;
  *) exit 1;;
esac"#
        ),
    );

    // Warm up each stand-in once so Gatekeeper's first-run check happens before assertions.
    for (bin, arg1, arg2) in [
        ("claude", "auth", "status"),
        ("agy", "login", "--status"),
        ("codex", "login", "status"),
    ] {
        let _ = Command::new(bins.join(bin)).args([arg1, arg2]).output();
    }
}

struct LiveWin {
    harness: Harness,
    socket: PathBuf,
}

impl LiveWin {
    fn open(
        label: &str,
        size: (f32, f32),
        bins: Vec<PathBuf>,
        timeout: Duration,
        file: Option<PathBuf>,
    ) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let socket = PathBuf::from(format!(
            "/tmp/rusterm-roles-view-{label}-{}-{n}.sock",
            std::process::id()
        ));
        let _ = fs::remove_file(&socket);
        let sock_for_app = socket.clone();
        let harness = Harness::open(size.0, size.1, move |wake| {
            rusterm::sign_in_env_of_the_next_window(bins, timeout);
            rusterm::live_app_with_control(
                move || wake.wake(),
                || {
                    let mut opts = SpawnOptions::new("/bin/sh", "/tmp")
                        .env("PATH", "/usr/bin:/bin")
                        .env("PS1", "$ ");
                    opts.alone();
                    Ok(Launch {
                        options: opts,
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                file,
                sock_for_app,
            )
        });
        Self { harness, socket }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let sock = self.socket.clone();
        let method_owned = method.to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let res = send_request(&sock, &method_owned, params);
            let _ = tx.send(res);
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(res) = rx.try_recv() {
                return res.expect("control rpc ok");
            }
            assert!(Instant::now() < deadline, "rpc {method} timed out");
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn wait_for(&mut self, label: &str, timeout: Duration, mut pred: impl FnMut(&Harness) -> bool) {
        let deadline = Instant::now() + timeout;
        loop {
            self.harness.draw();
            if pred(&self.harness) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {label}; saw: {:?}",
                all_names(&self.harness)
            );
            self.harness.take_wake(Duration::from_millis(15));
        }
    }
}

impl Drop for LiveWin {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
    }
}

fn click(w: &mut Harness, id: &str) {
    w.draw();
    assert!(
        w.runtime().dom().by_id(id).is_some(),
        "missing {id}; saw: {:?}",
        all_names(w)
    );
    w.runtime_mut().activate(id).unwrap();
    w.draw();
    w.draw();
}

fn press_key(w: &mut Harness, key: Key, modifiers: Modifiers) {
    let press = KeyPress::new(key.clone(), modifiers);
    let runtime = w.runtime_mut();
    let handled = runtime.key(&press).expect("key") || runtime.shortcut(&press).expect("shortcut");
    if !handled {
        if key == Key::Escape {
            let _ = runtime.dispatch(Event::Cancel);
        } else if key == Key::Tab {
            let _ = runtime.dispatch(Event::FocusNext {
                reverse: modifiers.shift,
            });
        }
    }
    w.draw();
    w.draw();
}

fn focused_id(w: &Harness) -> Option<String> {
    w.runtime().focused().map(str::to_owned)
}

fn all_names(w: &Harness) -> Vec<String> {
    let dom = w.runtime().dom();
    let Some(root) = dom.by_id("window") else {
        return vec![];
    };
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let n = dom.get(node).unwrap();
        let name = n.name();
        if !name.is_empty() {
            out.push(name.to_owned());
        }
        if let Some(t) = n.text_value() {
            if !t.is_empty() {
                out.push(t.to_owned());
            }
        }
        stack.extend(dom.children(node));
    }
    out
}

fn said(w: &Harness, text: &str) -> bool {
    all_names(w).iter().any(|s| s == text)
}

fn said_containing(w: &Harness, needle: &str) -> bool {
    all_names(w).iter().any(|s| s.contains(needle))
}

fn bounds(w: &Harness, id: &str) -> Rect {
    let node = w
        .runtime()
        .dom()
        .by_id(id)
        .unwrap_or_else(|| panic!("missing node {id}"));
    w.runtime().computed().expect("layout").nodes[node.index()].bounds
}

fn sample_with_profile_roles(roles: Value) -> (TempDir, PathBuf) {
    let dir = TempDir::new("store");
    let file = dir.path().join("workspaces.json");
    let doc = json!({
        "version": 2,
        "profile": {
            "id": "default",
            "name": "Default",
            "roles": roles
        },
        "selected": 0,
        "workspaces": [{
            "name": "home",
            "folder": "/tmp",
            "selected": 0,
            "tabs": [{ "folder": "/tmp" }]
        }]
    });
    fs::write(&file, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    (dir, file)
}

#[test]
fn changing_all_four_roles_updates_rpc_and_preserves_unknown_fields() {
    in_own_home(
        "changing_all_four_roles_updates_rpc_and_preserves_unknown_fields",
        || {
            let bins = TempDir::new("change-bins");
            let data = TempDir::new("change-data");
            install_standins(bins.path(), data.path());
            let (_store_dir, file) = sample_with_profile_roles(json!({
                "console": {
                    "agent": "claude",
                    "model": "opus",
                    "effort": "low",
                    "future_field": "keep-me"
                }
            }));
            let mut win = LiveWin::open(
                "change",
                (900., 720.),
                vec![bins.path().to_path_buf()],
                Duration::from_secs(12),
                Some(file.clone()),
            );
            let tabs_before = win.rpc("tab.list", json!({}));

            // The minimal fixture omits generated/default fields (`tab_id`, `features`,
            // `compact`, `source`, `configured`, `worktree_layout`), so the window's
            // normal startup save normalizes workspaces.json before Profile settings
            // is ever opened. Wait for that save to settle and use it as the baseline.
            win.wait_for(
                "initial startup save settled",
                Duration::from_secs(10),
                |_| {
                    fs::read_to_string(&file)
                        .ok()
                        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                        .is_some_and(|v| {
                            v["profile"].get("features").is_some()
                                && v["profile"].get("compact").is_some()
                                && v["profile"].get("source").is_some()
                                && v["profile"].get("configured").is_some()
                                && v["workspaces"][0].get("worktree_layout").is_some()
                                && v["workspaces"][0]["tabs"][0].get("tab_id").is_some()
                        })
                },
            );
            let settled_file = fs::read_to_string(&file).unwrap();
            let settled_json: Value = serde_json::from_str(&settled_file).unwrap();
            assert_eq!(
                settled_json["profile"]["roles"]["console"]["future_field"],
                "keep-me"
            );

            click(&mut win.harness, "profile-menu-button");
            click(&mut win.harness, "profile-manage");
            win.wait_for("roles and catalogs loaded", Duration::from_secs(15), |h| {
                said(h, "Claude Code · Signed in")
                    && said(h, "agy · Signed in")
                    && said(h, "Codex · Signed in")
                    && said(h, "Gemini Helium")
                    && said(h, "GPT-6.3-Astra")
            });

            // Every role in AgentRole::ALL is on screen.
            for role in AgentRole::ALL {
                let id = format!("role-row-{}", role.as_str());
                assert!(
                    win.harness.runtime().dom().by_id(&id).is_some(),
                    "missing role row {id}"
                );
            }

            // Calm footer before any edit.
            assert!(said(
                &win.harness,
                "Defaults for new tabs. Any agent can take any role."
            ));

            // Codex persistent shows queue note.
            assert!(said(&win.harness, "persistent: messages wait in the queue"));

            // Opening, refreshing and checking must leave workspaces.json byte-for-byte unchanged.
            click(&mut win.harness, "role-worker-model");
            click(&mut win.harness, "role-menu-refresh");
            win.wait_for("catalog refresh finished", Duration::from_secs(15), |h| {
                said(h, "Model lists updated.")
            });
            let _ = win.harness.runtime_mut().dispatch(Event::Cancel);
            win.harness.draw();
            let settle_until = Instant::now() + Duration::from_millis(500);
            while Instant::now() < settle_until {
                win.harness.take_wake(Duration::from_millis(20));
                win.harness.draw();
            }
            assert_eq!(fs::read_to_string(&file).unwrap(), settled_file);

            // 1. Console: change model to sonnet, effort to max (keeps future_field).
            click(&mut win.harness, "role-console-model");
            click(&mut win.harness, "role-pick-model-sonnet");
            click(&mut win.harness, "role-console-effort");
            click(&mut win.harness, "role-pick-effort-max");

            // 2. Planner: switch agent to agy (first visible model gemini-helium, effort high).
            click(&mut win.harness, "role-planner-agent");
            click(&mut win.harness, "role-pick-agent-agy");

            // 3. Worker: switch model to orchestrator-neon (no efforts => effort None / Default).
            click(&mut win.harness, "role-worker-model");
            click(&mut win.harness, "role-pick-model-orchestrator-neon");

            // 4. Reviewer: change model to gpt-6.2-sol (keeps persistent => unsupported combo), then effort to medium.
            click(&mut win.harness, "role-reviewer-model");
            click(&mut win.harness, "role-pick-model-gpt-6.2-sol");
            assert!(said_containing(
                &win.harness,
                "Kept as it is, but GPT-6.2-Sol has only"
            ));
            click(&mut win.harness, "role-reviewer-effort");
            click(&mut win.harness, "role-pick-effort-medium");

            assert!(said(&win.harness, "Applies to new tabs only."));

            // Verify via profile.roles RPC.
            let rpc = win.rpc("profile.roles", json!({}));
            assert_eq!(rpc["roles"]["console"]["agent"], "claude");
            assert_eq!(rpc["roles"]["console"]["model"], "sonnet");
            assert_eq!(rpc["roles"]["console"]["effort"], "max");
            assert_eq!(rpc["roles"]["planner"]["agent"], "agy");
            assert_eq!(rpc["roles"]["planner"]["model"], "gemini-helium");
            assert_eq!(rpc["roles"]["planner"]["effort"], "high");
            assert_eq!(rpc["roles"]["worker"]["agent"], "agy");
            assert_eq!(rpc["roles"]["worker"]["model"], "orchestrator-neon");
            assert!(rpc["roles"]["worker"]["effort"].is_null());
            assert_eq!(rpc["roles"]["reviewer"]["agent"], "codex");
            assert_eq!(rpc["roles"]["reviewer"]["model"], "gpt-6.2-sol");
            assert_eq!(rpc["roles"]["reviewer"]["effort"], "medium");

            // Force save via closing dialog and waiting for disk write.
            click(&mut win.harness, "profile-close");
            win.wait_for("saved file updated", Duration::from_secs(10), |_| {
                fs::read_to_string(&file)
                    .ok()
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .is_some_and(|v| v["profile"]["roles"]["reviewer"]["model"] == "gpt-6.2-sol")
            });
            let saved: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
            let roles = &saved["profile"]["roles"];
            assert_eq!(roles["console"]["future_field"], "keep-me");
            assert_eq!(roles["console"]["model"], "sonnet");
            assert_eq!(roles["planner"]["agent"], "agy");
            assert_eq!(roles["worker"]["model"], "orchestrator-neon");
            assert!(roles["worker"].get("effort").is_none());
            assert_eq!(roles["reviewer"]["effort"], "medium");

            // Tabs never changed.
            assert_eq!(win.rpc("tab.list", json!({})), tabs_before);
        },
    );
}

#[test]
fn slow_catalog_does_not_block_clicks_and_control_updates_screen() {
    in_own_home(
        "slow_catalog_does_not_block_clicks_and_control_updates_screen",
        || {
            let bins = TempDir::new("slow-cat-bins");
            let data = TempDir::new("slow-cat-data");
            install_standins(bins.path(), data.path());
            fs::write(data.path().join("agy.models.wait"), "1").unwrap();

            let mut win = LiveWin::open(
                "slow-cat",
                (900., 720.),
                vec![bins.path().to_path_buf()],
                Duration::from_secs(12),
                None,
            );
            click(&mut win.harness, "profile-menu-button");
            click(&mut win.harness, "profile-manage");

            win.wait_for("agy models waiting", Duration::from_secs(15), |_| {
                data.path().join("agy.models.started").is_file()
            });

            // Clicking inside the dialog stays responsive while agy models blocks.
            click(&mut win.harness, "profile-auto-nudge-on");
            assert!(said(&win.harness, "On for this profile"));

            // Control interface changes a role while the dialog is open -> screen follows.
            win.rpc(
                "profile.roles",
                json!({
                    "action": "set",
                    "role": "console",
                    "agent": "claude",
                    "model": "haiku",
                    "effort": "high"
                }),
            );
            win.harness.draw();
            assert!(said(&win.harness, "Haiku"));

            // Close dialog, release old agy load, verify reopening discards stale result.
            click(&mut win.harness, "profile-close");
            fs::remove_file(data.path().join("agy.models.wait")).unwrap();
            win.wait_for("old load settled", Duration::from_secs(10), |_| {
                data.path().join("agy.models.count").is_file()
            });
        },
    );
}

#[test]
fn reopening_settings_during_slow_catalog_loads_fresh_list() {
    in_own_home(
        "reopening_settings_during_slow_catalog_loads_fresh_list",
        || {
            let bins = TempDir::new("reopen-cat-bins");
            let data = TempDir::new("reopen-cat-data");
            install_standins(bins.path(), data.path());
            fs::write(data.path().join("agy.models.wait"), "1").unwrap();

            let mut win = LiveWin::open(
                "reopen-cat",
                (900., 720.),
                vec![bins.path().to_path_buf()],
                Duration::from_secs(12),
                None,
            );
            click(&mut win.harness, "profile-menu-button");
            click(&mut win.harness, "profile-manage");
            win.wait_for("first agy models waiting", Duration::from_secs(15), |_| {
                data.path().join("agy.models.started").is_file()
            });

            // Close and reopen while the first agy load is still running.
            click(&mut win.harness, "profile-close");
            click(&mut win.harness, "profile-menu-button");
            click(&mut win.harness, "profile-manage");

            // Release the first load after rewriting `agy.models`. Load 1's reply is
            // discarded because closing bumped the generation, and the single queued
            // follow-up `load(..., false)` populates the reopened dialog (reading the
            // fresh cache that load 1 wrote, so `agy models` runs only once here).
            fs::write(
                data.path().join("agy.models"),
                "gemini-helium-high\tFresh After Reopen (High)\n",
            )
            .unwrap();
            fs::remove_file(data.path().join("agy.models.wait")).unwrap();

            win.wait_for(
                "follow-up agy catalog visible after reopen",
                Duration::from_secs(15),
                |h| said(h, "Fresh After Reopen"),
            );
            assert_eq!(
                fs::read_to_string(data.path().join("agy.models.count"))
                    .unwrap()
                    .lines()
                    .count(),
                1
            );
        },
    );
}

#[test]
fn empty_saved_role_object_keeps_file_unchanged_when_picking_same_agent() {
    in_own_home(
        "empty_saved_role_object_keeps_file_unchanged_when_picking_same_agent",
        || {
            let bins = TempDir::new("empty-role-bins");
            let data = TempDir::new("empty-role-data");
            install_standins(bins.path(), data.path());
            // Put a different model first in agy's list so mistakenly treating `{}` as
            // broken would visibly overwrite model/effort with `aaa-first` / `high`.
            fs::write(
                data.path().join("agy.models"),
                "aaa-first-high\tAAA First (High)\n\
         gemini-helium-low\tGemini Helium (Low)\n\
         gemini-helium-high\tGemini Helium (High)\n",
            )
            .unwrap();
            let (_store_dir, file) = sample_with_profile_roles(json!({
                "worker": {}
            }));

            let mut win = LiveWin::open(
                "empty-role",
                (900., 720.),
                vec![bins.path().to_path_buf()],
                Duration::from_secs(12),
                Some(file.clone()),
            );
            win.wait_for(
                "initial startup save settled",
                Duration::from_secs(10),
                |_| {
                    fs::read_to_string(&file)
                        .ok()
                        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                        .is_some_and(|v| v["workspaces"][0]["tabs"][0].get("tab_id").is_some())
                },
            );
            let settled_file = fs::read_to_string(&file).unwrap();
            let settled_json: Value = serde_json::from_str(&settled_file).unwrap();
            assert_eq!(settled_json["profile"]["roles"]["worker"], json!({}));

            click(&mut win.harness, "profile-menu-button");
            click(&mut win.harness, "profile-manage");
            win.wait_for("catalogs loaded", Duration::from_secs(15), |h| {
                said(h, "Gemini Helium") && said(h, "GPT-6.3-Astra")
            });

            // Picking the agent that is already selected (`agy`) on `{}` must be a no-op.
            click(&mut win.harness, "role-worker-agent");
            click(&mut win.harness, "role-pick-agent-agy");
            assert!(!said(&win.harness, "Applies to new tabs only."));
            assert!(said(&win.harness, "Gemini Helium"));

            let settle_until = Instant::now() + Duration::from_millis(500);
            while Instant::now() < settle_until {
                win.harness.take_wake(Duration::from_millis(20));
                win.harness.draw();
            }
            assert_eq!(fs::read_to_string(&file).unwrap(), settled_file);
            let rpc = win.rpc("profile.roles", json!({}));
            assert_eq!(rpc["roles"]["worker"]["agent"], "agy");
            assert_eq!(rpc["roles"]["worker"]["model"], "gemini-helium");
            assert_eq!(rpc["roles"]["worker"]["effort"], "high");
        },
    );
}

#[test]
fn keyboard_order_escape_focus_and_leaving_page() {
    in_own_home("keyboard_order_escape_focus_and_leaving_page", || {
        let bins = TempDir::new("kbd-bins");
        let data = TempDir::new("kbd-data");
        install_standins(bins.path(), data.path());

        let mut win = LiveWin::open(
            "kbd",
            (900., 720.),
            vec![bins.path().to_path_buf()],
            Duration::from_secs(12),
            None,
        );
        click(&mut win.harness, "profile-menu-button");
        click(&mut win.harness, "profile-manage");
        win.wait_for("catalogs loaded", Duration::from_secs(15), |h| {
            said(h, "Gemini Helium") && said(h, "GPT-6.3-Astra")
        });

        // Dialog still opens with focus on Close.
        assert_eq!(focused_id(&win.harness).as_deref(), Some("profile-close"));

        // Opening a model menu focuses the search field and scrolls the menu into view.
        click(&mut win.harness, "role-worker-model");
        assert!(win.harness.runtime().dom().by_id("role-menu").is_some());
        assert_eq!(
            focused_id(&win.harness).as_deref(),
            Some("role-menu-search")
        );
        let sc = bounds(&win.harness, "profile-content");
        let menu_box = bounds(&win.harness, "role-menu");
        assert!(
            menu_box.y < sc.y + sc.height && menu_box.y + menu_box.height > sc.y,
            "menu_box={menu_box:?} not visible inside profile-content={sc:?}"
        );

        // Only one list is open at a time.
        click(&mut win.harness, "role-console-agent");
        assert!(win
            .harness
            .runtime()
            .dom()
            .by_id("role-menu-search")
            .is_none());
        assert!(win
            .harness
            .runtime()
            .dom()
            .by_id("role-pick-agent-claude")
            .is_some());

        // First Escape closes the list and returns focus to its selector; dialog stays open.
        press_key(&mut win.harness, Key::Escape, Modifiers::default());
        assert!(win.harness.runtime().dom().by_id("role-menu").is_none());
        assert!(win
            .harness
            .runtime()
            .dom()
            .by_id("profile-dialog")
            .is_some());
        assert_eq!(
            focused_id(&win.harness).as_deref(),
            Some("role-console-agent")
        );

        // Second Escape closes the dialog.
        press_key(&mut win.harness, Key::Escape, Modifiers::default());
        assert!(win
            .harness
            .runtime()
            .dom()
            .by_id("profile-dialog")
            .is_none());

        // Reopen and verify tab focus order across the four roles (Console, Planner, Worker, Reviewer).
        click(&mut win.harness, "profile-menu-button");
        click(&mut win.harness, "profile-manage");
        let mut visited = Vec::new();
        for _ in 0..40 {
            if let Some(id) = focused_id(&win.harness) {
                if id.starts_with("role-") {
                    visited.push(id);
                }
            }
            press_key(&mut win.harness, Key::Tab, Modifiers::default());
        }
        let expected: Vec<String> = ["console", "planner", "worker", "reviewer"]
            .into_iter()
            .flat_map(|r| {
                [
                    format!("role-{r}-agent"),
                    format!("role-{r}-model"),
                    format!("role-{r}-effort"),
                ]
            })
            .collect();
        let seen_roles: Vec<String> = visited
            .into_iter()
            .filter(|id| expected.contains(id))
            .take(expected.len())
            .collect();
        assert_eq!(seen_roles, expected);

        // Leaving settings page closes any open menu.
        click(&mut win.harness, "role-worker-model");
        assert!(win.harness.runtime().dom().by_id("role-menu").is_some());
        click(&mut win.harness, "profile-new");
        click(&mut win.harness, "profile-close");
        click(&mut win.harness, "profile-menu-button");
        click(&mut win.harness, "profile-manage");
        assert!(win.harness.runtime().dom().by_id("role-menu").is_none());
    });
}

#[test]
fn close_is_reachable_and_nothing_overflows_across_sizes() {
    for (label, width, height) in [
        ("h420", 900., 420.),
        ("h570", 900., 570.),
        ("h720", 900., 720.),
        ("w420", 420., 570.),
    ] {
        let mut win = LiveWin::open(label, (width, height), vec![], Duration::from_secs(1), None);
        click(&mut win.harness, "profile-menu-button");
        click(&mut win.harness, "profile-manage");
        win.harness.draw();
        let dlg = bounds(&win.harness, "profile-dialog");
        let close = bounds(&win.harness, "profile-close");
        assert!(dlg.x >= 0. && dlg.y >= 0., "{label}: dlg={dlg:?}");
        assert!(
            dlg.x + dlg.width <= width + 0.5 && dlg.y + dlg.height <= height + 0.5,
            "{label}: dlg={dlg:?} outside ({width}, {height})"
        );
        assert!(
            close.x >= dlg.x - 0.5
                && close.x + close.width <= dlg.x + dlg.width + 0.5
                && close.y >= dlg.y - 0.5
                && close.y + close.height <= dlg.y + dlg.height + 0.5,
            "{label}: close={close:?} outside dlg={dlg:?}"
        );
        if width >= 600. {
            // Wider windows keep the exact design widths (62, 112, rest=182, 104, gap 8).
            let a = bounds(&win.harness, "role-console-agent");
            let m = bounds(&win.harness, "role-console-model");
            let e = bounds(&win.harness, "role-console-effort");
            assert!((a.width - 112.).abs() < 0.5, "{label}: agent={a:?}");
            assert!((e.width - 104.).abs() < 0.5, "{label}: effort={e:?}");
            assert!((m.width - 182.).abs() < 0.5, "{label}: model={m:?}");
        } else {
            // Narrow width (420 px): Agent and Effort shrink so Opus, low, high,
            // and persistent remain readable; long model names end with "…".
            let a = bounds(&win.harness, "role-console-agent");
            let m = bounds(&win.harness, "role-console-model");
            let e = bounds(&win.harness, "role-console-effort");
            assert!(a.width < 112., "{label}: agent should narrow: {a:?}");
            assert!(e.width < 104., "{label}: effort should narrow: {e:?}");
            assert!(m.width >= 100., "{label}: model too narrow: {m:?}");
            assert!(said(&win.harness, "Opus"), "{label}: Opus must be readable");
            assert!(said(&win.harness, "low"), "{label}: low must be readable");
            assert!(said(&win.harness, "high"), "{label}: high must be readable");
            assert!(
                said(&win.harness, "persistent"),
                "{label}: persistent must be readable"
            );
            win.rpc(
                "profile.roles",
                json!({
                    "action": "set",
                    "role": "worker",
                    "agent": "claude",
                    "model": "claude-sonnet-4-9-very-long-custom",
                    "effort": "high"
                }),
            );
            win.harness.draw();
            assert!(
                all_names(&win.harness)
                    .iter()
                    .any(|s| s.starts_with("claude-") && s.ends_with('…')),
                "{label}: long model name should end with ellipsis; saw {:?}",
                all_names(&win.harness)
            );
        }
        // Also ensure opening a menu keeps Close reachable and within bounds.
        click(&mut win.harness, "role-console-agent");
        let close_open = bounds(&win.harness, "profile-close");
        assert!(
            close_open.y + close_open.height <= dlg.y + dlg.height + 0.5,
            "{label}: close_open={close_open:?} outside dlg={dlg:?}"
        );
        click(&mut win.harness, "profile-close");
    }
}

#[test]
fn sample_window_renders_four_roles_without_real_programs() {
    let mut h = Rusterm::new(vec![Workspace::new(
        "alpha",
        vec![Session::new("/tmp/p", None, Program::Claude, Status::Idle)],
    )]);
    h.add_profile("Work").unwrap();
    h.select_profile(1);
    let mut harness = Harness::open(640., 598., move |_| rusterm::app(|| {}, h));
    click(&mut harness, "profile-menu-button");
    click(&mut harness, "profile-manage");
    for role in AgentRole::ALL {
        assert!(harness
            .runtime()
            .dom()
            .by_id(&format!("role-row-{}", role.as_str()))
            .is_some());
    }
}
