//! Integration tests for `rusterm setup permission` (#546).
//! Every test uses its own temporary home directory (`docs/test-homes.md`).

#[path = "support/home.rs"]
mod home;

use std::ffi::OsString;
use std::fs;
use std::io::Cursor;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use home::Alone;
use rusterm::setup_permission::{
    agy_allow_rules, agy_ask_rules, caller_from_env, claude_allow_rules, claude_ask_rules,
    codex_rules_text, parse, policy_rules, refusal_reason, run, Agent, Caller, Decision, Env, Mode,
    Options, KNOWN_LIMITS,
};
use serde_json::Value;

static NEXT: AtomicU64 = AtomicU64::new(0);

fn fresh_root(label: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let root = home::home().join(format!("setup-perm-{label}-{n}"));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn make_stub_bin(dir: &Path, name: &str) {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
}

fn make_env(root: &Path, agents: &[&str]) -> Env {
    let home = root.join("home");
    let bin = root.join("bin");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&bin).unwrap();
    for agent in agents {
        make_stub_bin(&bin, agent);
    }
    Env {
        codex_home: home.join(".codex"),
        home,
        path: OsString::from(bin),
        caller: Caller {
            terminal: true,
            ..Caller::default()
        },
        channel: "rusterm".to_owned(),
        now_secs: 1_700_000_000,
    }
}

