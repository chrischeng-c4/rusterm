//! The real agy, by hand only (#532): REAL_HOME, REAL_USER, REAL_PATH, REAL_DIR (a trusted
//! folder), `--ignored --test-threads=1`.
//!
//! 1. Opens a real `agy`, creates a conversation, and reads its conversation id from
//!    `<REAL_HOME>/.gemini/antigravity-cli/presence/*.lock`.
//! 2. Starts a fresh window whose saved tab holds that `agy` conversation as "Not started".
//!    To let the test Rusterm find the real conversation without writing any Rusterm config or
//!    workspace files under `REAL_HOME`, the test sets `HOME` to a temporary `test-home` inside
//!    `CARGO_TARGET_TMPDIR` (restored on drop) containing symlinks only for
//!    `.gemini/antigravity-cli/{conversations,presence}`, while the workspace file stays in the
//!    temporary folder and the child shell explicitly exports `REAL_HOME`.
//! 3. Sends a message with `msg.send` to that unstarted tab, verifies `"starting"`, waits for
//!    `msg.history` to settle as `"delivered"`, and confirms `agy` answered with the requested word.
mod support;

use std::ffi::{CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const PROC_ALL_PIDS: u32 = 1;

#[link(name = "proc")]
extern "C" {
    fn proc_listpidspath(
        kind: u32,
        info: u32,
        path: *const libc::c_char,
        flags: u32,
        buffer: *mut libc::c_void,
        size: libc::c_int,
    ) -> libc::c_int;
}

fn process_ppid(pid: u32) -> Option<u32> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: zeroed `proc_bsdinfo` is valid and `size` matches its size.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let read = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size);
        (read == size).then_some(info.pbi_ppid)
    }
}

/// True only when `pid` is `root` or a direct/indirect child of `root`.
fn is_descendant_of(mut pid: u32, root: u32) -> bool {
    for _ in 0..32 {
        if pid == root {
            return true;
        }
        let Some(ppid) = process_ppid(pid) else {
            return false;
        };
        if ppid == 0 || ppid == pid {
            return false;
        }
        pid = ppid;
    }
    false
}

/// Returns the PIDs currently holding `path` open, or `None` if undetermined.
fn lock_holders(path: &Path) -> Option<Vec<u32>> {
    let path = std::fs::canonicalize(path).ok()?;
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut pids = [0 as libc::pid_t; 32];
    // SAFETY: `path` is NUL-terminated and `size` matches `pids`.
    let got = unsafe {
        proc_listpidspath(
            PROC_ALL_PIDS,
            0,
            CStr::as_ptr(&path),
            0,
            pids.as_mut_ptr().cast(),
            std::mem::size_of_val(&pids) as libc::c_int,
        )
    };
    if got < 0 {
        return None;
    }
    let count = (got as usize) / std::mem::size_of::<libc::pid_t>();
    let count = count.min(pids.len());
    Some(
        pids[..count]
            .iter()
            .filter_map(|&pid| u32::try_from(pid).ok())
            .filter(|&pid| pid != 0)
            .collect(),
    )
}

/// Finds the unique `agy` conversation id whose presence lock is held by
/// `owner_pid` or one of its descendants. Fails closed if ambiguous or unknown.
fn owned_lock_id(home: &str, owner_pid: u32) -> String {
    let dir = Path::new(home).join(".gemini/antigravity-cli/presence");
    let entries = std::fs::read_dir(dir).expect("presence dir");
    let mut matches = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".lock") else {
            continue;
        };
        let path = entry.path();
        let Some(holders) = lock_holders(&path) else {
            panic!("cannot determine holder of {name}");
        };
        if holders
            .into_iter()
            .any(|pid| is_descendant_of(pid, owner_pid))
        {
            matches.push(id.to_owned());
        }
    }
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one agy lock owned by pid {owner_pid}, found {matches:?}"
    );
    matches.remove(0)
}

use rusterm::daemon::SpawnSessionRequest;
use serde_json::json;
use support::sh;
use support::slow_app::{App, ECHO};
use support::Window;
use surface_platform::Clipboard;

