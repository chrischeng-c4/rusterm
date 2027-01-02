//! Step 1 of #561: unique workspace names across all profiles, refusing
//! invalid given names, numbering auto names, first-start repair with backup
//! and `names-changed.json`, and running-tab `workspace_from_env` lookup.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rusterm::control::send_request;
use rusterm::Launch;
use serde_json::{json, Value};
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

    let created = win.rpc("workspace.create", json!({ "folder": a, "name": "Docs" }));
    assert_eq!(created["name"], "Docs");

    let created_b = win.rpc("workspace.create", json!({ "folder": b, "name": "Beta" }));
    let b_idx = created_b["index"].as_u64().unwrap();

    // Taken in same profile (case-insensitive & invisible char).
    let err = win
        .rpc_raw("workspace.create", json!({ "folder": c, "name": "docs" }))
        .unwrap_err();
    assert_eq!(err, "Another workspace is called “Docs”.");

    let err_invis = win
        .rpc_raw(
            "workspace.create",
            json!({ "folder": c, "name": "do\u{200b}cs" }),
        )
        .unwrap_err();
    assert_eq!(err_invis, "Another workspace is called “Docs”.");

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
                "name": "docs",
                "folder": c,
                "worktree_layout": "alongside",
                "auto_nudge": "on"
            }),
        )
        .unwrap_err();
    assert_eq!(upd_err, "Another workspace is called “Docs”.");
    let after = win.rpc("workspace.list", json!({}));
    assert_eq!(after, before);

    // Case-only rename on self works.
    let renamed = win.rpc(
        "workspace.update",
        json!({ "workspace": "Docs", "name": "docs" }),
    );
    assert_eq!(renamed["name"], "docs");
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
    let f1 = dir.folder("docs");
    let f2 = dir.folder("checkout");
    let mut win = ControlWin::open("uw-dlg", None);

    win.rpc("workspace.create", json!({ "folder": f1, "name": "docs" }));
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

    // Type taken name `docs` and submit.
    replace_text(&mut win.harness, "workspace-name", "docs");
    click(&mut win.harness, "workspace-settings-dialog-confirm");

    // Dialog stays open, typed text stays, exact error shown, confirm disabled.
    assert!(win
        .harness
        .runtime()
        .dom()
        .by_id("workspace-settings-dialog")
        .is_some());
    assert_eq!(field_value(&win.harness, "workspace-name"), "docs");
    let all = texts(&win.harness);
    assert!(
        all.iter()
            .any(|t| t == "Another workspace is called “docs”."),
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