fn run_cmd(options: &Options, env: &Env, answer: &str) -> (i32, String, String) {
    let mut input = Cursor::new(answer.as_bytes());
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run(options, env, &mut input, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

fn claude_path(env: &Env) -> PathBuf {
    env.home.join(".claude/settings.json")
}

fn agy_path(env: &Env) -> PathBuf {
    env.home.join(".gemini/antigravity-cli/settings.json")
}

fn codex_path(env: &Env) -> PathBuf {
    env.codex_home.join("rules/rusterm.rules")
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn strs(arr: &Value) -> Vec<String> {
    arr.as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect()
}

fn apply_opts() -> Options {
    Options {
        agent: None,
        mode: Mode::Apply,
        dry_run: false,
        json: false,
    }
}

#[test]
fn cli_parsing_supports_documented_flags_and_rejects_yes_and_conflicts() {
    let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        parse(&s(&["permission"])).unwrap(),
        Options {
            agent: None,
            mode: Mode::Apply,
            dry_run: false,
            json: false,
        }
    );
    assert_eq!(
        parse(&s(&[
            "permission",
            "--agent",
            "codex",
            "--dry-run",
            "--json"
        ]))
        .unwrap(),
        Options {
            agent: Some(Agent::Codex),
            mode: Mode::Apply,
            dry_run: true,
            json: true,
        }
    );
    assert_eq!(
        parse(&s(&["permission", "--agent=agy", "--check"])).unwrap(),
        Options {
            agent: Some(Agent::Agy),
            mode: Mode::Check,
            dry_run: false,
            json: false,
        }
    );
    assert_eq!(
        parse(&s(&["permission", "--undo"])).unwrap(),
        Options {
            agent: None,
            mode: Mode::Undo,
            dry_run: false,
            json: false,
        }
    );
    assert!(parse(&s(&["permission", "--yes"])).is_err());
    assert!(parse(&s(&["permission", "--check", "--undo"])).is_err());
    assert!(parse(&s(&["permission", "--agent", "unknown"])).is_err());
    assert!(parse(&s(&["other"])).is_err());
}

#[test]
fn cli_has_no_mcp_tool_for_setup_permission() {
    let tools = rusterm::mcp::tool_definitions();
    let names: Vec<_> = tools
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(
        !names
            .iter()
            .any(|n| n.contains("setup") || n.contains("permission")),
        "setup permission must not be exposed as an MCP tool: {names:?}"
    );
}

#[test]
fn empty_home_writes_all_three_files_and_second_run_is_noop() {
    let root = fresh_root("empty");
    let env = make_env(&root, &["claude", "agy", "codex"]);

    let (code, out, err) = run_cmd(&apply_opts(), &env, "y\n");
    assert_eq!(code, 0, "out={out}\nerr={err}");
    for limit in KNOWN_LIMITS {
        assert!(
            out.contains(limit),
            "missing known limit {limit:?} in {out}"
        );
    }

    assert!(claude_path(&env).is_file());
    assert!(agy_path(&env).is_file());
    assert!(codex_path(&env).is_file());

    let claude = read_json(&claude_path(&env));
    assert_eq!(strs(&claude["permissions"]["allow"]), claude_allow_rules());
    assert_eq!(strs(&claude["permissions"]["ask"]), claude_ask_rules());

    let agy = read_json(&agy_path(&env));
    assert_eq!(strs(&agy["permissions"]["allow"]), agy_allow_rules());
    assert_eq!(strs(&agy["permissions"]["ask"]), agy_ask_rules());

    let codex_first = fs::read_to_string(codex_path(&env)).unwrap();
    assert_eq!(codex_first, codex_rules_text());

    let claude_first = fs::read_to_string(claude_path(&env)).unwrap();
    let agy_first = fs::read_to_string(agy_path(&env)).unwrap();

    // Second run changes nothing (even with "n\n", because nothing is prompted).
    let (code2, out2, err2) = run_cmd(&apply_opts(), &env, "n\n");
    assert_eq!(code2, 0, "out={out2}\nerr={err2}");
    assert_eq!(fs::read_to_string(claude_path(&env)).unwrap(), claude_first);
    assert_eq!(fs::read_to_string(agy_path(&env)).unwrap(), agy_first);
    assert_eq!(fs::read_to_string(codex_path(&env)).unwrap(), codex_first);
}

#[test]
fn existing_rules_unknown_fields_and_deny_survive_and_undo_restores_original() {
    let root = fresh_root("preserve-undo");
    let env = make_env(&root, &["claude", "agy", "codex"]);

    fs::create_dir_all(claude_path(&env).parent().unwrap()).unwrap();
    let claude_orig = "{\n  \"model\": \"claude-test\",\n  \"customFlag\": true,\n  \"permissions\": {\n    \"allow\": [\"Bash(npm test *)\"],\n    \"ask\": [\"Bash(rm *)\"],\n    \"deny\": [\"Bash(sudo *)\"]\n  }\n}\n";
    fs::write(claude_path(&env), claude_orig).unwrap();

    fs::create_dir_all(agy_path(&env).parent().unwrap()).unwrap();
    let agy_orig = "{\n  \"agentMode\": \"auto\",\n  \"enableTerminalSandbox\": true,\n  \"permissions\": {\n    \"allow\": [\"command(echo)\"],\n    \"deny\": [\"command(rm -rf)\"]\n  }\n}\n";
    fs::write(agy_path(&env), agy_orig).unwrap();

    fs::create_dir_all(codex_path(&env).parent().unwrap()).unwrap();
    let codex_orig = "# user rule\nprefix_rule(pattern = [\"echo\"], decision = \"allow\")\n";
    fs::write(codex_path(&env), codex_orig).unwrap();

    let (code, out, err) = run_cmd(&apply_opts(), &env, "y\n");
    assert_eq!(code, 0, "out={out}\nerr={err}");

    let claude = read_json(&claude_path(&env));
    assert_eq!(claude["model"], "claude-test");
    assert_eq!(claude["customFlag"], true);
    assert!(strs(&claude["permissions"]["allow"]).contains(&"Bash(npm test *)".to_owned()));
    assert!(strs(&claude["permissions"]["ask"]).contains(&"Bash(rm *)".to_owned()));
    assert_eq!(strs(&claude["permissions"]["deny"]), vec!["Bash(sudo *)"]);

    let agy = read_json(&agy_path(&env));
    assert_eq!(agy["agentMode"], "auto");
    assert_eq!(agy["enableTerminalSandbox"], true);
    assert!(strs(&agy["permissions"]["allow"]).contains(&"command(echo)".to_owned()));
    assert_eq!(strs(&agy["permissions"]["deny"]), vec!["command(rm -rf)"]);

    let codex = fs::read_to_string(codex_path(&env)).unwrap();
    assert!(codex.contains("prefix_rule(pattern = [\"echo\"], decision = \"allow\")"));

    // Undo restores exact original bytes when files were not edited afterward.
    let undo = Options {
        agent: None,
        mode: Mode::Undo,
        dry_run: false,
        json: false,
    };
    let (ucode, uout, uerr) = run_cmd(&undo, &env, "y\n");
    assert_eq!(ucode, 0, "out={uout}\nerr={uerr}");
    assert_eq!(fs::read_to_string(claude_path(&env)).unwrap(), claude_orig);
    assert_eq!(fs::read_to_string(agy_path(&env)).unwrap(), agy_orig);
    assert_eq!(fs::read_to_string(codex_path(&env)).unwrap(), codex_orig);
}

#[test]
fn undo_removes_only_added_rules_when_user_edited_file_after_apply() {
    let root = fresh_root("undo-surgical");
    let env = make_env(&root, &["claude", "agy", "codex"]);

    fs::create_dir_all(claude_path(&env).parent().unwrap()).unwrap();
    fs::write(
        claude_path(&env),
        r#"{"keep":1,"permissions":{"allow":["Bash(preexisting *)"]}}"#,
    )
    .unwrap();

    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);

    // User adds a new rule to Claude settings and to Codex rules after setup.
    let mut claude = read_json(&claude_path(&env));
    claude["permissions"]["allow"]
        .as_array_mut()
        .unwrap()
        .push(Value::String("Bash(added-by-user *)".to_owned()));
    fs::write(
        claude_path(&env),
        serde_json::to_string_pretty(&claude).unwrap(),
    )
    .unwrap();

    let mut codex = fs::read_to_string(codex_path(&env)).unwrap();
    codex.push_str("prefix_rule(pattern = [\"custom\"], decision = \"allow\")\n");
    fs::write(codex_path(&env), codex).unwrap();

    let undo = Options {
        agent: None,
        mode: Mode::Undo,
        dry_run: false,
        json: false,
    };
    let (code, out, err) = run_cmd(&undo, &env, "y\n");
    assert_eq!(code, 0, "out={out}\nerr={err}");

    let claude_after = read_json(&claude_path(&env));
    assert_eq!(claude_after["keep"], 1);
    let allow = strs(&claude_after["permissions"]["allow"]);
    assert!(allow.contains(&"Bash(preexisting *)".to_owned()));
    assert!(allow.contains(&"Bash(added-by-user *)".to_owned()));
    for rule in claude_allow_rules() {
        assert!(
            !allow.contains(&rule),
            "rule {rule} should have been removed"
        );
    }

    // agy did not exist before and was untouched afterward -> removed on undo.
    assert!(!agy_path(&env).exists());

    // Codex retains the user's added rule while removing Rusterm's rules.
    let codex_after = fs::read_to_string(codex_path(&env)).unwrap();
    assert!(codex_after.contains("prefix_rule(pattern = [\"custom\"], decision = \"allow\")"));
    assert!(!codex_after.contains("prefix_rule(pattern = [\"cargo\"], decision = \"allow\")"));
}

#[test]
fn dry_run_and_check_write_nothing_and_check_exits_1_when_missing() {
    let root = fresh_root("dry-check");
    let env = make_env(&root, &["claude", "agy", "codex"]);

    let check = Options {
        agent: None,
        mode: Mode::Check,
        dry_run: false,
        json: false,
    };
    // Works even without a terminal because it is read-only.
    let mut no_tty = env.clone();
    no_tty.caller.terminal = false;
    let (code, out, _err) = run_cmd(&check, &no_tty, "");
    assert_eq!(code, 1, "out={out}");
    assert!(!claude_path(&env).exists());
    assert!(!agy_path(&env).exists());
    assert!(!codex_path(&env).exists());

    let dry = Options {
        agent: None,
        mode: Mode::Apply,
        dry_run: true,
        json: true,
    };
    let (dcode, dout, derr) = run_cmd(&dry, &no_tty, "");
    assert_eq!(dcode, 0, "err={derr}");
    let parsed: Value = serde_json::from_str(&dout).unwrap();
    assert_eq!(
        parsed["known_limits"].as_array().unwrap().len(),
        KNOWN_LIMITS.len()
    );
    assert!(!claude_path(&env).exists());
    assert!(!agy_path(&env).exists());
    assert!(!codex_path(&env).exists());

    // After apply, --check exits 0.
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);
    let (code2, out2, err2) = run_cmd(&check, &no_tty, "");
    assert_eq!(code2, 0, "out={out2}\nerr={err2}");
}

