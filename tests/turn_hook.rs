//! End-to-end test for `plugin/hooks/turn` invoking the real `rusterm turn-hook`
//! binary (#567). Uses an isolated test home (`docs/test-homes.md`).

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use home::Alone;

fn run_hook(script: &Path, event: &str, agent: &str, input: &[u8], env: &[(&str, &str)]) -> String {
    let mut child = Command::new("/bin/sh")
        .arg(script)
        .arg(event)
        .arg(agent)
        .alone()
        .env("PATH", "/usr/bin:/bin")
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn turn hook");
    let _ = child.stdin.take().unwrap().write_all(input);
    let out = child.wait_with_output().expect("wait turn hook");
    assert!(out.status.success(), "hook must always exit 0: {out:?}");
    String::from_utf8(out.stdout).expect("utf8 stdout")
}

#[test]
fn real_turn_hook_script_and_binary_record_start_and_over() {
    let root = std::env::temp_dir().join(format!("rt-turn-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let data = root.join("data");
    let claude_hooks = data.join("claude-plugin/hooks");
    let agy_dir = data.join("agent-start");
    let turn_dir = data.join("turn-over");
    fs::create_dir_all(&claude_hooks).unwrap();
    fs::create_dir_all(&agy_dir).unwrap();
    fs::create_dir_all(&turn_dir).unwrap();
    fs::set_permissions(&turn_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let src_script = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin/hooks/turn");
    let claude_script = claude_hooks.join("turn");
    let agy_script = agy_dir.join("turn");
    fs::copy(&src_script, &claude_script).unwrap();
    fs::copy(&src_script, &agy_script).unwrap();

    let bin = env!("CARGO_BIN_EXE_rusterm");
    let env = [
        ("RUSTERM_SESSION_ID", "77"),
        ("RUSTERM_SOCKET", "/tmp/fake.sock"),
        ("RUSTERM_ASK_HOOK", bin),
    ];

    // Claude start -> silent, creates 0600 .start file.
    assert_eq!(
        run_hook(&claude_script, "start", "claude", b"ignored", &env),
        ""
    );
    let starts: Vec<_> = fs::read_dir(&turn_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("77-") && n.ends_with(".start"))
        .collect();
    assert_eq!(starts.len(), 1, "expected 1 start file, got {starts:?}");
    let mode = fs::metadata(turn_dir.join(&starts[0]))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    // Claude stop with shell -> silent, creates 0600 .over file newer than .start.
    assert_eq!(
        run_hook(
            &claude_script,
            "stop",
            "claude",
            br#"{"background_tasks":[{"type":"shell","status":"running"}]}"#,
            &env,
        ),
        ""
    );
    let overs: Vec<_> = fs::read_dir(&turn_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("77-") && n.ends_with(".over"))
        .collect();
    assert_eq!(overs.len(), 1, "expected 1 over file, got {overs:?}");
    let over_json: serde_json::Value =
        serde_json::from_slice(&fs::read(turn_dir.join(&overs[0])).unwrap()).unwrap();
    let start_json: serde_json::Value =
        serde_json::from_slice(&fs::read(turn_dir.join(&starts[0])).unwrap()).unwrap();
    assert!(over_json["t"].as_u64().unwrap() > start_json["t"].as_u64().unwrap());
    assert_eq!(over_json["agent"], "claude");
    assert_eq!(over_json["kinds"], serde_json::json!(["shell"]));

    // agy stop with equal ids and fullyIdle=false -> prints {}, writes .over.
    assert_eq!(
        run_hook(
            &agy_script,
            "stop",
            "agy",
            br#"{"conversationId":"m","rootConversationId":"m","fullyIdle":false}"#,
            &env,
        )
        .trim(),
        "{}"
    );
    let over_json: serde_json::Value =
        serde_json::from_slice(&fs::read(turn_dir.join(&overs[0])).unwrap()).unwrap();
    assert_eq!(over_json["agent"], "agy");

    let _ = fs::remove_dir_all(&root);
}
