//! Step 1 of #561: unique workspace names across all profiles, refusing
//! invalid given names, numbering auto names, first-start repair with backup
//! and `names-changed.json`, and running-tab `workspace_from_env` lookup.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rusterm::control::send_request;
use rusterm::daemon::{DaemonLayout, DaemonServer, SpawnSessionRequest};
use rusterm::daemon_client::DaemonClient;
use rusterm::notify::NoopNotifier;
use rusterm::terminal::SpawnOptions;
use rusterm::Launch;
use serde_json::{json, Value};
use std::sync::Arc;
use support::home::Alone;
use support::{sh, Scratch, PATIENCE};
use surface_app::{EditKey, Event};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

static SOCK_SEQ: AtomicU64 = AtomicU64::new(0);

struct ControlWin {
    harness: Harness,
    socket: PathBuf,
    _dir: Scratch,
}

impl ControlWin {
    fn open(tag: &str, file: Option<PathBuf>) -> Self {
        let dir = Scratch::new(tag);
        let n = SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
        let socket = PathBuf::from(format!("/tmp/rt-uw-{tag}-{}-{n}.sock", std::process::id()));
        let _ = fs::remove_file(&socket);
        let sock_for_app = socket.clone();
        let harness = Harness::open(1000., 700., move |wake| {
            rusterm::live_app_with_control(
                move || wake.wake(),
                || {
                    Ok(Launch {
                        options: sh("echo ready; exec cat"),
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                file,
                sock_for_app,
            )
        });
        let mut win = Self {
            harness,
            socket,
            _dir: dir,
        };
        win.harness.draw();
        win
    }

    fn open_with_daemon(tag: &str, file: Option<PathBuf>, daemon_sock: PathBuf) -> Self {
        let dir = Scratch::new(tag);
        let n = SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
        let socket = PathBuf::from(format!("/tmp/rt-uw-{tag}-{}-{n}.sock", std::process::id()));
        let _ = fs::remove_file(&socket);
        let sock_for_app = socket.clone();
        let harness = Harness::open(1000., 700., move |wake| {
            rusterm::live_app_with_daemon_and_control(
                move || wake.wake(),
                || {
                    Ok(Launch {
                        options: sh("echo ready; exec cat"),
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                file,
                Arc::new(NoopNotifier),
                daemon_sock,
                Some(sock_for_app),
            )
        });
        let mut win = Self {
            harness,
            socket,
            _dir: dir,
        };
        win.harness.draw();
        win
    }

    fn open_with_shell(tag: &str, file: Option<PathBuf>, options: SpawnOptions) -> Self {
        let dir = Scratch::new(tag);
        let n = SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
        let socket = PathBuf::from(format!("/tmp/rt-uw-{tag}-{}-{n}.sock", std::process::id()));
        let _ = fs::remove_file(&socket);
        let sock_for_app = socket.clone();
        let harness = Harness::open(1000., 700., move |wake| {
            rusterm::live_app_with_control(
                move || wake.wake(),
                move || {
                    Ok(Launch {
                        options: options.clone(),
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                file,
                sock_for_app,
            )
        });
        let mut win = Self {
            harness,
            socket,
            _dir: dir,
        };
        win.harness.draw();
        win
    }

    fn run_cli(&mut self, args: &[&str], envs: &[(&str, &str)], cwd: Option<&Path>) -> Value {
        let sock = self.socket.clone();
        let args_owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let envs_owned: Vec<(String, String)> = envs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let cwd_owned = cwd.map(Path::to_path_buf);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rusterm"));
            cmd.alone();
            cmd.args(&args_owned)
                .env("RUSTERM_SOCKET", &sock)
                .env("PATH", "/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin");
            if let Some(dir) = cwd_owned {
                cmd.current_dir(dir);
            }
            for (k, v) in envs_owned {
                cmd.env(k, v);
            }
            let _ = tx.send(cmd.output());
        });
        let deadline = Instant::now() + PATIENCE;
        let output = loop {
            if let Ok(res) = rx.try_recv() {
                break res.expect("run rusterm cli");
            }
            assert!(Instant::now() < deadline, "cli {args:?} timed out");
            self.harness.take_wake(Duration::from_millis(10));
            self.harness.draw();
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "cli {args:?} failed ({}):\nstdout={stdout}\nstderr={stderr}",
            output.status
        );
        serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("cli {args:?} invalid json ({e}): {stdout}"))
    }

    fn rpc_raw(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let sock = self.socket.clone();
        let method_owned = method.to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(send_request(&sock, &method_owned, params));
        });
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Ok(res) = rx.try_recv() {
                return res;
            }
            assert!(Instant::now() < deadline, "rpc {method} timed out");
            self.harness.take_wake(Duration::from_millis(10));
            self.harness.draw();
        }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.rpc_raw(method, params)
            .unwrap_or_else(|e| panic!("{method} failed: {e}"))
    }

    fn rpc_two_creates(
        &mut self,
        p1: Value,
        p2: Value,
    ) -> (Result<Value, String>, Result<Value, String>) {
        let sock1 = self.socket.clone();
        let sock2 = self.socket.clone();
        let (tx1, rx1) = std::sync::mpsc::channel();
        let (tx2, rx2) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx1.send(send_request(&sock1, "workspace.create", p1));
        });
        std::thread::spawn(move || {
            let _ = tx2.send(send_request(&sock2, "workspace.create", p2));
        });
        let deadline = Instant::now() + PATIENCE;
        let (mut r1, mut r2) = (None, None);
        while r1.is_none() || r2.is_none() {
            if r1.is_none() {
                r1 = rx1.try_recv().ok();
            }
            if r2.is_none() {
                r2 = rx2.try_recv().ok();
            }
            assert!(Instant::now() < deadline, "concurrent create timed out");
            self.harness.take_wake(Duration::from_millis(10));
            self.harness.draw();
        }
        (r1.unwrap(), r2.unwrap())
    }
}

impl Drop for ControlWin {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
    }
}

fn click(harness: &mut Harness, id: &str) {
    harness.runtime_mut().activate(id).expect(id);
    harness.draw();
    harness.draw();
}

fn texts(harness: &Harness) -> Vec<String> {
    let dom = harness.runtime().dom();
    let Some(root) = dom.by_id("window") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        let node = dom.get(id).expect("node");
        let name = node.name();
        if !name.is_empty() {
            out.push(name.to_owned());
        }
        if let Some(t) = node.text_value() {
            if !t.is_empty() {
                out.push(t.to_owned());
            }
        }
        stack.extend(dom.children(id));
    }
    out
}

fn replace_text(harness: &mut Harness, id: &str, text: &str) {
    let _ = harness.runtime_mut().activate(id);
    harness
        .runtime_mut()
        .dispatch(Event::Edit {
            key: EditKey::SelectAll,
            extend: false,
            by_word: false,
        })
        .unwrap();
    harness
        .runtime_mut()
        .dispatch(Event::Edit {
            key: EditKey::Backspace,
            extend: false,
            by_word: false,
        })
        .unwrap();
    if !text.is_empty() {
        harness
            .runtime_mut()
            .dispatch(Event::Text(text.to_owned()))
            .unwrap();
    }
    harness.draw();
}

fn field_value(harness: &Harness, id: &str) -> String {
    let dom = harness.runtime().dom();
    let node = dom.get(dom.by_id(id).expect(id)).expect("node");
    node.text_value().unwrap_or_default().to_owned()
}

fn is_disabled(harness: &Harness, id: &str) -> bool {
    let dom = harness.runtime().dom();
    let node = dom.get(dom.by_id(id).expect(id)).expect("node");
    node.is_disabled()
}

