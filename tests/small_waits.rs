//! What the user presses while `rustermd` or the disk is late, and that starts
//! no shell (#174, `docs/window-and-rustermd.md`, "Small waits").

mod support;

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rusterm::daemon_client::requests_of_this_thread;
use rusterm::discover::looks_of_this_thread;
use serde_json::{json, Value};
use support::slow_app::{empty_home, wait, App};
use support::slow_daemon::Cut;
use support::PATIENCE;
use surface_app::{Key, KeyOutcome, KeyStroke, Modifiers};
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

/// Longer than any test waits: the tests let the requests go themselves.
const HELD: Duration = Duration::from_secs(60);
/// The window waits for no answer. The shortest limit of a request is 10 s, so
/// a wait is longer than this, also on a busy computer.
const AT_ONCE: Duration = Duration::from_secs(5);
const SWITCHES: [&str; 4] = [
    "telemetry_set_open",
    "telemetry_set_gate",
    "telemetry_set_debug",
    "telemetry_reset",
];
const WORK: &str = "cccccccccccccccccccccccccccccccc";

fn has(harness: &Harness, id: &str) -> bool {
    harness.runtime().dom().by_id(id).is_some()
}

fn press(app: &mut App, id: &str) {
    assert!(has(&app.harness, id), "no {id}");
    let start = Instant::now();
    app.harness.runtime_mut().activate(id).expect("a press");
    app.harness.draw();
    app.harness.draw();
    let took = start.elapsed();
    assert!(took < AT_ONCE, "{id} waited: {took:?}");
}

fn says(harness: &Harness, text: &str) -> bool {
    let dom = harness.runtime().dom();
    let mut all = dom.iter().filter_map(|(_, node)| node.text_value());
    all.any(|value| value.contains(text))
}

/// The switches that `rustermd` was asked for, in their order.
fn switches(app: &App) -> Vec<String> {
    let mut all = app.daemon.order();
    all.retain(|op| SWITCHES.contains(&&**op));
    all
}

fn wait_for_switches(app: &mut App, want: usize) {
    let deadline = Instant::now() + PATIENCE;
    while switches(app).len() < want {
        assert!(Instant::now() < deadline, "{:?}", switches(app));
        app.serve(Duration::from_millis(20));
    }
}

fn limit(app: &App) -> Value {
    app.daemon.last("telemetry_set_gate").expect("a gate")["limit"].clone()
}

/// The window with the button of the telemetry panel.
fn telemetry(tag: &str) -> App {
    empty_home();
    with_telemetry(App::open(tag))
}

fn with_telemetry(mut app: App) -> App {
    // The Inspector needs room.
    app.harness.resize(1500., 900.);
    app.harness.draw();
    press(&mut app, "inspector-toggle-btn");
    wait(&mut app.harness, "the button", |h| has(h, "sys-capsule"));
    app.settle();
    app
}

#[test]
fn the_telemetry_switches_do_not_wait_and_stay_in_order() {
    let mut app = telemetry("switches");
    app.daemon.hold(&SWITCHES, HELD);
    press(&mut app, "sys-capsule");
    assert!(has(&app.harness, "telemetry-panel"));
    // On its way, so the next ones wait behind it.
    wait_for_switches(&mut app, 1);
    for id in ["gate-inc", "gate-inc", "telemetry-reset", "gate-inc"] {
        press(&mut app, id);
    }
    press(&mut app, "telemetry-close");
    assert!(!has(&app.harness, "telemetry-panel"));
    app.daemon.release();
    wait_for_switches(&mut app, 4);
    app.serve(Duration::from_millis(300));
    // Only the newest of two values, and the reset in its place.
    let all = [
        "telemetry_set_open",
        "telemetry_reset",
        "telemetry_set_gate",
        "telemetry_set_open",
    ];
    assert_eq!(switches(&app), all);
    let last = app.daemon.last("telemetry_set_open").unwrap();
    assert_eq!(last["open"], false);
    let mine = requests_of_this_thread();
    let waited = mine.iter().find(|op| SWITCHES.contains(&&***op));
    assert_eq!(waited, None);
}