#[test]
fn refuses_without_terminal_or_without_confirmation_and_writes_nothing() {
    let root = fresh_root("no-tty-no-confirm");
    let mut env = make_env(&root, &["claude", "agy", "codex"]);

    // No terminal.
    env.caller.terminal = false;
    let (code, _out, err) = run_cmd(&apply_opts(), &env, "y\n");
    assert_eq!(code, 1);
    assert!(err.contains("terminal"), "err={err}");
    assert!(!claude_path(&env).exists());
    assert!(!agy_path(&env).exists());
    assert!(!codex_path(&env).exists());

    // With terminal, declined confirmation.
    env.caller.terminal = true;
    for answer in ["", "\n", "n\n", "no\n", "maybe\n"] {
        let (code, _out, _err) = run_cmd(&apply_opts(), &env, answer);
        assert_eq!(code, 1, "answer={answer:?}");
        assert!(!claude_path(&env).exists());
        assert!(!agy_path(&env).exists());
        assert!(!codex_path(&env).exists());
    }
}

#[test]
fn refuses_when_called_by_claude_agy_or_codex_and_writes_nothing() {
    let root = fresh_root("refuse-agents");
    let base = make_env(&root, &["claude", "agy", "codex"]);

    // Test every agent via environment marker, parent process name, and tab program.
    let cases: Vec<(&str, Caller)> = vec![
        (
            "claude env CLAUDECODE",
            caller_from_env(
                &[("CLAUDECODE".into(), "1".into())],
                true,
                vec!["zsh".into()],
                None,
            ),
        ),
        (
            "claude env CLAUDE_CODE_SESSION_ID",
            caller_from_env(
                &[("CLAUDE_CODE_SESSION_ID".into(), "s".into())],
                true,
                vec!["zsh".into()],
                None,
            ),
        ),
        (
            "claude parent",
            caller_from_env(&[], true, vec!["zsh".into(), "claude".into()], None),
        ),
        (
            "claude tab_program",
            caller_from_env(&[], true, vec!["zsh".into()], Some("claude".into())),
        ),
        (
            "agy env ANTIGRAVITY_AGENT",
            caller_from_env(
                &[("ANTIGRAVITY_AGENT".into(), "1".into())],
                true,
                vec!["zsh".into()],
                None,
            ),
        ),
        (
            "agy env ANTIGRAVITY_CONVERSATION_ID",
            caller_from_env(
                &[("ANTIGRAVITY_CONVERSATION_ID".into(), "c".into())],
                true,
                vec!["zsh".into()],
                None,
            ),
        ),
        (
            "agy parent",
            caller_from_env(&[], true, vec!["zsh".into(), "agy".into()], None),
        ),
        (
            "agy tab_program",
            caller_from_env(&[], true, vec!["zsh".into()], Some("agy".into())),
        ),
        (
            "codex env CODEX_THREAD_ID",
            caller_from_env(
                &[("CODEX_THREAD_ID".into(), "t".into())],
                true,
                vec!["zsh".into()],
                None,
            ),
        ),
        (
            "codex env CODEX_SANDBOX",
            caller_from_env(
                &[("CODEX_SANDBOX".into(), "seatbelt".into())],
                true,
                vec!["zsh".into()],
                None,
            ),
        ),
        (
            "codex parent",
            caller_from_env(&[], true, vec!["zsh".into(), "codex".into()], None),
        ),
        (
            "codex tab_program",
            caller_from_env(&[], true, vec!["zsh".into()], Some("codex".into())),
        ),
    ];

    for (label, caller) in cases {
        assert!(
            refusal_reason(&caller).is_some(),
            "case {label} must refuse"
        );
        let mut env = base.clone();
        env.caller = caller;
        for mode in [Mode::Apply, Mode::Undo] {
            let opts = Options {
                agent: None,
                mode,
                dry_run: false,
                json: false,
            };
            let (code, _out, err) = run_cmd(&opts, &env, "y\n");
            assert_eq!(code, 1, "case {label} mode {mode:?} must fail");
            assert!(!err.is_empty(), "case {label} must explain refusal");
            assert!(!claude_path(&env).exists(), "case {label}");
            assert!(!agy_path(&env).exists(), "case {label}");
            assert!(!codex_path(&env).exists(), "case {label}");
        }
    }

    // Real binary subprocess check: even with piped stdin/stdout and agent env vars.
    let bin = env!("CARGO_BIN_EXE_rusterm");
    for (k, v) in [
        ("CLAUDECODE", "1"),
        ("ANTIGRAVITY_AGENT", "1"),
        ("CODEX_THREAD_ID", "1"),
    ] {
        let out = Command::new(bin)
            .alone()
            .args(["setup", "permission"])
            .env("HOME", &base.home)
            .env("PATH", &base.path)
            .env(k, v)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{k} must refuse");
        assert!(!claude_path(&base).exists());
        assert!(!agy_path(&base).exists());
        assert!(!codex_path(&base).exists());
    }
}