fn save_json(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

fn base_v2_file(active_workspaces: Value, inactive: Value) -> Value {
    json!({
        "version": 2,
        "profile": { "id": "default", "name": "Default", "source": "native" },
        "workspaces": active_workspaces,
        "inactive": inactive,
        "profile_index": 0,
        "selected": 0,
        "workspace_sort": "manual"
    })
}

fn ws_entry(name: &str, folder: &Path, tab_id: &str) -> Value {
    ws_entry_auth(name, folder, tab_id, "native")
}

fn ws_entry_auth(name: &str, folder: &Path, tab_id: &str, auth_source: &str) -> Value {
    json!({
        "name": name,
        "folder": folder,
        "selected": 0,
        "tabs": [{
            "tab_id": tab_id,
            "folder": folder,
            "auth_source": auth_source,
            "pinned": false
        }]
    })
}

#[test]
fn given_workspace_names_are_refused_without_side_effects() {
    let dir = Scratch::new("uw-given");
    let a = dir.folder("alpha");
    let b = dir.folder("beta");
    let c = dir.folder("gamma");
    let mut win = ControlWin::open("uw-given", None);

    let created = win.rpc("workspace.create", json!({ "folder": a, "name": "Notes" }));
    assert_eq!(created["name"], "Notes");

    let created_b = win.rpc("workspace.create", json!({ "folder": b, "name": "Beta" }));
    let b_idx = created_b["index"].as_u64().unwrap();

    // Taken in same profile (case-insensitive & invisible char).
    let err = win
        .rpc_raw("workspace.create", json!({ "folder": c, "name": "notes" }))
        .unwrap_err();
    assert_eq!(err, "Another workspace is called “Notes”.");

    let err_invis = win
        .rpc_raw(
            "workspace.create",
            json!({ "folder": c, "name": "no\u{200b}tes" }),
        )
        .unwrap_err();
    assert_eq!(err_invis, "Another workspace is called “Notes”.");

    // Colon refused.
    let err_colon = win
        .rpc_raw("workspace.create", json!({ "folder": c, "name": "a:b" }))
        .unwrap_err();
    assert_eq!(err_colon, "A workspace name cannot have a colon.");

    // Too long (> 64 bytes) refused.
    let long = "x".repeat(65);
    let err_long = win
        .rpc_raw("workspace.create", json!({ "folder": c, "name": long }))
        .unwrap_err();
    assert_eq!(err_long, "This workspace name is too long.");

    // Failed update changes nothing (folder, layout, auto_nudge, name).
    let before = win.rpc("workspace.list", json!({}));
    let upd_err = win
        .rpc_raw(
            "workspace.update",
            json!({
                "workspace": b_idx,
                "name": "notes",
                "folder": c,
                "worktree_layout": "alongside",
                "auto_nudge": "on"
            }),
        )
        .unwrap_err();
    assert_eq!(upd_err, "Another workspace is called “Notes”.");
    let after = win.rpc("workspace.list", json!({}));
    assert_eq!(after, before);

    // Case-only rename on self works.
    let renamed = win.rpc(
        "workspace.update",
        json!({ "workspace": "Notes", "name": "notes" }),
    );
    assert_eq!(renamed["name"], "notes");
}

#[test]
fn auto_names_from_same_folder_name_get_numbers_across_profiles() {
    let dir = Scratch::new("uw-auto");
    let p1 = dir.folder("one");
    let p2 = dir.folder("two");
    let api1 = p1.join("api");
    let api2 = p2.join("api");
    fs::create_dir_all(&api1).unwrap();
    fs::create_dir_all(&api2).unwrap();

    let store_dir = Scratch::new("uw-auto-store");
    let file = store_dir.0.join("workspaces.json");
    save_json(
        &file,
        &base_v2_file(
            json!([ws_entry("api", &api1, "tab-a1")]),
            json!([{
                "profile": { "id": "11111111111111111111111111111111", "name": "Work", "source": "oauth" },
                "workspaces": [ws_entry_auth("other", &p2, "tab-w1", "oauth")],
                "selected": 0,
                "workspace_sort": "manual"
            }]),
        ),
    );
    let mut win = ControlWin::open("uw-auto", Some(file));

    // Refused across profiles names the other profile.
    win.rpc("profile.select", json!({ "profile": "Work" }));
    let err = win
        .rpc_raw("workspace.create", json!({ "folder": api2, "name": "API" }))
        .unwrap_err();
    assert_eq!(err, "A workspace in the profile “Default” is called “api”.");

    // Auto name from folder adds -2 across profiles.
    let created = win.rpc("workspace.create", json!({ "folder": api2 }));
    assert_eq!(created["name"], "api-2");
}

#[test]
fn concurrent_workspace_create_with_same_given_name_allows_only_one() {
    let dir = Scratch::new("uw-race");
    let a = dir.folder("a");
    let b = dir.folder("b");
    let mut win = ControlWin::open("uw-race", None);

    let (r1, r2) = win.rpc_two_creates(
        json!({ "folder": a, "name": "shared" }),
        json!({ "folder": b, "name": "SHARED" }),
    );
    let oks = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
    let errs = usize::from(r1.is_err()) + usize::from(r2.is_err());
    assert_eq!((oks, errs), (1, 1), "r1={r1:?} r2={r2:?}");
}

#[test]
fn first_start_repairs_duplicates_and_colons_with_backup_and_names_changed() {
    let dir = Scratch::new("uw-first");
    let f1 = dir.folder("f1");
    let f2 = dir.folder("f2");
    let f3 = dir.folder("f3");
    let f4 = dir.folder("f4");
    let f5 = dir.folder("f5");
    let f6 = dir.folder("f6");
    let long_name = "l".repeat(70);

    let store_dir = Scratch::new("uw-first-store");
    let file = store_dir.0.join("workspaces.json");
    save_json(
        &file,
        &base_v2_file(
            json!([
                ws_entry("api", &f1, "t-1"),
                ws_entry("API", &f2, "t-2"),
                ws_entry("api-2", &f3, "t-3"),
                ws_entry("a:b", &f4, "t-4"),
                ws_entry("a-b", &f5, "t-5"),
                ws_entry(&long_name, &f6, "t-6")
            ]),
            json!([{
                "profile": { "id": "22222222222222222222222222222222", "name": "Work", "source": "oauth" },
                "workspaces": [ws_entry_auth("api", &f1, "t-7", "oauth")],
                "selected": 0,
                "workspace_sort": "manual"
            }]),
        ),
    );

    let mut win = ControlWin::open("uw-first", Some(file.clone()));
    let listed = win.rpc("workspace.list", json!({}));
    let names: Vec<&str> = listed["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["api", "API-3", "api-2", "a-b-2", "a-b", &long_name]
    );

    // Older profile duplicate gets a free number.
    win.rpc("profile.select", json!({ "profile": "Work" }));
    let work_listed = win.rpc("workspace.list", json!({}));
    assert_eq!(work_listed["workspaces"][0]["name"], "api-4");

    // names-changed.json exists with mode 0600 and version 1.
    let changed_path = store_dir.0.join("names-changed.json");
    assert!(changed_path.exists(), "missing names-changed.json");
    let mode = fs::metadata(&changed_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let changed: Value = serde_json::from_slice(&fs::read(&changed_path).unwrap()).unwrap();
    assert_eq!(changed["version"], 1);
    let entries = changed["changes"].as_array().unwrap();
    assert!(!entries.is_empty());
    assert!(entries.iter().all(|e| e["pending"] != true));

    // Backup copy exists with the old names.
    let backups: Vec<_> = fs::read_dir(&store_dir.0)
        .unwrap()
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with("workspaces.") && n.contains("bak")
        })
        .collect();
    assert_eq!(backups.len(), 1, "expected one backup copy: {backups:?}");
    let backup_json: Value = serde_json::from_slice(&fs::read(backups[0].path()).unwrap()).unwrap();
    assert_eq!(backup_json["workspaces"][1]["name"], "API");
    drop(win);

    // Second start changes nothing on disk.
    let ws_before = fs::read(&file).unwrap();
    let changed_before = fs::read(&changed_path).unwrap();
    let mut win2 = ControlWin::open("uw-first-2", Some(file.clone()));
    let _ = win2.rpc("workspace.list", json!({}));
    drop(win2);
    assert_eq!(fs::read(&file).unwrap(), ws_before);
    assert_eq!(fs::read(&changed_path).unwrap(), changed_before);
}