/// Deletes the temporary directory created by a test even when an assertion fails.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(name: &str) -> Self {
        let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).expect("scratch");
        Self(path)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Temporarily overrides `HOME` for this process (`--test-threads=1`) and
/// restores the previous value on drop.
struct HomeGuard(Option<std::ffi::OsString>);

impl HomeGuard {
    fn set(path: &Path) -> Self {
        let prev = std::env::var_os("HOME");
        std::env::set_var("HOME", path);
        Self(prev)
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        match &self.0 {
            Some(prev) => std::env::set_var("HOME", prev),
            None => std::env::remove_var("HOME"),
        }
    }
}

/// Creates a minimal `test-home` that symlinks only `agy`'s read-only
/// `conversations` and `presence` directories from `real_home`, keeping Rusterm
/// config and workspace files completely out of `real_home`.
fn link_agy_home(test_home: &Path, real_home: &str) {
    let real_data = Path::new(real_home).join(".gemini/antigravity-cli");
    let test_data = test_home.join(".gemini/antigravity-cli");
    std::fs::create_dir_all(&test_data).expect("test agy data dir");
    for sub in ["conversations", "presence"] {
        let src = real_data.join(sub);
        if src.exists() {
            std::os::unix::fs::symlink(src, test_data.join(sub)).expect("symlink agy dir");
        }
    }
}

fn screen(app: &App, sid: u64) -> String {
    app.direct.tail_lines(sid, 400).expect("tail").join("\n")
}

fn wait(app: &mut App, sid: u64, limit: u64, done: impl Fn(&str, &str) -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(limit);
    while Instant::now() < end {
        app.serve(Duration::from_millis(150));
        let now = app.call("tab.status", json!({"session_id": sid}))["status"]
            .as_str()
            .unwrap_or("?")
            .to_owned();
        if done(&now, &screen(app, sid)) {
            return true;
        }
    }
    false
}

fn rest(now: &str) -> bool {
    now == "idle" || now == "done"
}

fn write_saved_agy_tab(path: &Path, dir: &str, conv_id: &str) {
    let saved = json!({
        "version": 2,
        "selected": 0,
        "workspaces": [
            {
                "name": "w",
                "folder": dir,
                "selected": 0,
                "pinned": false,
                "tabs": [
                    {
                        "tab_id": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
                        "folder": dir,
                        "pinned": true,
                        "session_name": "sender"
                    },
                    {
                        "tab_id": "11111111-2222-4333-8444-555555555555",
                        "folder": dir,
                        "pinned": false,
                        "session_name": "target-agy",
                        "other_agent": {
                            "kind": "agy",
                            "session_id": conv_id,
                            "waits": true,
                            "asked": false
                        }
                    }
                ]
            }
        ]
    });
    std::fs::write(path, serde_json::to_vec_pretty(&saved).expect("json")).expect("save");
}

#[test]
fn saved_agy_tab_loads_as_not_started() {
    let scratch = ScratchDir::new("held-agy-save-check");
    let saved_file = scratch.0.join("workspaces.json");
    let dir = scratch.0.to_string_lossy().into_owned();
    let conv_id = "22222222-3333-4444-5555-666666666666";
    write_saved_agy_tab(&saved_file, &dir, conv_id);

    let mut window = Window::keeping(
        || {
            Ok(rusterm::Launch {
                options: sh(ECHO),
                fallback: false,
            })
        },
        saved_file,
    );
    window.wait("the first tab", |w| {
        w.has("session-0") && w.has("session-1")
    });
    assert_eq!(window.name("session-1"), "target-agy, agy, Not started");
    drop(window);
    let saved_path = scratch.0.clone();
    drop(scratch);
    assert!(!saved_path.exists());
}

