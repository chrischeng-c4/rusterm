//! `rusterm inside`: whether the caller runs in a Rusterm tab.

#[path = "support/home.rs"]
mod home;

use std::process::Command;

use home::Alone;
use serde_json::{json, Value};

/// The exit code and the output, with only `vars` of a tab set.
fn run(args: &[&str], vars: &[(&str, &str)]) -> (Option<i32>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .arg("inside")
        .args(args)
        .alone()
        .env("PATH", "/usr/bin:/bin")
        .envs(vars.iter().copied())
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .output()
        .expect("runs");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    (out.status.code(), text)
}

/// Nothing listens at the socket: the command does not ask the app.
const TAB: [(&str, &str); 2] = [
    ("RUSTERM_SESSION_ID", "7"),
    ("RUSTERM_SOCKET", "/nonexistent/socket"),
];

fn value(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{text:?}: {e}"))
}

#[test]
fn in_a_tab_it_names_the_tab() {
    let (code, text) = run(&[], &TAB);
    assert_eq!(code, Some(0));
    assert!(text.contains("#7"), "{text}");
    let (code, text) = run(&["--json"], &TAB);
    assert_eq!(code, Some(0));
    assert_eq!(value(&text), json!({"inside": true, "session_id": 7}));
}

#[test]
fn elsewhere_it_ends_with_one() {
    for vars in [
        &[][..],
        &TAB[..1],
        &TAB[1..],
        &[("RUSTERM_SESSION_ID", "x"), TAB[1]],
        &[TAB[0], ("RUSTERM_SOCKET", "")],
    ] {
        let (code, text) = run(&[], vars);
        assert_eq!(code, Some(1), "{vars:?}: {text}");
        assert!(text.contains("not in"), "{vars:?}: {text}");
        let (code, text) = run(&["--json"], vars);
        assert_eq!(code, Some(1), "{vars:?}");
        assert_eq!(value(&text), json!({"inside": false}), "{vars:?}");
    }
}

#[test]
fn another_argument_is_an_error_and_the_help_names_it() {
    let (code, _) = run(&["now"], &TAB);
    assert_eq!(code, Some(2));
    let out = Command::new(env!("CARGO_BIN_EXE_rusterm"))
        .arg("--help")
        .alone()
        .output()
        .expect("runs");
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("rusterm inside"), "{help}");
}