#[test]
fn corrupt_names_changed_is_set_aside_and_existing_backup_is_kept() {
    let dir = Scratch::new("uw-corrupt");
    let f1 = dir.folder("f1");
    let f2 = dir.folder("f2");
    let store_dir = Scratch::new("uw-corrupt-store");
    let file = store_dir.0.join("workspaces.json");
    let changed_path = store_dir.0.join("names-changed.json");
    let old_backup = store_dir.0.join("workspaces.before-unique-names.bak");
    fs::write(&changed_path, "{broken").unwrap();
    fs::write(&old_backup, b"keep-me").unwrap();
    save_json(
        &file,
        &base_v2_file(
            json!([ws_entry("dup", &f1, "t-1"), ws_entry("dup", &f2, "t-2")]),
            json!([]),
        ),
    );
    let mut win = ControlWin::open("uw-corrupt", Some(file));
    let listed = win.rpc("workspace.list", json!({}));
    let names: Vec<&str> = listed["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["dup", "dup-2"]);
    assert_eq!(fs::read(&old_backup).unwrap(), b"keep-me");
    let bad_exists = fs::read_dir(&store_dir.0).unwrap().flatten().any(|e| {
        let n = e.file_name().to_string_lossy().into_owned();
        n.starts_with("names-changed.json.bad")
    });
    assert!(bad_exists, "corrupt names-changed.json must be set aside");
}

#[test]
fn running_tab_workspace_from_env_tracks_renamed_workspace() {
    let dir = Scratch::new("uw-caller");
    let f1 = dir.folder("f1");
    let f2 = dir.folder("f2");
    let mut win = ControlWin::open("uw-caller", None);

    let w1 = win.rpc("workspace.create", json!({ "folder": f1, "name": "old" }));
    let tab_sid = w1["session_id"].as_u64().unwrap();
    let profile_id = win.rpc("profile.current", json!({}))["profile_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Rename `old` -> `new`, then create another workspace named `old`.
    win.rpc(
        "workspace.update",
        json!({ "workspace": "old", "name": "new" }),
    );
    win.rpc("workspace.create", json!({ "folder": f2, "name": "old" }));

    // A command from the running tab with workspace_from_env resolves to `new`, NOT the new `old`.
    let updated = win.rpc(
        "workspace.update",
        json!({
            "workspace": "old",
            "workspace_from_env": true,
            "auto_nudge": "on",
            "_caller": { "session_id": tab_sid, "profile_id": profile_id }
        }),
    );
    assert_eq!(updated["name"], "new");
    assert_eq!(updated["auto_nudge"], "on");

    // An explicit typed name that does not exist returns not found.
    let err = win
        .rpc_raw(
            "workspace.update",
            json!({
                "workspace": "missing",
                "auto_nudge": "off",
                "_caller": { "session_id": tab_sid, "profile_id": profile_id }
            }),
        )
        .unwrap_err();
    assert!(err.contains("workspace not found"), "{err}");
}

#[test]
fn dialog_refuses_taken_name_and_disables_save_until_changed() {
    let dir = Scratch::new("uw-dlg");
    let f1 = dir.folder("notes");
    let f2 = dir.folder("checkout");
    let mut win = ControlWin::open("uw-dlg", None);

    win.rpc("workspace.create", json!({ "folder": f1, "name": "notes" }));
    win.rpc(
        "workspace.create",
        json!({ "folder": f2, "name": "checkout" }),
    );

    click(&mut win.harness, "rename-workspace");
    // Wait for dialog.
    assert!(win
        .harness
        .runtime()
        .dom()
        .by_id("workspace-settings-dialog")
        .is_some());

    // Type taken name `notes` and submit.
    replace_text(&mut win.harness, "workspace-name", "notes");
    click(&mut win.harness, "workspace-settings-dialog-confirm");

    // Dialog stays open, typed text stays, exact error shown, confirm disabled.
    assert!(win
        .harness
        .runtime()
        .dom()
        .by_id("workspace-settings-dialog")
        .is_some());
    assert_eq!(field_value(&win.harness, "workspace-name"), "notes");
    let all = texts(&win.harness);
    assert!(
        all.iter()
            .any(|t| t == "Another workspace is called “notes”."),
        "missing error text in {all:?}"
    );
    assert!(is_disabled(
        &win.harness,
        "workspace-settings-dialog-confirm"
    ));

    // Changing text clears the error and re-enables confirm.
    replace_text(&mut win.harness, "workspace-name", "checkout-2");
    assert!(!is_disabled(
        &win.harness,
        "workspace-settings-dialog-confirm"
    ));

    // Escape cancels without changing.
    let _ = win.harness.runtime_mut().dispatch(Event::Cancel);
    win.harness.draw();
    assert!(win
        .harness
        .runtime()
        .dom()
        .by_id("workspace-settings-dialog")
        .is_none());
}

#[test]
fn both_start_paths_match_newer_snapshot_wins_and_second_start_lists_once() {
    let dir = Scratch::new("uw-paths");
    let f1 = dir.folder("f1");
    let f2 = dir.folder("f2");
    let f3 = dir.folder("f3");
    let f4 = dir.folder("f4");
    let f5 = dir.folder("f5");
    let f6 = dir.folder("f6");
    let long_name = "l".repeat(70);

    // Snapshot holds the newer state with duplicates, colons, two profiles, and a long name.
    // Use valid UUIDs so `attach_listed` reattaches live sessions on the second start.
    let snapshot_doc = base_v2_file(
        json!([
            ws_entry("api", &f1, "10000000-0000-4000-8000-000000000001"),
            ws_entry("API", &f2, "10000000-0000-4000-8000-000000000002"),
            ws_entry("api-2", &f3, "10000000-0000-4000-8000-000000000003"),
            ws_entry("a:b", &f4, "10000000-0000-4000-8000-000000000004"),
            ws_entry("a-b", &f5, "10000000-0000-4000-8000-000000000005"),
            ws_entry(&long_name, &f6, "10000000-0000-4000-8000-000000000006")
        ]),
        json!([{
            "profile": { "id": "22222222222222222222222222222222", "name": "Work", "source": "oauth" },
            "workspaces": [ws_entry_auth("api", &f1, "10000000-0000-4000-8000-000000000007", "oauth")],
            "selected": 0,
            "workspace_sort": "manual"
        }]),
    );
    // The Saved payload inside DaemonLayout.snapshot omits the top-level "version" field.
    let mut snapshot_saved = snapshot_doc.clone();
    snapshot_saved.as_object_mut().unwrap().remove("version");

    // Start a real daemon holding one live session + the newer snapshot.
    let d_sock = PathBuf::from(format!("/tmp/rt-uw-daemon-{}.sock", std::process::id()));
    let _ = fs::remove_file(&d_sock);
    let server = DaemonServer::start(&d_sock).unwrap();
    let client = DaemonClient::connect(&d_sock).unwrap();
    let mut opts = SpawnOptions::new("/bin/sh", "/")
        .args(["-c", "echo hi; exec cat"])
        .env("PATH", "/usr/bin:/bin");
    opts.alone();
    let _ = client
        .spawn_session(SpawnSessionRequest::from_options("api".into(), opts, true))
        .unwrap();
    let layout = DaemonLayout {
        snapshot: Some(snapshot_saved),
        selected: 0,
        workspaces: Vec::new(),
    };
    client.save_layout(layout.clone()).unwrap();

    // workspaces.json on disk is stale (different workspace name).
    let daemon_store = Scratch::new("uw-paths-daemon-store");
    let daemon_file = daemon_store.0.join("workspaces.json");
    save_json(
        &daemon_file,
        &base_v2_file(
            json!([ws_entry("stale-from-file", &f1, "t-old")]),
            json!([]),
        ),
    );

    // Path A: reattach_from_daemon (newer snapshot wins over stale workspaces.json).
    let mut win_daemon =
        ControlWin::open_with_daemon("uw-path-a", Some(daemon_file.clone()), d_sock.clone());
    let def_a: Vec<String> = win_daemon.rpc("workspace.list", json!({}))["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap().to_owned())
        .collect();
    win_daemon.rpc("profile.select", json!({ "profile": "Work" }));
    let work_a: Vec<String> = win_daemon.rpc("workspace.list", json!({}))["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        def_a,
        vec!["api", "API-3", "api-2", "a-b-2", "a-b", &long_name]
    );
    assert_eq!(work_a, vec!["api-4"]);
    drop(win_daemon);

    // Backup holds the snapshot state (not stale-from-file).
    let backups: Vec<_> = fs::read_dir(&daemon_store.0)
        .unwrap()
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with("workspaces.") && n.contains("bak")
        })
        .collect();
    assert_eq!(backups.len(), 1, "expected 1 backup: {backups:?}");
    let backup_json: Value = serde_json::from_slice(&fs::read(backups[0].path()).unwrap()).unwrap();
    assert_eq!(backup_json["workspaces"][0]["name"], "api");
    assert_eq!(backup_json["workspaces"][1]["name"], "API");

    let changed_path = daemon_store.0.join("names-changed.json");
    let changed_1: Value = serde_json::from_slice(&fs::read(&changed_path).unwrap()).unwrap();
    assert_eq!(
        changed_1["changes"].as_array().unwrap().len(),
        3,
        "{changed_1}"
    );

    // Path B: restored from file with the exact same content gives identical names.
    let file_store = Scratch::new("uw-paths-file-store");
    let file_path = file_store.0.join("workspaces.json");
    save_json(&file_path, &snapshot_doc);
    let mut win_file = ControlWin::open("uw-path-b", Some(file_path));
    let def_b: Vec<String> = win_file.rpc("workspace.list", json!({}))["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap().to_owned())
        .collect();
    win_file.rpc("profile.select", json!({ "profile": "Work" }));
    let work_b: Vec<String> = win_file.rpc("workspace.list", json!({}))["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(def_a, def_b);
    assert_eq!(work_a, work_b);
    drop(win_file);

    // Second start from rustermd whose snapshot STILL holds the old names: nothing listed twice.
    client.save_layout(layout).unwrap();
    let mut win_daemon_2 =
        ControlWin::open_with_daemon("uw-path-a2", Some(daemon_file), d_sock.clone());
    let def_a2: Vec<String> = win_daemon_2.rpc("workspace.list", json!({}))["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(def_a2, def_a);
    let win2_profiles = win_daemon_2.rpc("profile.list", json!({}));
    win_daemon_2.rpc("profile.select", json!({ "profile": "Work" }));
    let work_a2 = win_daemon_2.rpc("workspace.list", json!({}));
    let changed_2: Value = serde_json::from_slice(&fs::read(&changed_path).unwrap()).unwrap();
    let entries_2 = changed_2["changes"].as_array().unwrap();
    assert_eq!(
        entries_2.len(),
        3,
        "second start duplicated entries: {changed_2}\nprofiles={win2_profiles}\nwork_a2={work_a2}"
    );
    assert!(entries_2.iter().all(|e| e["pending"] != true));
    drop(win_daemon_2);

    client.shutdown().unwrap();
    server.join();
    let _ = fs::remove_file(&d_sock);
}

#[test]
fn running_tab_tab_open_wt_new_and_ws_update_across_profiles_and_after_first_start() {
    let dir = Scratch::new("uw-cli-caller");
    let f_dup1 = dir.folder("dup1");
    let f_dup2 = dir.folder("dup2");
    let f_work_repo = dir.folder("work-repo");
    let f_work_other = dir.folder("work-other");
    let f_extra = dir.folder("extra");
    let store_dir = Scratch::new("uw-cli-caller-store");
    let file = store_dir.0.join("workspaces.json");

    // Initialize a minimal git repo for `wt new`.
    let git_ok = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&f_work_repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", &dir.0)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git_ok(&["init", "-b", "main"]);
    fs::write(f_work_repo.join("README.md"), "probe\n").unwrap();
    git_ok(&["add", "README.md"]);
    git_ok(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "commit",
        "-m",
        "init",
    ]);

    // First start repairs Default's second "dup" -> "dup-2".
    let tab_dup1 = "11111111-1111-4111-8111-111111111111";
    let tab_dup2 = "22222222-2222-4222-8222-222222222222";
    let tab_work = "33333333-3333-4333-8333-333333333333";
    save_json(
        &file,
        &base_v2_file(
            json!([
                ws_entry("dup", &f_dup1, tab_dup1),
                ws_entry("dup", &f_dup2, tab_dup2),
            ]),
            json!([{
                "profile": { "id": "33333333333333333333333333333333", "name": "Work", "source": "oauth" },
                "workspaces": [ws_entry_auth("work-old", &f_work_repo, tab_work, "oauth")],
                "selected": 0,
                "workspace_sort": "manual"
            }]),
        ),
    );

    // Stub `agy` that emits OSC 7501 working and waits on stdin so `wt new` completes cleanly
    // without waiting 3 × settle (15 s) for `idle` (#324) or touching any real agent binary
    // (`Work` uses `oauth`, so `claude` would pick `RUSTERM_CLAUDE`).
    let bin_dir = dir.folder("bin");
    let fake_agy = bin_dir.join("agy");
    fs::write(
        &fake_agy,
        "#!/bin/sh\nprintf '\\033]7501;app=agy:state=working\\007'\nexec /bin/cat\n",
    )
    .unwrap();
    let mut perms = fs::metadata(&fake_agy).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_agy, perms).unwrap();
    let path_env = format!(
        "{}:/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin",
        bin_dir.display()
    );
    let mut shell_opts = SpawnOptions::new("/bin/sh", "/")
        .args(["-c", "exec /bin/sh"])
        .env("PATH", &path_env);
    shell_opts.alone();

    let mut win = ControlWin::open_with_shell("uw-cli-caller", Some(file), shell_opts);

    // Part 1: running tab in Default whose workspace was repaired from "dup" to "dup-2".
    win.rpc("tab.focus", json!({ "target": tab_dup2 }));
    let dup2_sid = win.rpc("tab.status", json!({ "session_id": tab_dup2 }))["session_id"]
        .as_u64()
        .unwrap();
    let default_profile_id = win.rpc("profile.current", json!({}))["profile_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let dup2_sid_s = dup2_sid.to_string();
    let ctl_sock = win.socket.to_string_lossy().into_owned();
    let env_dup2 = [
        ("RUSTERM_WORKSPACE", "dup"),
        ("RUSTERM_SESSION_ID", dup2_sid_s.as_str()),
        ("RUSTERM_PROFILE_ID", default_profile_id.as_str()),
        ("RUSTERM_TAB_SOCKET", ctl_sock.as_str()),
        ("HOME", dir.0.to_str().unwrap()),
    ];
    let opened_dup2 = win.run_cli(
        &[
            "tab",
            "open",
            "--cwd",
            f_extra.to_str().unwrap(),
            "--bg",
            "--json",
        ],
        &env_dup2,
        None,
    );
    assert_eq!(opened_dup2["workspace"], "dup-2");

    // Part 2: tab in Work (a DIFFERENT profile than the shown Default profile).
    win.rpc("profile.select", json!({ "profile": "Work" }));
    let work_profile_id = win.rpc("profile.current", json!({}))["profile_id"]
        .as_str()
        .unwrap()
        .to_owned();
    win.rpc("tab.focus", json!({ "target": tab_work }));
    let work_sid = win.rpc("tab.status", json!({ "session_id": tab_work }))["session_id"]
        .as_u64()
        .unwrap();
    // Rename `work-old` -> `work-new`, then create another workspace named `work-old`.
    win.rpc(
        "workspace.update",
        json!({ "workspace": "work-old", "name": "work-new" }),
    );
    win.rpc(
        "workspace.create",
        json!({ "folder": f_work_other, "name": "work-old" }),
    );
    // Switch the SHOWN profile back to Default so Work is hidden.
    win.rpc("profile.select", json!({ "profile": "Default" }));

    let work_sid_s = work_sid.to_string();
    let env_work = [
        ("RUSTERM_WORKSPACE", "work-old"),
        ("RUSTERM_SESSION_ID", work_sid_s.as_str()),
        ("RUSTERM_PROFILE_ID", work_profile_id.as_str()),
        ("RUSTERM_TAB_SOCKET", ctl_sock.as_str()),
        ("HOME", dir.0.to_str().unwrap()),
        ("PATH", path_env.as_str()),
    ];

    // Real CLI `ws update` targets `work-new` in hidden profile Work.
    let updated = win.run_cli(
        &["ws", "update", "--auto-nudge", "on", "--json"],
        &env_work,
        None,
    );
    assert_eq!(updated["name"], "work-new");
    assert_eq!(updated["auto_nudge"], "on");

    // Real CLI `tab open` targets `work-new` in hidden profile Work.
    let opened = win.run_cli(
        &[
            "tab",
            "open",
            "--cwd",
            f_extra.to_str().unwrap(),
            "--bg",
            "--json",
        ],
        &env_work,
        None,
    );
    assert_eq!(opened["workspace"], "work-new");

    // Real CLI `wt new` targets `work-new` in hidden profile Work.
    let wt_out = win.run_cli(
        &[
            "wt",
            "new",
            "wt-probe",
            "--agent",
            "agy",
            "--prompt",
            "check caller workspace",
            "--bg",
            "--json",
        ],
        &env_work,
        Some(&f_work_repo),
    );
    assert_eq!(wt_out["workspace"], "work-new");
}

#[test]
fn mcp_tools_use_workspace_from_env_after_rename() {
    let dir = Scratch::new("uw-mcp-env");
    let f_repo = dir.folder("repo");
    let f_other = dir.folder("other");
    let f_extra = dir.folder("extra");

    // Initialize a minimal git repo for `rusterm_new_worktree`.
    let git_ok = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&f_repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", &dir.0)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git_ok(&["init", "-b", "main"]);
    fs::write(f_repo.join("README.md"), "probe\n").unwrap();
    git_ok(&["add", "README.md"]);
    git_ok(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "commit",
        "-m",
        "init",
    ]);

    let bin_dir = dir.folder("bin");
    let fake_agy = bin_dir.join("agy");
    fs::write(
        &fake_agy,
        "#!/bin/sh\nprintf '\\033]7501;app=agy:state=working\\007'\nexec /bin/cat\n",
    )
    .unwrap();
    let mut perms = fs::metadata(&fake_agy).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_agy, perms).unwrap();
    let path_env = format!(
        "{}:/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin",
        bin_dir.display()
    );
    let mut shell_opts = SpawnOptions::new("/bin/sh", "/")
        .args(["-c", "exec /bin/sh"])
        .env("PATH", &path_env);
    shell_opts.alone();

    let mut win = ControlWin::open_with_shell("uw-mcp-env", None, shell_opts);
    let w_api = win.rpc(
        "workspace.create",
        json!({ "folder": f_repo, "name": "api" }),
    );
    let api_sid = w_api["session_id"].as_u64().unwrap();
    let profile_id = win.rpc("profile.current", json!({}))["profile_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Rename `api` -> `service`, then give `api` to another workspace.
    win.rpc(
        "workspace.update",
        json!({ "workspace": "api", "name": "service" }),
    );
    win.rpc(
        "workspace.create",
        json!({ "folder": f_other, "name": "api" }),
    );

    // Run MCP server as the old tab (`RUSTERM_WORKSPACE=api`).
    let run_mcp = |win: &mut ControlWin, tool_name: &str, args: Value| -> Value {
        use std::io::Write;
        let sock = win.socket.clone();
        let sid_s = api_sid.to_string();
        let pid_s = profile_id.clone();
        let home_s = dir.0.clone();
        let path_s = path_env.clone();
        let cwd_s = f_repo.clone();
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool_name, "arguments": args }
        });
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rusterm"));
            cmd.alone();
            cmd.arg("mcp")
                .current_dir(&cwd_s)
                .env("RUSTERM_SOCKET", &sock)
                .env("RUSTERM_TAB_SOCKET", &sock)
                .env("RUSTERM_SESSION_ID", &sid_s)
                .env("RUSTERM_PROFILE_ID", &pid_s)
                .env("RUSTERM_WORKSPACE", "api")
                .env("HOME", &home_s)
                .env("PATH", &path_s)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            let mut child = cmd.spawn().expect("spawn mcp");
            writeln!(child.stdin.take().unwrap(), "{req}").unwrap();
            let _ = tx.send(child.wait_with_output());
        });
        let deadline = Instant::now() + PATIENCE;
        let output = loop {
            if let Ok(res) = rx.try_recv() {
                break res.expect("wait mcp");
            }
            assert!(Instant::now() < deadline, "mcp {tool_name} timed out");
            win.harness.take_wake(Duration::from_millis(10));
            win.harness.draw();
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let resp: Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("mcp json error ({e}): {stdout}"));
        assert_eq!(resp["result"]["isError"], false, "mcp {tool_name}: {resp}");
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    };

    let tab_res = run_mcp(
        &mut win,
        "rusterm_open_tab",
        json!({ "cwd": f_extra, "agent": "agy", "focus": false }),
    );
    assert_eq!(tab_res["workspace"], "service");

    let wt_res = run_mcp(
        &mut win,
        "rusterm_new_worktree",
        json!({ "name": "mcp-wt", "agent": "agy", "prompt": "check", "background": true }),
    );
    assert_eq!(wt_res["workspace"], "service");
}