#[test]
fn broken_symlink_and_readonly_files_are_untouched_while_other_agents_succeed() {
    let root = fresh_root("bad-files");
    let env = make_env(&root, &["claude", "agy", "codex"]);

    // Claude: broken JSON.
    fs::create_dir_all(claude_path(&env).parent().unwrap()).unwrap();
    fs::write(claude_path(&env), "{not json").unwrap();

    // agy: symlink to another file.
    let outside = root.join("outside.json");
    fs::write(&outside, "{}\n").unwrap();
    fs::create_dir_all(agy_path(&env).parent().unwrap()).unwrap();
    symlink(&outside, agy_path(&env)).unwrap();

    // Codex should still succeed!
    let (code, _out, err) = run_cmd(&apply_opts(), &env, "y\n");
    assert_eq!(code, 1, "partial failure should exit 1; err={err}");
    assert_eq!(fs::read_to_string(claude_path(&env)).unwrap(), "{not json");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "{}\n");
    assert!(fs::symlink_metadata(agy_path(&env))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(codex_path(&env).is_file());

    // Now test read-only Codex file while Claude succeeds.
    let root2 = fresh_root("readonly");
    let env2 = make_env(&root2, &["claude", "agy", "codex"]);
    fs::create_dir_all(codex_path(&env2).parent().unwrap()).unwrap();
    fs::write(codex_path(&env2), "# readonly\n").unwrap();
    let mut perms = fs::metadata(codex_path(&env2)).unwrap().permissions();
    perms.set_mode(0o444);
    fs::set_permissions(codex_path(&env2), perms).unwrap();

    let (code2, _out2, err2) = run_cmd(&apply_opts(), &env2, "y\n");
    assert_eq!(code2, 1, "readonly failure should exit 1; err={err2}");
    assert_eq!(
        fs::read_to_string(codex_path(&env2)).unwrap(),
        "# readonly\n"
    );
    assert!(claude_path(&env2).is_file());
    assert!(agy_path(&env2).is_file());
}