#[test]
fn a_key_to_another_profile_ends_the_sampling_after_the_switches_before_it() {
    let folder = Folder::new("sampling");
    let mut app = with_telemetry(two_profiles("sampling", &folder));
    app.daemon.hold(&SWITCHES, HELD);
    press(&mut app, "sys-capsule");
    wait_for_switches(&mut app, 1);
    press(&mut app, "gate-inc");
    assert!(matches!(profile_key(&mut app, 2), KeyOutcome::Consumed));
    assert!(!has(&app.harness, "telemetry-panel"));
    app.daemon.release();
    wait_for_switches(&mut app, 3);
    app.serve(Duration::from_millis(300));
    let all = [
        "telemetry_set_open",
        "telemetry_set_gate",
        "telemetry_set_open",
    ];
    assert_eq!(switches(&app), all);
    let last = app.daemon.last("telemetry_set_open").unwrap();
    assert_eq!(last["open"], false);
    assert_eq!(app.ask("profile.current")["name"], "Work");
}

/// What `rustermd` says of the gate and of the trace of the first tab. `calls`
/// is shown, so a test sees that it has arrived.
fn hear(app: &mut App, calls: u64, limit: usize, trace: bool) {
    let tab = json!({"id": "0", "debug_trace": trace});
    let snapshot = json!({"total_calls": calls, "gate_limit": limit, "sessions": [tab]});
    app.daemon
        .push(&json!({"event": "telemetry", "snapshot": snapshot}));
    let calls = calls.to_string();
    wait(&mut app.harness, "the news", |h| says(h, &calls));
}

#[test]
fn older_news_do_not_change_what_was_pressed() {
    let mut app = telemetry("older-news");
    press(&mut app, "sys-capsule");
    hear(&mut app, 70_001, 4, false);
    app.settle();
    app.daemon.hold(&SWITCHES, HELD);
    press(&mut app, "gate-inc");
    press(&mut app, "telemetry-debug-toggle");
    // On its way, and from before the presses.
    hear(&mut app, 70_002, 4, false);
    assert!(says(&app.harness, "/ 5 active"));
    press(&mut app, "gate-inc");
    assert!(says(&app.harness, "/ 6 active"));
    // Off again.
    press(&mut app, "telemetry-debug-toggle");
    hear(&mut app, 70_003, 5, true);
    assert!(says(&app.harness, "/ 6 active"));
    app.daemon.release();
    let deadline = Instant::now() + PATIENCE;
    while app.daemon.last("telemetry_set_debug").is_none()
        || app
            .daemon
            .last("telemetry_set_gate")
            .is_none_or(|gate| gate["limit"] != 6)
        || app.daemon.last("telemetry_set_debug").unwrap()["enabled"] != false
    {
        assert!(Instant::now() < deadline, "{:?}", switches(&app));
        app.serve(Duration::from_millis(20));
    }
    app.settle();
    // Read before the switches, and later than their answers.
    hear(&mut app, 70_004, 4, true);
    assert!(says(&app.harness, "/ 6 active"));
    // What rush says after that is true: it can have refused.
    hear(&mut app, 70_005, 9, false);
    assert!(says(&app.harness, "/ 9 active"));
}

/// The next connection is one to another `rustermd`. It has other tabs with the
/// same numbers. The panel does not wait for an answer that never comes.
#[test]
fn another_rustermd_gets_no_telemetry_switch() {
    let mut app = telemetry("switch-another");
    press(&mut app, "sys-capsule");
    hear(&mut app, 70_001, 4, false);
    app.settle();
    let before = switches(&app);
    app.daemon.replace();
    press(&mut app, "gate-inc");
    press(&mut app, "telemetry-debug-toggle");
    assert!(says(&app.harness, "/ 5 active"));
    let deadline = Instant::now() + PATIENCE;
    for calls in 70_002.. {
        hear(&mut app, calls, 4, false);
        if says(&app.harness, "/ 4 active") {
            break;
        }
        assert!(Instant::now() < deadline, "the panel still waits");
        app.serve(Duration::from_millis(20));
    }
    assert_eq!(switches(&app), before);
}

#[test]
fn a_quit_sends_the_last_switch() {
    let mut app = telemetry("quit-switch");
    press(&mut app, "sys-capsule");
    press(&mut app, "gate-inc");
    wait_for_switches(&mut app, 2);
    app.settle();
    let before = limit(&app).as_u64().unwrap();
    // The window that closes waits for at most 1 s.
    let late = Duration::from_millis(100);
    app.daemon.hold(&["telemetry_set_gate"], late);
    press(&mut app, "gate-inc");
    let runtime = app.harness.runtime_mut();
    assert!(!runtime.request_close().expect("a question"));
    app.harness.draw();
    let runtime = app.harness.runtime_mut();
    runtime.activate("quit-detach").expect("a press");
    assert_eq!(limit(&app), before + 1);
}