#[test]
fn wt_new_fails_when_caller_lookup_fails_and_keeps_workspace_from_env() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::Mutex;

    let dir = Scratch::new("uw-wt-caller");
    let f_repo = dir.folder("repo");
    let git_ok = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&f_repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", &dir.0)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?}");
    };
    git_ok(&["init", "-b", "main"]);
    fs::write(f_repo.join("README.md"), "probe\n").unwrap();
    git_ok(&["add", "README.md"]);
    git_ok(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "commit",
        "-m",
        "init",
    ]);

    let sock = PathBuf::from(format!("/tmp/rt-uw-mock-{}.sock", std::process::id()));
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    let seen_tab_open = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_clone = Arc::clone(&seen_tab_open);
    let repo_for_mock = f_repo.clone();
    let fail_tab_list = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let fail_flag = Arc::clone(&fail_tab_list);

    let server = std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap();
            let method = req["method"].as_str().unwrap_or_default();
            let id = req["id"].clone();
            let resp = match method {
                "__stop" => {
                    let mut s = stream;
                    let _ = writeln!(s, "{}", json!({"id": id, "ok": true, "result": {}}));
                    break;
                }
                "workspace.list" => {
                    if fail_flag.load(Ordering::Relaxed) {
                        json!({ "id": id, "ok": false, "error": "workspace list unavailable" })
                    } else {
                        json!({
                            "id": id,
                            "ok": true,
                            "result": {
                                "caller_workspace": {
                                    "index": 1,
                                    "name": "service",
                                    "folder": repo_for_mock,
                                    "selected": false,
                                    "worktree_layout": "grouped"
                                },
                                "workspaces": [
                                    { "index": 0, "name": "api", "folder": repo_for_mock, "selected": true, "worktree_layout": "grouped" },
                                    { "index": 1, "name": "service", "folder": repo_for_mock, "selected": false, "worktree_layout": "grouped" }
                                ]
                            }
                        })
                    }
                }
                "tab.list" => json!({ "id": id, "ok": true, "result": { "tabs": [] } }),
                "tab.open" => {
                    seen_clone.lock().unwrap().push(req["params"].clone());
                    json!({
                        "id": id,
                        "ok": false,
                        "error": "stop after capturing tab.open"
                    })
                }
                other => json!({ "id": id, "ok": false, "error": format!("unexpected {other}") }),
            };
            let mut s = stream;
            let _ = writeln!(s, "{resp}");
        }
    });

    // Sub-case 1: `tab.list` fails -> must refuse instead of guessing `api`.
    let out1 = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .alone()
        .args(["wt", "new", "probe-fail", "--agent", "agy", "--json"])
        .current_dir(&f_repo)
        .env("RUSTERM_SOCKET", &sock)
        .env("RUSTERM_TAB_SOCKET", &sock)
        .env("RUSTERM_SESSION_ID", "42")
        .env("RUSTERM_PROFILE_ID", "default")
        .env("RUSTERM_WORKSPACE", "api")
        .env("HOME", &dir.0)
        .output()
        .unwrap();
    assert!(!out1.status.success(), "must fail when caller lookup fails");
    let err1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        err1.contains("cannot verify calling tab"),
        "expected caller lookup error, got: {err1}"
    );
    assert!(
        seen_tab_open.lock().unwrap().is_empty(),
        "must not call tab.open when caller lookup failed"
    );
    assert!(
        !f_repo.parent().unwrap().join("repo-wt/probe-fail").exists(),
        "must not create worktree when caller lookup failed"
    );

    // Sub-case 2: `tab.list` succeeds -> final `tab.open` carries `workspace_from_env: true`.
    fail_tab_list.store(false, Ordering::Relaxed);
    let _out2 = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .alone()
        .args(["wt", "new", "probe-env", "--agent", "agy", "--json"])
        .current_dir(&f_repo)
        .env("RUSTERM_SOCKET", &sock)
        .env("RUSTERM_TAB_SOCKET", &sock)
        .env("RUSTERM_SESSION_ID", "42")
        .env("RUSTERM_PROFILE_ID", "default")
        .env("RUSTERM_WORKSPACE", "api")
        .env("HOME", &dir.0)
        .output()
        .unwrap();
    let captured = seen_tab_open.lock().unwrap().clone();
    assert_eq!(captured.len(), 1, "expected one tab.open: {captured:?}");
    assert_eq!(
        captured[0]["workspace_from_env"],
        json!(true),
        "final tab.open must keep workspace_from_env: {:?}",
        captured[0]
    );
    assert_eq!(captured[0]["_caller"]["session_id"], json!(42));

    let _ = send_request(&sock, "__stop", json!({}));
    server.join().unwrap();
    let _ = fs::remove_file(&sock);
}