#[test]
fn uninstalled_agent_is_named_and_skipped() {
    let root = fresh_root("uninstalled");
    let env = make_env(&root, &["claude"]);

    let (code, out, err) = run_cmd(&apply_opts(), &env, "y\n");
    assert_eq!(code, 0, "out={out}\nerr={err}");
    assert!(out.contains("agy") && out.contains("skip"), "out={out}");
    assert!(out.contains("codex") && out.contains("skip"), "out={out}");
    assert!(claude_path(&env).is_file());
    assert!(!agy_path(&env).exists());
    assert!(!codex_path(&env).exists());
}

#[test]
fn policy_has_all_required_allow_and_ask_entries_and_codex_execpolicy_agrees() {
    let rules = policy_rules();
    let has = |tokens: &[&str], decision: Decision| {
        rules
            .iter()
            .any(|r| r.tokens == tokens && r.decision == decision)
    };
    for allow in [
        &["rusterm"][..],
        &["cargo"],
        &["git"],
        &["gh", "pr"],
        &["gh", "issue"],
        &["gh", "run"],
        &["gh", "search"],
        &["gh", "release", "list"],
        &["gh", "release", "view"],
        &["./scripts/ci-docs.sh"],
    ] {
        assert!(has(allow, Decision::Allow), "missing allow rule {allow:?}");
    }
    for ask in [
        &["git", "tag"][..],
        &["git", "push", "--tags"],
        &["git", "push", "--force"],
        &["git", "push", "--force-with-lease"],
        &["git", "push", "-f"],
        &["git", "push", "--delete"],
        &["git", "push", "-d"],
        &["gh", "release", "create"],
        &["gh", "release", "edit"],
        &["gh", "release", "delete"],
        &["gh", "workflow", "run"],
        &["cargo", "publish"],
        &["rusterm", "update"],
        &["./scripts/bundle-app.sh"],
        &["gh", "pr", "merge"],
        &["gh", "issue", "close"],
        &["gh", "issue", "delete"],
    ] {
        assert!(has(ask, Decision::Ask), "missing ask rule {ask:?}");
    }

    // Check against real codex execpolicy if installed on PATH.
    let codex_bin = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join("codex"))
            .find(|p| p.is_file())
    });
    let Some(codex_bin) = codex_bin else {
        return;
    };

    let root = fresh_root("codex-execpolicy");
    let rules_file = root.join("rusterm.rules");
    fs::write(&rules_file, codex_rules_text()).unwrap();
    let codex_home = root.join("codex");
    fs::create_dir_all(&codex_home).unwrap();

    for rule in rules {
        let expected = match rule.decision {
            Decision::Allow => "allow",
            Decision::Ask => "prompt",
        };
        let out = Command::new(&codex_bin)
            .alone()
            .env("CODEX_HOME", &codex_home)
            .args(["execpolicy", "check", "--rules"])
            .arg(&rules_file)
            .arg("--")
            .args(rule.tokens)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "execpolicy failed for {:?}",
            rule.tokens
        );
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            parsed["decision"].as_str(),
            Some(expected),
            "rule {:?}: got {}",
            rule.tokens,
            parsed
        );
    }

    // Verify known prefix-matching behavior and ask-beats-allow precedence.
    for (cmd, expected) in [
        (&["cargo", "test"][..], "allow"),
        (&["cargo", "publish"][..], "prompt"),
        (&["git", "push", "origin", "main"][..], "allow"),
        (&["git", "push", "--force", "origin", "main"][..], "prompt"),
        (&["git", "push", "origin", "main", "--force"][..], "allow"),
        (&["gh", "pr", "view", "1"][..], "allow"),
        (&["gh", "pr", "merge", "1"][..], "prompt"),
        (&["rusterm", "tab", "list"][..], "allow"),
        (&["rusterm", "update"][..], "prompt"),
    ] {
        let out = Command::new(&codex_bin)
            .alone()
            .env("CODEX_HOME", &codex_home)
            .args(["execpolicy", "check", "--rules"])
            .arg(&rules_file)
            .arg("--")
            .args(cmd)
            .output()
            .unwrap();
        assert!(out.status.success(), "execpolicy failed for {cmd:?}");
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            parsed["decision"].as_str(),
            Some(expected),
            "{cmd:?}: {parsed}"
        );
    }
}

