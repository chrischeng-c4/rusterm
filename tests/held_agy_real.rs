//! The real agy, by hand only (#532): REAL_HOME, REAL_USER, REAL_PATH, REAL_DIR (a trusted
//! folder), `--ignored --test-threads=1`.
//!
//! 1. Opens a real `agy`, creates a conversation, and reads its conversation id from
//!    `<REAL_HOME>/.gemini/antigravity-cli/presence/*.lock`.
//! 2. Starts a fresh window whose saved tab holds that `agy` conversation as "Not started".
//! 3. Sends a message with `msg.send` to that unstarted tab, verifies `"starting"`, waits for
//!    `msg.history` to settle as `"delivered"`, and confirms `agy` answered with the requested word.
mod support;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusterm::daemon::SpawnSessionRequest;
use serde_json::json;
use support::sh;
use support::slow_app::{App, ECHO};
use surface_platform::Clipboard;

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

fn lock_ids(home: &str) -> HashSet<String> {
    let dir = Path::new(home).join(".gemini/antigravity-cli/presence");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return HashSet::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.strip_suffix(".lock").map(str::to_owned)
        })
        .collect()
}

fn write_saved_agy_tab(path: &Path, dir: &str, conv_id: &str) {
    let saved = json!({
        "active": {
            "filter": "",
            "selected": 0,
            "workspaces": [
                {
                    "name": "w",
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
        }
    });
    std::fs::write(path, serde_json::to_vec_pretty(&saved).expect("json")).expect("save");
}

#[test]
#[ignore = "starts the real Antigravity CLI"]
fn message_for_unstarted_agy_tab_is_delivered_after_resume() {
    let var = |name: &str| std::env::var(name).unwrap();
    let (home, dir) = (var("REAL_HOME"), var("REAL_DIR"));
    let (path, user) = (var("REAL_PATH"), var("REAL_USER"));
    let before = lock_ids(&home);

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
    let conv_id = lock_ids(&home)
        .into_iter()
        .find(|id| !before.contains(id))
        .expect("new agy presence lock");
    seed.direct.write_user(1, b"/exit\r").expect("exit agy");
    seed.serve(Duration::from_secs(2));
    drop(seed);

    // Step 2: start a fresh window with that conversation saved as a "Not started" tab.
    let scratch = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("held-agy-real-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).expect("scratch");
    let saved_file = scratch.join("workspaces.json");
    write_saved_agy_tab(&saved_file, &dir, &conv_id);

    let (h, d, p, u) = (home.clone(), dir.clone(), path.clone(), user.clone());
    let mut app = App::launching(
        "ragyheld",
        Clipboard::memory(),
        Some(saved_file),
        move || {
            Ok(rusterm::Launch {
                options: sh(&format!(
                    "cd '{d}'; export HOME='{h}' USER='{u}' LOGNAME='{u}' PATH='{p}'; exec /bin/sh -i"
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
    let _ = std::fs::remove_dir_all(&scratch);
}