struct Folder(PathBuf);

impl Folder {
    fn new(tag: &str) -> Self {
        let name = format!("rt-small-{tag}-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(fs::canonicalize(path).unwrap())
    }

    fn repo(&self, name: &str) -> PathBuf {
        let repo = self.0.join(name);
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        repo
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A window with the profiles Default, in view, and "Work", without a tab.
fn two_profiles(tag: &str, folder: &Folder) -> App {
    empty_home();
    let file = folder.0.join("workspaces.json");
    let tab = json!({"folder": folder.0});
    let home = json!([{"name": "home", "folder": null, "selected": 0, "tabs": [tab]}]);
    let saved = json!({
        "version": 2, "selected": 0, "profile_index": 0, "workspaces": home,
        "inactive": [{
            "profile": {"id": WORK, "name": "Work", "source": "oauth", "configured": true},
            "selected": 0, "workspaces": [],
        }],
    });
    fs::write(&file, saved.to_string()).unwrap();
    App::keeping(tag, Clipboard::memory(), Some(file), |_| {})
}

/// ⌃⌘ with the number of a profile (#218).
fn profile_key(app: &mut App, number: usize) -> KeyOutcome {
    let chord = Modifiers {
        control: true,
        meta: true,
        ..Modifiers::default()
    };
    let key = Key::Character(number.to_string());
    let start = Instant::now();
    let outcome = app
        .harness
        .key_stroke(&KeyStroke::new(Some(key), chord), None);
    app.harness.draw();
    let took = start.elapsed();
    assert!(took < AT_ONCE, "the key waited: {took:?}");
    outcome
}

/// The window asks whether the profile "Work" shall be removed.
fn removing(tag: &str, folder: &Folder) -> App {
    let mut app = two_profiles(tag, folder);
    app.call("profile.select", json!({"profile": "Work"}));
    app.settle();
    for id in ["profile-menu-button", "profile-manage", "profile-remove"] {
        press(&mut app, id);
    }
    app
}

fn profiles(app: &mut App) -> Vec<String> {
    let list = app.ask("profile.list");
    let all = list["profiles"].as_array().expect("profiles").iter();
    all.map(|p| p["name"].as_str().unwrap().to_owned())
        .collect()
}

fn asked(app: &mut App) {
    let deadline = Instant::now() + PATIENCE;
    while app.daemon.asked("pipeline", None) == 0 {
        assert!(Instant::now() < deadline, "rustermd was not asked");
        app.serve(Duration::from_millis(5));
    }
}

fn removed(app: &mut App) {
    wait(&mut app.harness, "the removal", |h| {
        !has(h, "profile-confirm")
    });
    assert_eq!(profiles(app), ["Default"]);
}

#[test]
fn a_profile_is_removed_when_the_answer_is_there_and_not_before() {
    let folder = Folder::new("remove");
    let mut app = removing("remove", &folder);
    app.daemon.hold(&["pipeline"], HELD);
    press(&mut app, "profile-confirm");
    asked(&mut app);
    assert_eq!(profiles(&mut app), ["Default", "Work"]);
    // Again, while the answer is on its way.
    press(&mut app, "profile-confirm");
    app.serve(Duration::from_millis(100));
    assert_eq!(profiles(&mut app), ["Default", "Work"]);
    app.daemon.release();
    removed(&mut app);
    assert_eq!(app.ask("profile.current")["name"], "Default");
    assert_eq!(app.daemon.asked("pipeline", None), 1);
    let mine = requests_of_this_thread();
    assert!(!mine.contains(&"pipeline".to_owned()));
}

#[test]
fn removing_a_profile_through_the_ui_permanently_deactivates_its_mailbox_profile() {
    let folder = Folder::new("remove-mail");
    let mailbox_dir = folder.0.join("mailbox");
    let store = rusterm::mailbox::rpc::open_or_init_store(mailbox_dir, "rusterm")
        .expect("init sibling mailbox store");
    const WORK_TAB: &str = "00000000-0000-4000-8000-0000000000a1";
    store
        .register_route(WORK, WORK_TAB, "ws", "work-tab", Some(1))
        .expect("register Work profile route");

    let work_caller = rusterm::mailbox::CallerIdentity {
        channel: "rusterm".to_owned(),
        profile_id: WORK.to_owned(),
        tab_id: WORK_TAB.to_owned(),
        kind: rusterm::mailbox::CallerKind::Tab,
    };
    let initial = store
        .addresses(&work_caller)
        .expect("Work route must be usable before removal");
    assert!(initial
        .iter()
        .any(|a| a.tab_id == WORK_TAB && a.state == rusterm::mailbox::RouteState::Open));

    let mut app = removing("remove-mail", &folder);
    press(&mut app, "profile-confirm");
    asked(&mut app);
    removed(&mut app);
    assert_eq!(app.ask("profile.current")["name"], "Default");

    // Wait for the background mail worker to commit the explicit deactivation
    // triggered by the real UI removal path (never calling deactivate_profile directly).
    let deadline = Instant::now() + PATIENCE;
    let deactivated_err = loop {
        match store.addresses(&work_caller) {
            Err(err @ rusterm::mailbox::MailboxError::Forbidden { .. }) => break err,
            Ok(_) if Instant::now() < deadline => {
                app.serve(Duration::from_millis(20));
            }
            other => panic!(
                "Work profile must be permanently deactivated after UI removal, got: {other:?}"
            ),
        }
    };
    assert!(
        matches!(
            deactivated_err,
            rusterm::mailbox::MailboxError::Forbidden { .. }
        ),
        "expected Forbidden for removed Work profile, got: {deactivated_err:?}"
    );

    // A stale snapshot still containing Work must never resurrect it.
    let wait_lock = rusterm::local_store::LockWait::with_timeout(PATIENCE);
    store
        .reconcile_lifecycle_with(&wait_lock, || {
            Some((
                vec![WORK.to_owned()],
                Vec::new(),
                vec![rusterm::mailbox::store::LifecycleRoute {
                    profile_id: WORK.to_owned(),
                    tab_id: WORK_TAB.to_owned(),
                    workspace: "ws".to_owned(),
                    name: "work-tab".to_owned(),
                    numeric_session_id: Some(1),
                    open: true,
                }],
            ))
        })
        .expect("reconcile stale snapshot");
    let after_stale = store
        .addresses(&work_caller)
        .expect_err("stale snapshot must not resurrect explicitly removed Work profile");
    assert!(
        matches!(
            after_stale,
            rusterm::mailbox::MailboxError::Forbidden { .. }
        ),
        "expected Forbidden after stale snapshot, got: {after_stale:?}"
    );
}

fn allocate_saved_intent_dir(pid: u32) -> (PathBuf, String) {
    use std::os::unix::fs::PermissionsExt;

    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let base = std::env::temp_dir();
    for _ in 0..64 {
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = base.join(format!("rt-small-saved-intent-{pid}-{n}"));
        match fs::create_dir(&path) {
            Ok(()) => {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                    .expect("chmod 0700 handoff dir");
                let canonical = fs::canonicalize(&path).expect("canonicalize handoff dir");
                let marker = format!("saved-intent:{pid}:{n}");
                return (canonical, marker);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => panic!("atomic create_dir failed for {}: {e}", path.display()),
        }
    }
    panic!("exhausted unique handoff dir attempts for pid {pid}");
}

struct OwnedHandoffDir(PathBuf);

impl Drop for OwnedHandoffDir {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.0) {
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }
}

#[test]
#[ignore]
fn explicit_profile_removal_child_reopen_helper() {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    const WORK_TAB: &str = "00000000-0000-4000-8000-0000000000a2";
    // SAFETY: `getppid` takes no arguments and has no preconditions.
    let ppid = unsafe { libc::getppid() } as u32;
    let dir = std::env::current_dir().expect("child cwd");

    let dir_meta = fs::symlink_metadata(&dir)
        .unwrap_or_else(|e| panic!("child handoff dir {} missing: {e}", dir.display()));
    assert!(
        dir_meta.file_type().is_dir() && !dir_meta.file_type().is_symlink(),
        "child handoff dir must be a real directory (not symlink)"
    );
    assert_eq!(
        dir_meta.permissions().mode() & 0o777,
        0o700,
        "child handoff dir must have mode 0700"
    );
    let expected_name_prefix = format!("rt-small-saved-intent-{ppid}-");
    let dir_name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    assert!(
        dir_name.starts_with(&expected_name_prefix),
        "unexpected child handoff dir name: {dir_name:?}"
    );
    let expected_parent = fs::canonicalize(std::env::temp_dir()).expect("canonical temp_dir");
    let actual_parent = fs::canonicalize(dir.parent().expect("dir parent")).expect("parent");
    assert_eq!(
        actual_parent, expected_parent,
        "child handoff dir must reside directly under temp_dir"
    );

    let marker_path = dir.join("reopen.marker");
    let marker_meta = fs::symlink_metadata(&marker_path)
        .unwrap_or_else(|e| panic!("child reopen marker {} missing: {e}", marker_path.display()));
    assert!(
        marker_meta.file_type().is_file() && !marker_meta.file_type().is_symlink(),
        "child reopen marker must be a regular file"
    );
    let marker = fs::read_to_string(&marker_path).expect("read reopen.marker");
    let expected_prefix = format!("saved-intent:{ppid}:");
    assert!(
        marker.starts_with(&expected_prefix),
        "unexpected reopen.marker contents: {marker:?}"
    );

    let store_file = dir.join("workspaces.json");
    let sf_meta = fs::symlink_metadata(&store_file).expect("workspaces.json metadata");
    assert!(
        sf_meta.file_type().is_file() && !sf_meta.file_type().is_symlink(),
        "workspaces.json must be a regular file"
    );

    let mailbox_dir = dir.join("mailbox");
    let work_caller = rusterm::mailbox::CallerIdentity {
        channel: "rusterm".to_owned(),
        profile_id: WORK.to_owned(),
        tab_id: WORK_TAB.to_owned(),
        kind: rusterm::mailbox::CallerKind::Tab,
    };

    empty_home();
    let mut app = App::keeping(
        "saved-intent-reopen",
        Clipboard::memory(),
        Some(store_file),
        |_| {},
    );
    let store = rusterm::mailbox::rpc::open_or_init_store(mailbox_dir, "rusterm")
        .expect("open sibling mailbox store in child");
    let deadline = Instant::now() + PATIENCE;
    let deactivated = loop {
        match store.addresses(&work_caller) {
            Err(rusterm::mailbox::MailboxError::Forbidden { .. }) => break true,
            Ok(_) if Instant::now() < deadline => {
                app.serve(Duration::from_millis(20));
            }
            Ok(_) => break false,
            Err(err) => panic!("unexpected mailbox error in child: {err:?}"),
        }
    };
    assert!(
        deactivated,
        "reopened child process must finish pending explicit deactivation of Work from persisted Saved state"
    );

    // Record exclusive completion proof so parent never mistakes a 0-test `--exact` exit 0 for success.
    let done_path = dir.join("child.done");
    let mut done_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&done_path)
        .expect("create child.done marker");
    done_file
        .write_all(format!("done:{marker}").as_bytes())
        .expect("write child.done marker");
}

#[test]
fn explicit_profile_removal_survives_restart_when_mail_lock_blocks_commit() {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    const WORK_TAB: &str = "00000000-0000-4000-8000-0000000000a2";
    let work_caller = rusterm::mailbox::CallerIdentity {
        channel: "rusterm".to_owned(),
        profile_id: WORK.to_owned(),
        tab_id: WORK_TAB.to_owned(),
        kind: rusterm::mailbox::CallerKind::Tab,
    };

    // Parent phase: atomically create a brand new 0700 handoff dir (never pre-deleting).
    let pid = std::process::id();
    let (handoff_path, marker) = allocate_saved_intent_dir(pid);
    let _handoff_guard = OwnedHandoffDir(handoff_path.clone());
    let mut marker_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(handoff_path.join("reopen.marker"))
        .expect("create reopen.marker");
    marker_file
        .write_all(marker.as_bytes())
        .expect("write reopen.marker");
    drop(marker_file);

    let store_file = handoff_path.join("workspaces.json");
    let mailbox_dir = handoff_path.join("mailbox");
    let store = rusterm::mailbox::rpc::open_or_init_store(mailbox_dir.clone(), "rusterm")
        .expect("init sibling mailbox store");
    store
        .register_route(WORK, WORK_TAB, "ws", "work-tab", Some(1))
        .expect("register Work profile route");
    assert!(store.addresses(&work_caller).is_ok());

    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(mailbox_dir.join("mail.lock"))
        .expect("open mail.lock");
    // SAFETY: `lock_file` owns an open fd.
    let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(rc, 0, "failed to acquire exclusive flock on mail.lock");

    // Reuse `handoff_path` directly without going through `Folder::new` (which pre-deletes).
    empty_home();
    let tab = json!({"folder": handoff_path});
    let home = json!([{"name": "home", "folder": null, "selected": 0, "tabs": [tab]}]);
    let saved = json!({
        "version": 2, "selected": 0, "profile_index": 0, "workspaces": home,
        "inactive": [{
            "profile": {"id": WORK, "name": "Work", "source": "oauth", "configured": true},
            "selected": 0, "workspaces": [],
        }],
    });
    fs::write(&store_file, saved.to_string()).expect("write initial workspaces.json");
    let mut app = App::keeping(
        "saved-intent",
        Clipboard::memory(),
        Some(store_file.clone()),
        |_| {},
    );
    app.call("profile.select", json!({"profile": "Work"}));
    app.settle();
    for id in ["profile-menu-button", "profile-manage", "profile-remove"] {
        press(&mut app, id);
    }
    press(&mut app, "profile-confirm");
    asked(&mut app);
    removed(&mut app);

    // Wait for workspaces.json Saver to persist the profile removal.
    let save_deadline = Instant::now() + PATIENCE;
    while fs::read_to_string(&store_file).is_ok_and(|text| text.contains(WORK)) {
        let parsed: Value =
            serde_json::from_str(&fs::read_to_string(&store_file).unwrap()).unwrap_or(Value::Null);
        let still_in_inactive = parsed["inactive"].as_array().is_some_and(|arr| {
            arr.iter()
                .any(|p| p["profile"]["id"].as_str() == Some(WORK))
        });
        if !still_in_inactive {
            break;
        }
        assert!(
            Instant::now() < save_deadline,
            "timed out waiting for Saver to persist Work removal in workspaces.json"
        );
        app.serve(Duration::from_millis(20));
    }

    // Drop the window while mail.lock is still held so DB commit could not finish.
    drop(app);
    // SAFETY: `lock_file` owns an open fd.
    unsafe {
        libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN);
    }
    drop(lock_file);

    assert!(
        store.addresses(&work_caller).is_ok(),
        "Work must still be active in DB before child restart (blocked by mail.lock)"
    );

    // Spawn a dedicated ignored child test in our exact new 0700 handoff dir.
    let mut child = std::process::Command::new(std::env::current_exe().expect("current_exe"))
        .current_dir(&handoff_path)
        .arg("--ignored")
        .arg("--exact")
        .arg("explicit_profile_removal_child_reopen_helper")
        .arg("--nocapture")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn child reopen process");
    let child_deadline = Instant::now() + PATIENCE + Duration::from_secs(10);
    let status = loop {
        match child.try_wait().expect("poll child reopen process") {
            Some(s) => break s,
            None if Instant::now() < child_deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child reopen process timed out");
            }
        }
    };
    let output = child.wait_with_output().expect("collect child output");
    assert!(
        status.success(),
        "child reopen failed (status={status}): stdout='{}' stderr='{}'",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // Require the child's exclusive completion marker (never trust exit 0 alone).
    let done_path = handoff_path.join("child.done");
    let done_meta = fs::symlink_metadata(&done_path)
        .expect("child.done marker must exist after child test executes");
    assert!(
        done_meta.file_type().is_file() && !done_meta.file_type().is_symlink(),
        "child.done must be a regular file"
    );
    let done_text = fs::read_to_string(&done_path).expect("read child.done");
    assert_eq!(
        done_text,
        format!("done:{marker}"),
        "child.done contents mismatch"
    );
}

#[test]
fn legacy_saved_without_pending_deactivations_loads_and_creates_no_mailbox() {
    let folder = Folder::new("legacy-saved-mail");
    let mut app = two_profiles("legacy-saved-mail", &folder);
    app.settle();
    assert_eq!(profiles(&mut app), ["Default", "Work"]);
    assert!(
        !folder.0.join("mailbox").exists(),
        "loading a legacy Saved file without mail requests must not create a mailbox dir or DB"
    );
}

#[test]
fn a_key_to_another_profile_does_not_disturb_a_removal() {
    let folder = Folder::new("key");
    let mut app = removing("key", &folder);
    app.daemon.hold(&["pipeline"], HELD);
    press(&mut app, "profile-confirm");
    asked(&mut app);
    profile_key(&mut app, 1);
    assert_eq!(app.ask("profile.current")["name"], "Work");
    assert!(has(&app.harness, "profile-confirm"));
    app.daemon.release();
    removed(&mut app);
}

#[test]
fn cancel_takes_the_removal_of_a_profile_back() {
    let folder = Folder::new("cancel");
    let mut app = removing("cancel", &folder);
    app.daemon.hold(&["pipeline"], HELD);
    press(&mut app, "profile-confirm");
    asked(&mut app);
    press(&mut app, "profile-close");
    // The question again, which nobody has answered yet.
    press(&mut app, "profile-remove");
    app.daemon.release();
    app.serve(Duration::from_secs(1));
    assert_eq!(profiles(&mut app), ["Default", "Work"]);
    assert!(has(&app.harness, "profile-confirm"));
    press(&mut app, "profile-confirm");
    removed(&mut app);
}

#[test]
fn a_profile_that_got_a_tab_meanwhile_is_not_removed() {
    let folder = Folder::new("used");
    let mut app = removing("used", &folder);
    app.daemon.hold(&["pipeline"], HELD);
    press(&mut app, "profile-confirm");
    asked(&mut app);
    let params = json!({"name": "late", "folder": folder.0, "select": false});
    app.call("workspace.create", params);
    app.daemon.release();
    wait(&mut app.harness, "the reason", |h| {
        says(h, "Close active workspaces")
    });
    assert_eq!(profiles(&mut app), ["Default", "Work"]);
    let running = app.direct.status().expect("status").sessions;
    assert!(running.iter().all(|tab| tab.exit.is_none()));
    assert_eq!(running.len(), 2);
}

#[test]
fn without_an_answer_no_profile_is_removed() {
    let folder = Folder::new("lost");
    let mut app = removing("lost", &folder);
    app.daemon.cut("pipeline", Cut::Before);
    press(&mut app, "profile-confirm");
    asked(&mut app);
    app.serve(Duration::from_secs(1));
    assert_eq!(profiles(&mut app), ["Default", "Work"]);
    assert!(has(&app.harness, "profile-confirm"));
    // It can be tried again.
    press(&mut app, "profile-confirm");
    removed(&mut app);
}

/// Not for a new folder in `workspace.update`: the window still looks at that.
#[test]
fn the_window_reads_no_folder_for_the_kind_of_a_workspace() {
    empty_home();
    let folder = Folder::new("kind");
    let repo = folder.repo("one");
    let mut app = App::open("kind");
    let before = looks_of_this_thread();
    let params = json!({"name": "one", "folder": repo, "select": false});
    let made = app.call("workspace.create", params);
    assert_eq!(made["kind"], "repo");
    app.settle();
    for (method, params) in [
        ("workspace.select", json!({"workspace": "one"})),
        ("workspace.pin", json!({"workspace": "one", "pinned": true})),
        (
            "workspace.update",
            json!({"workspace": "one", "name": "two"}),
        ),
        ("workspace.move", json!({"workspace": "two", "index": 0})),
    ] {
        assert_eq!(app.call(method, params)["kind"], "repo", "{method}");
    }
    for (method, params) in [
        ("workspace.list", json!({})),
        ("workspace.sort", json!({"order": "name"})),
    ] {
        let list = app.call(method, params);
        let all = list["workspaces"].as_array().expect("a list");
        let kind = |name: &str| {
            let of = all.iter().find(|ws| ws["name"] == name);
            of.expect("the workspace")["kind"].clone()
        };
        assert_eq!(kind("home"), "folder", "{method}");
        assert_eq!(kind("two"), "repo", "{method}");
    }
    assert_eq!(looks_of_this_thread(), before);
}

#[test]
fn the_settings_say_where_a_worktree_goes_without_a_look_from_the_window() {
    empty_home();
    let folder = Folder::new("settings");
    let repo = folder.repo("shop/main");
    let mut app = App::open("settings");
    app.call("workspace.create", json!({"name": "one", "folder": repo}));
    app.settle();
    let before = looks_of_this_thread();
    press(&mut app, "rename-workspace");
    wait(&mut app.harness, "the path", |h| says(h, "New worktree: "));
    for (choice, place) in [
        ("ws-grouped", "New worktree: shop/main-wt/<name>"),
        ("ws-alongside", "New worktree: shop/<name>"),
    ] {
        press(&mut app, choice);
        assert!(says(&app.harness, place), "{choice}");
    }
    assert_eq!(looks_of_this_thread(), before);
}