#[test]
fn settings_dialog_tracks_workspace_key_across_sort_reorder_and_close() {
    let dir = Scratch::new("uw-key-dialog");
    let f_beta = dir.folder("beta");
    let f_alpha = dir.folder("alpha");
    let mut win = ControlWin::open("uw-key-dialog", None);

    win.rpc("workspace.sort", json!({ "order": "name" }));
    win.rpc(
        "workspace.create",
        json!({ "folder": f_beta, "name": "beta" }),
    );
    win.rpc("workspace.select", json!({ "workspace": "beta" }));

    // Open Workspace settings for `beta`.
    click(&mut win.harness, "rename-workspace");
    assert!(win
        .harness
        .runtime()
        .dom()
        .by_id("workspace-settings-dialog")
        .is_some());

    // Create `alpha` in the background: sorted by name, `alpha` moves ahead of `beta`.
    win.rpc(
        "workspace.create",
        json!({ "folder": f_alpha, "name": "alpha", "select": false }),
    );

    // Edit the open dialog's Name field to `beta-edited` and click Save.
    replace_text(&mut win.harness, "workspace-name", "beta-edited");
    click(&mut win.harness, "workspace-settings-dialog-confirm");
    let deadline = Instant::now() + PATIENCE;
    while win
        .harness
        .runtime()
        .dom()
        .by_id("workspace-settings-dialog")
        .is_some()
    {
        assert!(Instant::now() < deadline, "settings dialog did not close");
        win.harness.take_wake(Duration::from_millis(10));
        win.harness.draw();
    }

    let listed = win.rpc("workspace.list", json!({}));
    let names: Vec<&str> = listed["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"alpha"),
        "alpha was overwritten by saving beta's dialog: {listed}"
    );
    assert!(
        names.contains(&"beta-edited"),
        "beta was not renamed: {listed}"
    );
    let alpha = listed["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == "alpha")
        .unwrap();
    assert_eq!(
        Path::new(alpha["folder"].as_str().unwrap()),
        fs::canonicalize(&f_alpha).unwrap()
    );
}

#[test]
fn wt_new_uses_single_workspace_list_answer_and_never_reads_name_as_index() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::Mutex;

    let dir = Scratch::new("uw-single-list");
    let repo_wrong = dir.folder("wrong");
    let repo_right = dir.folder("right");
    for repo in [&repo_wrong, &repo_right] {
        let out = Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", &dir.0)
            .output()
            .unwrap();
        assert!(out.status.success());
        fs::write(repo.join("README.md"), "probe\n").unwrap();
        for args in [
            vec!["add", "README.md"],
            vec![
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        ] {
            let out = Command::new("git")
                .args(&args)
                .current_dir(repo)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", &dir.0)
                .output()
                .unwrap();
            assert!(out.status.success());
        }
    }

    let sock = PathBuf::from(format!("/tmp/rt-uw-single-{}.sock", std::process::id()));
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    let seen_methods = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let seen_clone = Arc::clone(&seen_methods);
    let wrong_for_mock = repo_wrong.clone();
    let right_for_mock = repo_right.clone();
    let include_caller_ws = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let include_flag = Arc::clone(&include_caller_ws);

    let server = std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap();
            let method = req["method"].as_str().unwrap_or_default().to_owned();
            let id = req["id"].clone();
            if method == "__stop" {
                let mut s = stream;
                let _ = writeln!(s, "{}", json!({"id": id, "ok": true, "result": {}}));
                break;
            }
            seen_clone
                .lock()
                .unwrap()
                .push((method.clone(), req["params"].clone()));
            let resp = match method.as_str() {
                "workspace.list" => {
                    let mut result = json!({
                        "workspaces": [
                            { "index": 0, "name": "wrong", "folder": wrong_for_mock, "selected": true, "worktree_layout": "grouped" },
                            { "index": 1, "name": "0", "folder": right_for_mock, "selected": false, "worktree_layout": "grouped" }
                        ]
                    });
                    if include_flag.load(Ordering::Relaxed) {
                        result["caller_workspace"] = json!({
                            "index": 1,
                            "name": "0",
                            "folder": right_for_mock,
                            "selected": false,
                            "worktree_layout": "grouped"
                        });
                    }
                    json!({ "id": id, "ok": true, "result": result })
                }
                "tab.list" => json!({ "id": id, "ok": true, "result": { "tabs": [] } }),
                "tab.open" => {
                    json!({ "id": id, "ok": false, "error": "stop after capturing tab.open" })
                }
                other => json!({ "id": id, "ok": false, "error": format!("unexpected {other}") }),
            };
            let mut s = stream;
            let _ = writeln!(s, "{resp}");
        }
    });

    // Sub-case 1: single `workspace.list` answer gives workspace "0" (index 1, repo_right).
    let _out = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .alone()
        .args(["wt", "new", "probe-zero", "--agent", "agy", "--json"])
        .current_dir(&repo_right)
        .env("RUSTERM_SOCKET", &sock)
        .env("RUSTERM_TAB_SOCKET", &sock)
        .env("RUSTERM_SESSION_ID", "42")
        .env("RUSTERM_PROFILE_ID", "default")
        .env("RUSTERM_WORKSPACE", "old-name")
        .env("HOME", &dir.0)
        .output()
        .unwrap();
    let seen = seen_methods.lock().unwrap().clone();
    assert_eq!(seen[0].0, "workspace.list");
    assert_eq!(seen[0].1["workspace_from_env"], json!(true));
    assert_eq!(
        seen[1].0, "tab.list",
        "must not make a separate tab.list before git checks for caller lookup: {seen:?}"
    );
    let open = seen
        .iter()
        .find(|(m, _)| m == "tab.open")
        .map(|(_, p)| p)
        .expect("expected tab.open");
    assert_eq!(open["workspace_from_env"], json!(true));
    assert!(
        open["cwd"]
            .as_str()
            .unwrap()
            .contains("right-wt/probe-zero"),
        "picked wrong repository: {open}"
    );
    assert!(!wrong_for_mock_exists(&repo_wrong, "probe-zero"));

    // Sub-case 2: if `workspace.list` omits `caller_workspace`, fail cleanly with no git work.
    seen_methods.lock().unwrap().clear();
    include_caller_ws.store(false, Ordering::Relaxed);
    let out2 = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .alone()
        .args(["wt", "new", "probe-missing", "--agent", "agy", "--json"])
        .current_dir(&repo_right)
        .env("RUSTERM_SOCKET", &sock)
        .env("RUSTERM_TAB_SOCKET", &sock)
        .env("RUSTERM_SESSION_ID", "42")
        .env("RUSTERM_PROFILE_ID", "default")
        .env("RUSTERM_WORKSPACE", "0")
        .env("HOME", &dir.0)
        .output()
        .unwrap();
    assert!(!out2.status.success());
    assert!(!repo_right
        .parent()
        .unwrap()
        .join("right-wt/probe-missing")
        .exists());

    let _ = send_request(&sock, "__stop", json!({}));
    server.join().unwrap();
    let _ = fs::remove_file(&sock);
}