#[test]
#[ignore = "starts the real Antigravity CLI"]
fn message_for_unstarted_agy_tab_is_delivered_after_resume() {
    let var = |name: &str| std::env::var(name).unwrap();
    let (home, dir) = (var("REAL_HOME"), var("REAL_DIR"));
    let (path, user) = (var("REAL_PATH"), var("REAL_USER"));

    // Step 1: start a real agy once to obtain a resumable conversation id.
    let mut seed = App::with("ragyheld-seed", Clipboard::memory(), |client| {
        let real = sh(&format!(
            "cd '{dir}'; export HOME='{home}' USER='{user}' LOGNAME='{user}' PATH='{path}'; exec agy --no-server --model gemini-helium --effort low"
        ));
        for options in [sh(ECHO), real] {
            let tab = SpawnSessionRequest::from_options("w".into(), options, false);
            client.spawn_session(tab).expect("spawn");
        }
    });
    assert!(
        wait(&mut seed, 1, 25, |now, _| rest(now)),
        "{}",
        screen(&seed, 1)
    );
    seed.serve(Duration::from_secs(2));
    seed.call(
        "msg.send",
        json!({"to": "1", "from_label": "tester", "message": "Use no tools. Reply with only: seeded"}),
    );
    assert!(
        wait(&mut seed, 1, 40, |now, text| rest(now)
            && text.contains("seeded")),
        "{}",
        screen(&seed, 1)
    );
    let seed_pid = seed
        .direct
        .program_status(1)
        .expect("seed status")
        .pid
        .expect("seed agy pid");
    let conv_id = owned_lock_id(&home, seed_pid);
    seed.direct.write_user(1, b"/exit\r").expect("exit agy");
    seed.serve(Duration::from_secs(2));
    drop(seed);

    // Step 2: start a fresh window with that conversation saved as a "Not started" tab.
    let scratch = ScratchDir::new("held-agy-real");
    let test_home = scratch.0.join("test-home");
    link_agy_home(&test_home, &home);
    let _home = HomeGuard::set(&test_home);
    let saved_file = scratch.0.join("workspaces.json");
    write_saved_agy_tab(&saved_file, &dir, &conv_id);

    let (h, d, p, u) = (home.clone(), dir.clone(), path.clone(), user.clone());
    let mut app = App::launching(
        "ragyheld",
        Clipboard::memory(),
        Some(saved_file),
        move || {
            Ok(rusterm::Launch {
                options: sh(&format!(
                    "printf 'ready\\n'; cd '{d}'; export HOME='{h}' USER='{u}' LOGNAME='{u}' PATH='{p}'; exec /bin/sh -i"
                )),
                fallback: false,
            })
        },
        |_| {},
    );
    app.serve(Duration::from_secs(1));

    // Step 3: send a message to the "Not started" agy tab and verify delivery.
    let sent = app.call(
        "msg.send",
        json!({
            "to": "target-agy",
            "from_label": "tester",
            "message": "Use no tools. Reply with only this word in lower case: APRICOT"
        }),
    );
    let delivery = &sent["deliveries"][0];
    assert_eq!(delivery["status"], "starting", "{sent}");
    let msg_id = delivery["id"].as_u64().expect("message id");

    let end = Instant::now() + Duration::from_secs(60);
    let mut final_status = String::new();
    while Instant::now() < end {
        app.serve(Duration::from_millis(200));
        let hist = app.call("msg.history", json!({"limit": 10}));
        if let Some(rec) = hist["messages"]
            .as_array()
            .and_then(|arr| arr.iter().find(|r| r["id"].as_u64() == Some(msg_id)))
        {
            let status = rec["status"].as_str().unwrap_or("");
            if status != "starting" {
                final_status = rec.to_string();
                assert_eq!(status, "delivered", "{rec}");
                break;
            }
        }
    }
    assert!(!final_status.is_empty(), "message stayed in starting");
    let target_sid = app.call("tab.status", json!({"target": "target-agy"}))["session_id"]
        .as_u64()
        .expect("target session id");
    assert!(
        wait(&mut app, target_sid, 40, |now, text| rest(now)
            && text.contains("apricot")),
        "{}",
        screen(&app, target_sid)
    );
    drop(app);
    drop(scratch);
}