#[test]
fn real_claude_and_agy_accept_generated_settings_in_temp_home() {
    let find_bin = |name: &str| {
        std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join(name))
                .find(|p| p.is_file())
        })
    };
    let root = fresh_root("real-schema");
    let env = make_env(&root, &["claude", "agy", "codex"]);
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);

    if let Some(claude_bin) = find_bin("claude") {
        let out = Command::new(claude_bin)
            .alone()
            .env("HOME", &env.home)
            .env("CLAUDE_CONFIG_DIR", env.home.join(".claude"))
            .args(["--settings"])
            .arg(claude_path(&env))
            .args(["-p", "hi"])
            .output()
            .unwrap();
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !combined.contains("settings entries were skipped"),
            "claude rejected settings: {combined}"
        );
        assert!(
            !combined.contains("Invalid settings"),
            "claude rejected settings: {combined}"
        );
    }

    if let Some(agy_bin) = find_bin("agy") {
        let out = Command::new(agy_bin)
            .alone()
            .env("HOME", &env.home)
            .args(["--settings"])
            .arg(agy_path(&env))
            .args(["-p", "hi", "--print-timeout", "2s"])
            .output()
            .unwrap();
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !combined.contains("invalid value for setting"),
            "agy rejected settings: {combined}"
        );
        assert!(
            !combined.contains("reading --settings"),
            "agy could not read settings: {combined}"
        );
    }
}