fn wrong_for_mock_exists(repo_wrong: &Path, name: &str) -> bool {
    repo_wrong
        .parent()
        .unwrap()
        .join(format!("wrong-wt/{name}"))
        .exists()
}

#[test]
fn incomplete_caller_identity_is_refused_and_external_shell_still_works() {
    let dir = Scratch::new("uw-incomplete-id");
    let f_alpha = dir.folder("alpha");
    let mut win = ControlWin::open("uw-incomplete-id", None);
    win.rpc(
        "workspace.create",
        json!({ "folder": f_alpha, "name": "alpha" }),
    );
    let ctl_sock = win.socket.to_string_lossy().into_owned();

    // Missing RUSTERM_PROFILE_ID while RUSTERM_TAB_SOCKET matches this window.
    let out_no_profile = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .alone()
        .args(["ws", "update", "--auto-nudge", "on", "--json"])
        .env("RUSTERM_SOCKET", &ctl_sock)
        .env("RUSTERM_TAB_SOCKET", &ctl_sock)
        .env("RUSTERM_SESSION_ID", "42")
        .env("RUSTERM_WORKSPACE", "alpha")
        .env("HOME", &dir.0)
        .output()
        .unwrap();
    assert!(!out_no_profile.status.success());
    let err_no_profile = String::from_utf8_lossy(&out_no_profile.stderr);
    assert!(
        err_no_profile.contains("RUSTERM_PROFILE_ID"),
        "expected missing RUSTERM_PROFILE_ID error, got: {err_no_profile}"
    );

    // Missing RUSTERM_SESSION_ID while RUSTERM_TAB_SOCKET matches this window.
    let out_no_session = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .alone()
        .args(["ws", "update", "--auto-nudge", "on", "--json"])
        .env("RUSTERM_SOCKET", &ctl_sock)
        .env("RUSTERM_TAB_SOCKET", &ctl_sock)
        .env("RUSTERM_PROFILE_ID", "default")
        .env("RUSTERM_WORKSPACE", "alpha")
        .env("HOME", &dir.0)
        .output()
        .unwrap();
    assert!(!out_no_session.status.success());
    let err_no_session = String::from_utf8_lossy(&out_no_session.stderr);
    assert!(
        err_no_session.contains("RUSTERM_SESSION_ID"),
        "expected missing RUSTERM_SESSION_ID error, got: {err_no_session}"
    );

    // External shell (no RUSTERM_TAB_SOCKET) still works as before.
    let ext = win.run_cli(
        &["ws", "update", "--auto-nudge", "on", "--json"],
        &[
            ("RUSTERM_WORKSPACE", "alpha"),
            ("HOME", dir.0.to_str().unwrap()),
        ],
        None,
    );
    assert_eq!(ext["name"], "alpha");
    assert_eq!(ext["auto_nudge"], "on");
}

