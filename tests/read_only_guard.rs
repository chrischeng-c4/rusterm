//! Rule 12 control-socket method table and Rules 6–8 persistence/settings tests (#515).

#[path = "support/home.rs"]
mod home;

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use rusterm::roles::{
    check_read_only_caller_method, shell_quote_single, write_claude_read_only_settings_file,
    ReadOnlyAccess, CONTROL_METHODS_READ_ONLY_TABLE,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[test]
fn every_control_socket_method_in_lib_rs_is_in_read_only_table() {
    let table_names: BTreeSet<&str> = CONTROL_METHODS_READ_ONLY_TABLE
        .iter()
        .map(|(name, _)| *name)
        .collect();
    assert_eq!(
        table_names.len(),
        CONTROL_METHODS_READ_ONLY_TABLE.len(),
        "duplicate method in CONTROL_METHODS_READ_ONLY_TABLE"
    );

    let src = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs"))
        .expect("read src/lib.rs");
    let mut found = BTreeSet::new();
    for fn_header in ["fn dispatch_control(", "fn answer_control("] {
        let start = src
            .find(fn_header)
            .unwrap_or_else(|| panic!("missing {fn_header}"));
        let slice = &src[start..];
        let end = slice.find("\n}\n").expect("end of fn");
        let body = &slice[..end];
        for line in body.lines() {
            let trimmed = line.trim();
            if !trimmed.contains("=>") {
                continue;
            }
            let lhs = trimmed.split("=>").next().unwrap_or("");
            let mut rest = lhs;
            while let Some(q1) = rest.find('"') {
                let after = &rest[q1 + 1..];
                let Some(q2) = after.find('"') else { break };
                let token = &after[..q2];
                if token.contains('.')
                    && !token.contains(' ')
                    && token
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c == '.' || c == '_')
                {
                    found.insert(token);
                }
                rest = &after[q2 + 1..];
            }
        }
    }
    // Top-level methods handled directly in `handle_control_request`.
    for direct in ["app.restart", "tty.run", "ask.user", "ask.left", "ask.sent"] {
        found.insert(direct);
    }

    let missing: Vec<&str> = found.difference(&table_names).copied().collect();
    assert!(
        missing.is_empty(),
        "control-socket methods missing from CONTROL_METHODS_READ_ONLY_TABLE: {missing:?}"
    );
}

#[test]
fn read_only_caller_method_allows_reads_messages_questions_and_refuses_mutations() {
    let empty = json!({});
    for allowed in [
        "profile.current",
        "profile.list",
        "profile.roles",
        "config.auto_nudge",
        "workspace.list",
        "workspace.discover",
        "tab.list",
        "tab.closed",
        "tab.status",
        "tab.read",
        "tab.wait",
        "msg.send",
        "msg.history",
        "msg.queue",
        "msg.next",
        "msg.withdraw",
        "ask.user",
        "ask.left",
        "ask.sent",
    ] {
        assert!(
            check_read_only_caller_method(allowed, &empty).is_ok(),
            "{allowed} should be allowed"
        );
    }

    // Conditional methods refuse mutations.
    assert!(check_read_only_caller_method("profile.roles", &json!({"action": "set"})).is_err());
    assert!(check_read_only_caller_method("profile.roles", &json!({"action": "reset"})).is_err());
    assert!(check_read_only_caller_method("config.auto_nudge", &json!({"enabled": true})).is_err());
    assert!(
        check_read_only_caller_method("config.auto_nudge", &json!({"enabled": false})).is_err()
    );

    for refused in [
        "tab.open",
        "tab.send",
        "tab.close",
        "tab.reopen",
        "tab.focus",
        "tab.pin",
        "tab.rename",
        "tab.move",
        "tab.sort",
        "tab.auto_nudge",
        "workspace.create",
        "workspace.update",
        "workspace.select",
        "workspace.pin",
        "workspace.move",
        "workspace.sort",
        "profile.select",
        "tty.run",
        "app.restart",
        "future.unknown_method",
    ] {
        let err = check_read_only_caller_method(refused, &empty).unwrap_err();
        assert!(err.contains("read-only") && err.contains(refused), "{err}");
    }

    // Table invariants: every refused entry fails, every unconditional entry passes.
    for (name, acc) in CONTROL_METHODS_READ_ONLY_TABLE {
        match acc {
            ReadOnlyAccess::Allowed => assert!(check_read_only_caller_method(name, &empty).is_ok()),
            ReadOnlyAccess::Refused => {
                assert!(check_read_only_caller_method(name, &empty).is_err())
            }
            ReadOnlyAccess::AllowedIfReadOnly => {
                assert!(check_read_only_caller_method(name, &empty).is_ok());
            }
        }
    }
}

