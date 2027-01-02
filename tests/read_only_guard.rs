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
    let with_ro = json!({"pinned": true, "read_only": true});
    let old: OldSavedTab = serde_json::from_value(with_ro).expect("old shape loads");
    assert!(old.pinned);
}