#[test]
fn workspace_from_env_without_caller_is_refused_without_changing_new_workspace() {
    let dir = Scratch::new("ws-env-no-caller");
    let folder_api = dir.folder("api-dir");
    let folder_other = dir.folder("other-dir");
    let folder_next = dir.folder("next-dir");
    let mut win = ControlWin::open("ws-env-no-caller", None);
    win.rpc(
        "workspace.create",
        json!({ "name": "api", "folder": folder_api }),
    );
    win.rpc(
        "workspace.update",
        json!({ "workspace": "api", "name": "service" }),
    );
    win.rpc(
        "workspace.create",
        json!({ "name": "api", "folder": folder_other }),
    );

    // Sending `workspace_from_env: true` with no `_caller` must be refused, and
    // must NOT touch the new workspace called `api`.
    let err_update = win
        .rpc_raw(
            "workspace.update",
            json!({
                "workspace": "api",
                "workspace_from_env": true,
                "folder": folder_next
            }),
        )
        .unwrap_err();
    assert!(
        err_update.contains("_caller") || err_update.contains("caller"),
        "expected missing caller error, got: {err_update}"
    );
    let err_list = win
        .rpc_raw("workspace.list", json!({ "workspace_from_env": true }))
        .unwrap_err();
    assert!(
        err_list.contains("_caller") || err_list.contains("caller"),
        "expected missing caller error on workspace.list, got: {err_list}"
    );

    let listed = win.rpc("workspace.list", json!({}));
    let api_ws = listed["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == "api")
        .expect("new api workspace");
    assert_eq!(
        api_ws["folder"].as_str(),
        Some(folder_other.canonicalize().unwrap().to_str().unwrap()),
        "new api workspace folder must remain untouched"
    );
}

#[test]
fn wt_new_checks_caller_identity_before_git_check_ref_format() {
    let dir = Scratch::new("wt-caller-before-git");
    let bin_dir = dir.0.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let marker = dir.0.join("git-ran");
    let git_stub = bin_dir.join("git");
    fs::write(
        &git_stub,
        format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&git_stub, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let ctl_sock = dir.0.join("ctl.sock");
    let path_env = format!("{}:/usr/bin:/bin", bin_dir.display());
    let out = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .alone()
        .args(["wt", "new", "feat-check", "--agent", "claude"])
        .env("PATH", &path_env)
        .env("HOME", &dir.0)
        .env("RUSTERM_SOCKET", &ctl_sock)
        .env("RUSTERM_TAB_SOCKET", &ctl_sock)
        .env("RUSTERM_WORKSPACE", "old")
        .env("RUSTERM_SESSION_ID", "42")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("RUSTERM_PROFILE_ID"),
        "expected missing RUSTERM_PROFILE_ID error, got: {stderr}"
    );
    assert!(
        !marker.exists(),
        "git check-ref-format must not run before caller identity is checked"
    );
}

#[test]
fn caller_workspace_from_env_without_caller_is_refused_for_msg_and_tabs() {
    let dir = Scratch::new("caller-ws-env-no-caller");
    let folder_api = dir.folder("api-dir");
    let folder_other = dir.folder("other-dir");
    let mut win = ControlWin::open("caller-ws-env-no-caller", None);

    win.rpc(
        "workspace.create",
        json!({ "name": "api", "folder": folder_api }),
    );
    win.rpc(
        "workspace.update",
        json!({ "workspace": "api", "name": "service" }),
    );
    let created = win.rpc(
        "workspace.create",
        json!({ "name": "API", "folder": folder_other }),
    );
    let api_sid = created["session_id"].as_u64().unwrap();
    let api_tab_id = win.rpc("tab.status", json!({ "session_id": api_sid }))["tab_id"]
        .as_str()
        .unwrap()
        .to_owned();
    win.rpc(
        "tab.rename",
        json!({ "session_id": api_sid, "session_name": "worker" }),
    );

    // msg.send to @all with caller_workspace 'api' and caller_workspace_from_env=true
    // but no _caller must be refused before anything is sent (case-insensitive match
    // would otherwise hit workspace `API`).
    let err_all = win
        .rpc_raw(
            "msg.send",
            json!({
                "to": "@all",
                "message": "should not arrive",
                "caller_workspace": "api",
                "caller_workspace_from_env": true
            }),
        )
        .unwrap_err();
    assert!(
        err_all.contains("_caller") || err_all.contains("caller"),
        "expected missing caller error on msg.send @all, got: {err_all}"
    );
    let history = win.rpc("msg.history", json!({ "session_id": api_sid }));
    assert_eq!(
        history["messages"].as_array().unwrap().len(),
        0,
        "API tab must not receive any message: {history}"
    );

    // Bare name in msg.send, tab.status, tab.wait, tab.auto_nudge, and direct tab_id
    // must all refuse caller_workspace_from_env without _caller.
    for (method, params) in [
        (
            "msg.send",
            json!({
                "to": "worker",
                "message": "nope",
                "caller_workspace": "api",
                "caller_workspace_from_env": true
            }),
        ),
        (
            "tab.status",
            json!({
                "target": "worker",
                "caller_workspace": "api",
                "caller_workspace_from_env": true
            }),
        ),
        (
            "tab.wait",
            json!({
                "target": "worker",
                "caller_workspace": "api",
                "caller_workspace_from_env": true
            }),
        ),
        (
            "tab.auto_nudge",
            json!({
                "target": "worker",
                "mode": "on",
                "caller_workspace": "api",
                "caller_workspace_from_env": true
            }),
        ),
        (
            "tab.auto_nudge",
            json!({
                "session_id": api_tab_id,
                "mode": "on",
                "caller_workspace": "api",
                "caller_workspace_from_env": true
            }),
        ),
        (
            "msg.send",
            json!({
                "to": "@all",
                "message": "nope",
                "caller_workspace": "api",
                "caller_workspace_from_env": true,
                "_caller": { "session_id": 999999 }
            }),
        ),
    ] {
        let err = win.rpc_raw(method, params).unwrap_err();
        assert!(
            err.contains("caller")
                || err.contains("calling tab")
                || err.contains("Unknown originating session"),
            "expected missing/unknown caller error on {method}, got: {err}"
        );
    }

    let status = win.rpc("tab.status", json!({ "session_id": api_sid }));
    assert_eq!(
        status["auto_nudge"], "inherit",
        "API tab auto_nudge must remain untouched"
    );
}

fn control_methods_from_lib() -> std::collections::BTreeSet<String> {
    let source = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"))
        .expect("read src/lib.rs");
    let mut found = std::collections::BTreeSet::new();
    for fn_header in ["\nfn dispatch_control(", "\nfn answer_control("] {
        let start = source
            .find(fn_header)
            .unwrap_or_else(|| panic!("missing {fn_header}"));
        let body = &source[start..];
        let end = body.find("\n}\n").expect("closing brace of function");
        for line in body[..end].lines() {
            let lhs = line.split_once("=>").map_or(line, |(lhs, _)| lhs);
            let mut rest = lhs;
            while let Some((_, after)) = rest.split_once('"') {
                let Some((lit, tail)) = after.split_once('"') else {
                    break;
                };
                if lit.contains('.')
                    && lit
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c == '.' || c == '_')
                {
                    found.insert(lit.to_owned());
                }
                rest = tail;
            }
        }
    }
    found
}