#[test]
fn claude_read_only_settings_file_is_private_and_shell_quoted() {
    let dir = PathBuf::from(format!("/tmp/rt-ro-settings-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let wt = dir.join("wt with 'quote'");
    let sock = dir.join("ctl.sock");
    let path = write_claude_read_only_settings_file(&dir, &wt, &sock).expect("write settings");
    assert!(path.starts_with(dir.join("read-only")));
    let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "settings file must be private");
    let parsed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(parsed["sandbox"]["enabled"], true);
    assert_eq!(parsed["sandbox"]["filesystem"]["denyWrite"], json!([wt]));
    assert_eq!(
        parsed["sandbox"]["excludedCommands"],
        json!(["gh pr view *", "gh pr diff *", "gh pr checks *"])
    );
    assert_eq!(shell_quote_single("/tmp/a'b c"), "'/tmp/a'\\''b c'");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn old_saved_tab_shape_ignores_read_only_field() {
    #[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
    struct OldSavedTab {
        #[serde(default)]
        pinned: bool,
    }
    let with_ro = json!({"pinned": true, "read_only": true, "read_only_sessions": ["abc"]});
    let old: OldSavedTab = serde_json::from_value(with_ro).expect("old shape loads");
    assert!(old.pinned);
}

#[test]
fn live_window_refuses_mutating_calls_from_read_only_tab_and_keeps_guard_after_restart() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use rusterm::terminal::SpawnOptions;
    use rusterm::Launch;
    use surface_platform::Clipboard;
    use weave_desktop::testing::Harness;

    let dir = PathBuf::from(format!("/tmp/rt-ro-win-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let store_file = dir.join("workspaces.json");
    let socket = dir.join("ctl.sock");

    let start_win = |store_file: PathBuf, socket: PathBuf| {
        let sock_for_app = socket.clone();
        Harness::open(900., 600., move |wake| {
            rusterm::live_app_with_control(
                move || wake.wake(),
                || {
                    let mut opts = SpawnOptions::new("/bin/sh", "/tmp");
                    opts.args = vec!["-c".into(), "exec /bin/cat".into()];
                    Ok(Launch {
                        options: opts,
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                Some(store_file.clone()),
                sock_for_app,
            )
        })
    };

    let rpc = |harness: &mut Harness, socket: &PathBuf, method: &str, params: Value| -> Value {
        let sock = socket.clone();
        let req = json!({"id": 1, "method": method, "params": params});
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut stream = UnixStream::connect(&sock).expect("connect ctl");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            writeln!(stream, "{req}").unwrap();
            let mut line = String::new();
            BufReader::new(stream).read_line(&mut line).unwrap();
            let _ = tx.send(serde_json::from_str::<Value>(&line).expect("valid reply"));
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(val) = rx.try_recv() {
                return val;
            }
            assert!(Instant::now() < deadline, "rpc {method} timed out");
            harness.take_wake(Duration::from_millis(10));
            harness.draw();
        }
    };

    let mut harness = start_win(store_file.clone(), socket.clone());
    harness.draw();

    // Open a read-only tab via tab.open.
    let opened = rpc(
        &mut harness,
        &socket,
        "tab.open",
        json!({"cwd": &dir, "read_only": true, "session_name": "ro-rev"}),
    );
    assert!(opened["error"].is_null(), "{opened}");
    let ro_sid = opened["result"]["session_id"].as_u64().unwrap();
    let profile_id = rpc(&mut harness, &socket, "profile.current", json!({}))["result"]
        ["profile_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let caller = json!({"session_id": ro_sid, "profile_id": profile_id});

    // Allowed calls succeed, and workspace.list reports caller_read_only from one read.
    let list_ok = rpc(
        &mut harness,
        &socket,
        "tab.list",
        json!({"_caller": caller}),
    );
    assert!(list_ok["error"].is_null(), "{list_ok}");
    let ws_ro = rpc(
        &mut harness,
        &socket,
        "workspace.list",
        json!({"_caller": caller}),
    );
    assert!(ws_ro["error"].is_null(), "{ws_ro}");
    assert_eq!(ws_ro["result"]["caller_read_only"], json!(true), "{ws_ro}");
    let ws_plain = rpc(&mut harness, &socket, "workspace.list", json!({}));
    assert!(ws_plain["error"].is_null(), "{ws_plain}");
    assert!(
        ws_plain["result"].get("caller_read_only").is_none(),
        "caller_read_only must be omitted when caller is not read-only: {ws_plain}"
    );
    let hist_ok = rpc(
        &mut harness,
        &socket,
        "msg.history",
        json!({"_caller": caller}),
    );
    assert!(hist_ok["error"].is_null(), "{hist_ok}");

    // Refused calls fail and change nothing.
    let tabs_before = list_ok["result"]["tabs"].clone();
    for (method, mut params) in [
        ("tab.open", json!({"cwd": &dir})),
        (
            "tab.rename",
            json!({"session_id": ro_sid, "session_name": "hijacked"}),
        ),
        (
            "tab.send",
            json!({"session_id": ro_sid, "text": "echo bad"}),
        ),
        ("workspace.create", json!({"folder": &dir, "name": "evil"})),
    ] {
        params["_caller"] = caller.clone();
        let resp = rpc(&mut harness, &socket, method, params);
        assert!(
            resp["error"]
                .as_str()
                .is_some_and(|e| e.contains("read-only")),
            "{method} must be refused for read-only tab: {resp}"
        );
    }
    let tabs_after = rpc(&mut harness, &socket, "tab.list", json!({}))["result"]["tabs"].clone();
    assert_eq!(tabs_before, tabs_after, "refused calls must change nothing");

    // Shut down and restart from the saved file; guard must persist.
    drop(harness);
    std::thread::sleep(Duration::from_millis(100));
    let _ = fs::remove_file(&socket);
    let mut harness2 = start_win(store_file.clone(), socket.clone());
    harness2.draw();
    let list2 = rpc(&mut harness2, &socket, "tab.list", json!({}));
    let restored_sid = list2["result"]["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["session_name"] == "ro-rev")
        .expect("ro-rev restored")["session_id"]
        .as_u64()
        .unwrap();
    let profile2 = rpc(&mut harness2, &socket, "profile.current", json!({}))["result"]
        ["profile_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let caller2 = json!({"session_id": restored_sid, "profile_id": profile2});
    let refused2 = rpc(
        &mut harness2,
        &socket,
        "tab.rename",
        json!({"session_id": restored_sid, "session_name": "after-restart", "_caller": caller2}),
    );
    assert!(
        refused2["error"]
            .as_str()
            .is_some_and(|e| e.contains("read-only")),
        "guard must persist after restart: {refused2}"
    );
    let _ = fs::remove_dir_all(&dir);
}