#[test]
fn every_control_method_refuses_env_flags_without_caller_before_acting() {
    use std::collections::BTreeSet;

    const CONTROL_METHODS: &[&str] = &[
        "config.auto_nudge",
        "msg.history",
        "msg.next",
        "msg.queue",
        "msg.send",
        "msg.withdraw",
        "profile.current",
        "profile.list",
        "profile.roles",
        "profile.select",
        "tab.auto_nudge",
        "tab.close",
        "tab.closed",
        "tab.focus",
        "tab.list",
        "tab.move",
        "tab.open",
        "tab.pin",
        "tab.read",
        "tab.rename",
        "tab.reopen",
        "tab.send",
        "tab.sort",
        "tab.status",
        "tab.wait",
        "workspace.create",
        "workspace.discover",
        "workspace.list",
        "workspace.move",
        "workspace.pin",
        "workspace.select",
        "workspace.sort",
        "workspace.update",
    ];
    let expected: BTreeSet<String> = CONTROL_METHODS.iter().map(|s| (*s).to_owned()).collect();
    let actual = control_methods_from_lib();
    assert_eq!(
        actual, expected,
        "CONTROL_METHODS table must match every method in dispatch_control and answer_control"
    );

    const WORK_PROFILE: &str = "dddddddddddddddddddddddddddddddd";
    const DEF_TAB: &str = "11111111-1111-4111-8111-111111111111";
    const WORK_TAB: &str = "22222222-2222-4222-8222-222222222222";

    let dir = Scratch::new("all-methods-no-caller");
    let def_dir = dir.folder("def-dir");
    let work_dir = dir.folder("work-dir");
    let extra_dir = dir.folder("extra-dir");
    let file = dir.0.join("workspaces.json");
    let daemon_sock = PathBuf::from(format!("/tmp/rt-uw-all-{}.sock", std::process::id()));
    let _ = fs::remove_file(&daemon_sock);

    let saved = json!({
        "version": 2,
        "profile_index": 0,
        "selected": 0,
        "workspaces": [{
            "name": "def-ws",
            "folder": def_dir,
            "selected": 0,
            "tabs": [{ "tab_id": DEF_TAB, "folder": def_dir }]
        }],
        "inactive": [{
            "profile": {
                "id": WORK_PROFILE,
                "name": "Work",
                "source": "oauth",
                "configured": true
            },
            "selected": 0,
            "workspaces": [{
                "name": "work-ws",
                "folder": work_dir,
                "selected": 0,
                "tabs": [{ "tab_id": WORK_TAB, "folder": work_dir, "auth_source": "oauth" }]
            }]
        }]
    });
    fs::write(&file, saved.to_string()).unwrap();

    let server = DaemonServer::start(&daemon_sock).unwrap();
    let mut win = ControlWin::open_with_daemon("all-no-caller", Some(file), daemon_sock.clone());

    // Wait for Default tab to be live; Work tab must stay unstarted.
    let deadline = Instant::now() + PATIENCE;
    let def_sid = loop {
        win.harness.draw();
        let st = win.rpc("tab.status", json!({ "session_id": DEF_TAB }));
        if let Some(sid) = st["session_id"].as_u64() {
            break sid;
        }
        assert!(Instant::now() < deadline, "Default tab never started: {st}");
        std::thread::sleep(Duration::from_millis(50));
    };
    win.rpc(
        "tab.rename",
        json!({ "session_id": DEF_TAB, "session_name": "def-tab" }),
    );
    let before_profile = win.rpc("profile.current", json!({}));
    assert_eq!(before_profile["profile_id"], "default");
    let before_ws = win.rpc("workspace.list", json!({}));
    let before_tabs = win.rpc("tab.list", json!({}));
    let before_work_ws = win.rpc("workspace.list", json!({ "profile_id": WORK_PROFILE }));
    let before_work_tabs = win.rpc("tab.list", json!({ "profile_id": WORK_PROFILE }));
    let before_def_history = win.rpc("msg.history", json!({ "session_id": DEF_TAB }));
    let before_work_history = win.rpc("msg.history", json!({ "session_id": WORK_TAB }));
    let before_daemon_sessions = DaemonClient::connect(&daemon_sock)
        .unwrap()
        .status()
        .unwrap()
        .sessions
        .len();
    assert_eq!(
        before_work_tabs["tabs"][0]["session_id"],
        Value::Null,
        "Work tab must start unstarted: {before_work_tabs}"
    );

    for method in CONTROL_METHODS {
        for flag in ["workspace_from_env", "caller_workspace_from_env"] {
            let mut params = json!({
                "session_id": WORK_TAB,
                "target": WORK_TAB,
                "to": "@all",
                "profile": "Work",
                "workspace": "work-ws",
                "name": "mutated",
                "session_name": "mutated",
                "folder": extra_dir,
                "message": "should not arrive",
                "text": "should not arrive",
                "mode": "on",
                "enabled": true,
            });
            params[flag] = json!(true);
            let err = win.rpc_raw(method, params).unwrap_err();
            assert_eq!(
                err,
                format!(
                    "missing caller identity for {flag}; cannot determine its current workspace"
                ),
                "method={method} flag={flag}"
            );
            // Check profile right away too so a later call cannot mask an earlier switch.
            let current = win.rpc("profile.current", json!({}));
            assert_eq!(
                current["profile_id"], "default",
                "method={method} flag={flag} switched profile to {current}"
            );
        }
    }

    assert_eq!(win.rpc("profile.current", json!({})), before_profile);
    assert_eq!(win.rpc("workspace.list", json!({})), before_ws);
    assert_eq!(win.rpc("tab.list", json!({})), before_tabs);
    assert_eq!(
        win.rpc("workspace.list", json!({ "profile_id": WORK_PROFILE })),
        before_work_ws
    );
    assert_eq!(
        win.rpc("tab.list", json!({ "profile_id": WORK_PROFILE })),
        before_work_tabs
    );
    assert_eq!(
        win.rpc("msg.history", json!({ "session_id": DEF_TAB })),
        before_def_history
    );
    assert_eq!(
        win.rpc("msg.history", json!({ "session_id": WORK_TAB })),
        before_work_history
    );
    assert_eq!(
        DaemonClient::connect(&daemon_sock)
            .unwrap()
            .status()
            .unwrap()
            .sessions
            .len(),
        before_daemon_sessions,
        "no request to start the Work tab may be sent"
    );
    assert_eq!(
        before_tabs["tabs"][0]["session_id"].as_u64(),
        Some(def_sid),
        "Default tab must remain live"
    );

    // Cross-profile tab.focus without any *_from_env flag keeps working.
    win.rpc("tab.focus", json!({ "session_id": WORK_TAB }));
    let after_focus = win.rpc("profile.current", json!({}));
    assert_eq!(after_focus["profile_id"], WORK_PROFILE, "{after_focus}");

    drop(win);
    server.state().shutdown();
    let _ = fs::remove_file(&daemon_sock);
}

#[test]
fn wt_new_with_explicit_workspace_checks_caller_identity_before_git() {
    let dir = Scratch::new("wt-explicit-ws-caller-before-git");
    let bin_dir = dir.0.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let marker = dir.0.join("git-ran");
    let git_stub = bin_dir.join("git");
    fs::write(
        &git_stub,
        format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&git_stub, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let ctl_sock = dir.0.join("ctl.sock");
    let path_env = format!("{}:/usr/bin:/bin", bin_dir.display());
    let out = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .alone()
        .args([
            "wt",
            "new",
            "feat-check",
            "--agent",
            "claude",
            "--workspace",
            "api",
        ])
        .env("PATH", &path_env)
        .env("HOME", &dir.0)
        .env("RUSTERM_SOCKET", &ctl_sock)
        .env("RUSTERM_TAB_SOCKET", &ctl_sock)
        .env("RUSTERM_WORKSPACE", "old")
        .env("RUSTERM_SESSION_ID", "42")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("RUSTERM_PROFILE_ID"),
        "expected missing RUSTERM_PROFILE_ID error, got: {stderr}"
    );
    assert!(
        !marker.exists(),
        "git check-ref-format must not run before caller identity is checked"
    );
}
