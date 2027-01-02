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
        verbose: false,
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
            verbose: false,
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
            verbose: false,
        }
    );
    assert_eq!(
        parse(&s(&["permission", "--agent=agy", "--check"])).unwrap(),
        Options {
            agent: Some(Agent::Agy),
            mode: Mode::Check,
            dry_run: false,
            json: false,
            verbose: false,
        }
    );
    assert_eq!(
        parse(&s(&["permission", "--undo"])).unwrap(),
        Options {
            agent: None,
            mode: Mode::Undo,
            dry_run: false,
            json: false,
            verbose: false,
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

    // Undo removes only what Rusterm added, keeps backups on disk, and prints where.
    let manifest_path = env.home.join(".rusterm/setup-permission.json");
    let manifest = read_json(&manifest_path);
    let claude_bak = PathBuf::from(
        manifest["entries"]["claude"]["backup_path"]
            .as_str()
            .unwrap(),
    );
    let agy_bak = PathBuf::from(manifest["entries"]["agy"]["backup_path"].as_str().unwrap());
    let codex_bak = PathBuf::from(
        manifest["entries"]["codex"]["backup_path"]
            .as_str()
            .unwrap(),
    );

    let undo = Options {
        agent: None,
        mode: Mode::Undo,
        dry_run: false,
        json: false,
        verbose: false,
    };
    let (ucode, uout, uerr) = run_cmd(&undo, &env, "y\n");
    assert_eq!(ucode, 0, "out={uout}\nerr={uerr}");
    // Backups remain on disk and their paths are printed.
    for bak in [&claude_bak, &agy_bak, &codex_bak] {
        assert!(bak.is_file(), "backup {} must stay on disk", bak.display());
        assert!(
            uout.contains(&bak.to_string_lossy().into_owned()),
            "undo output must print backup path {}: {uout}",
            bak.display()
        );
    }
    // Logical contents match the originals (never overwriting from backup).
    let claude_after = read_json(&claude_path(&env));
    assert_eq!(
        claude_after,
        serde_json::from_str::<Value>(claude_orig).unwrap()
    );
    let agy_after = read_json(&agy_path(&env));
    assert_eq!(agy_after, serde_json::from_str::<Value>(agy_orig).unwrap());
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
        verbose: false,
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
        verbose: false,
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
        verbose: false,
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
                verbose: false,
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
    // #578: wholesale rusterm, cargo (in Codex), git, gh pr, and gh issue were
    // narrowed to specific subcommands by what can be lost.
    for allow in [
        &["rusterm", "msg"][..],
        &["rusterm", "tab", "list"],
        &["cargo"],
        &["git", "diff"],
        &["gh", "pr", "view"],
        &["gh", "issue", "view"],
        &["gh", "run", "view"],
        &["gh", "run", "list"],
        &["gh", "run", "watch"],
        &["gh", "search"],
        &["gh", "release", "list"],
        &["gh", "release", "view"],
        &["gh", "repo", "view"],
        &["./scripts/ci-docs.sh"],
    ] {
        assert!(has(allow, Decision::Allow), "missing allow rule {allow:?}");
    }
    // Finding 7: gh run must NOT be allowed wholesale (cancel/delete/rerun).
    assert!(
        !has(&["gh", "run"], Decision::Allow),
        "gh run must be narrowed to view, list, and watch"
    );
    for ask in [
        &["git", "tag"][..],
        &["git", "push", "--tags"],
        &["git", "push", "--mirror"],
        &["git", "push", "--prune"],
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
        &["gh", "pr", "close"],
        &["gh", "issue", "close"],
        &["gh", "issue", "delete"],
        &["git", "reset", "--hard"],
        &["git", "clean"],
        &["git", "branch", "-D"],
        &["git", "branch", "--delete", "--force"],
        &["git", "branch", "--force", "--delete"],
        &["git", "stash", "clear"],
    ] {
        assert!(has(ask, Decision::Ask), "missing ask rule {ask:?}");
    }
    // Owner explicitly left cargo yank and rusterm tab close untouched.
    for left_out in [&["cargo", "yank"][..], &["rusterm", "tab", "close"]] {
        assert!(
            !has(left_out, Decision::Ask),
            "should leave {left_out:?} untouched"
        );
    }
    // Point 5: do not enumerate endless cargo +<toolchain> publish forms.
    for extra in [
        &["cargo", "+stable", "publish"][..],
        &["cargo", "+beta", "publish"],
        &["cargo", "+nightly", "publish"],
    ] {
        assert!(
            !has(extra, Decision::Ask),
            "should not enumerate {extra:?}; document prefix limit instead"
        );
    }
    assert!(
        KNOWN_LIMITS.iter().any(|l| {
            l.contains("refs/tags") && l.contains("force-with-lease=") && l.contains("cargo +")
        }),
        "KNOWN_LIMITS must state agy/Codex prefix limits: {KNOWN_LIMITS:?}"
    );
    // Finding 6: Claude globs for #546-named forms.
    let claude_ask = claude_ask_rules();
    for expected in [
        "Bash(git push * --mirror)",
        "Bash(git push * --prune)",
        "Bash(git push * refs/tags/*)",
        "Bash(git push * tag *)",
        "Bash(git push --force-with-lease=*)",
        "Bash(git push * --force-with-lease=*)",
        "Bash(cargo +* publish)",
        "Bash(cargo +* publish *)",
        "Bash(git reset * --hard)",
        "Bash(git reset * --hard *)",
        "Bash(git branch * -D)",
        "Bash(git branch * -D *)",
        "Bash(git branch * --delete * --force)",
        "Bash(git branch * --delete * --force *)",
        "Bash(git branch * --force * --delete)",
        "Bash(git branch * --force * --delete *)",
    ] {
        assert!(
            claude_ask.iter().any(|r| r == expected),
            "missing Claude ask rule {expected}"
        );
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

    // #578: Codex rules cover only safe rusterm and read-only gh commands
    // (no cargo/git/scripts allow rules in Codex). Check only Codex-applicable rules.
    for rule in rules.iter().filter(|r| r.agents.contains(&Agent::Codex)) {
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
    // #578: cargo test, cargo +stable publish, git push origin main, and trailing --force
    // now return None (no rule) in Codex because Codex allows no cargo or git rules.
    for (cmd, expected) in [
        (&["cargo", "test"][..], None),
        (&["cargo", "publish"][..], Some("prompt")),
        (&["git", "push", "origin", "main"][..], None),
        (&["git", "push", "--mirror", "origin"][..], Some("prompt")),
        (&["git", "push", "--prune", "origin"][..], Some("prompt")),
        (
            &["git", "push", "--force", "origin", "main"][..],
            Some("prompt"),
        ),
        (&["git", "push", "origin", "main", "--force"][..], None),
        (&["cargo", "+stable", "publish"][..], None),
        (&["gh", "run", "view", "1"][..], Some("allow")),
        (&["gh", "run", "list"][..], Some("allow")),
        (&["gh", "run", "watch", "1"][..], Some("allow")),
        // Narrowed gh run must not match cancel (no rule => default policy, not allow).
        (&["gh", "run", "cancel", "1"][..], None),
        (&["gh", "pr", "view", "1"][..], Some("allow")),
        (&["gh", "pr", "merge", "1"][..], Some("prompt")),
        (&["gh", "pr", "close", "1"][..], Some("prompt")),
        (&["git", "reset", "--hard", "HEAD~1"][..], Some("prompt")),
        (&["git", "clean", "-fd"][..], Some("prompt")),
        (&["git", "clean", "-n"][..], Some("prompt")),
        (&["git", "branch", "-D", "topic"][..], Some("prompt")),
        (
            &["git", "branch", "--delete", "--force", "topic"][..],
            Some("prompt"),
        ),
        (
            &["git", "branch", "--force", "--delete", "topic"][..],
            Some("prompt"),
        ),
        (&["git", "stash", "clear"][..], Some("prompt")),
        (&["rusterm", "tab", "list"][..], Some("allow")),
        (&["rusterm", "update"][..], Some("prompt")),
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
        assert_eq!(parsed["decision"].as_str(), expected, "{cmd:?}: {parsed}");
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
        let out = Command::new(&claude_bin)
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
            combined.contains("Not logged in"),
            "claude did not reach auth check (may have exited early): {combined}"
        );
        assert!(
            !combined.contains("settings entries were skipped"),
            "claude rejected settings: {combined}"
        );
        assert!(
            !combined.contains("Invalid settings"),
            "claude rejected settings: {combined}"
        );

        // Negative control: verify Claude actually flags invalid settings.
        let bad = root.join("bad-claude.json");
        fs::write(&bad, r#"{"permissions":{"allow":[123]}}"#).unwrap();
        let bad_out = Command::new(&claude_bin)
            .alone()
            .env("HOME", &env.home)
            .env("CLAUDE_CONFIG_DIR", env.home.join(".claude"))
            .args(["--settings"])
            .arg(&bad)
            .args(["-p", "hi"])
            .output()
            .unwrap();
        let bad_combined = format!(
            "{}{}",
            String::from_utf8_lossy(&bad_out.stdout),
            String::from_utf8_lossy(&bad_out.stderr)
        );
        assert!(
            bad_combined.contains("settings entries were skipped"),
            "claude negative control did not report invalid entry: {bad_combined}"
        );
    }

    if let Some(agy_bin) = find_bin("agy") {
        let out = Command::new(&agy_bin)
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
            combined.contains("authentication required"),
            "agy did not reach auth check (may have exited early): {combined}"
        );
        assert!(
            !combined.contains("invalid value for setting"),
            "agy rejected settings: {combined}"
        );
        assert!(
            !combined.contains("reading --settings"),
            "agy could not read settings: {combined}"
        );

        // Negative control: verify agy actually rejects invalid settings.
        let bad = root.join("bad-agy.json");
        fs::write(&bad, r#"{"permissions":{"allow":[123]}}"#).unwrap();
        let bad_out = Command::new(&agy_bin)
            .alone()
            .env("HOME", &env.home)
            .args(["--settings"])
            .arg(&bad)
            .args(["-p", "hi", "--print-timeout", "2s"])
            .output()
            .unwrap();
        let bad_combined = format!(
            "{}{}",
            String::from_utf8_lossy(&bad_out.stdout),
            String::from_utf8_lossy(&bad_out.stderr)
        );
        assert!(
            bad_combined.contains("invalid value for setting"),
            "agy negative control did not report invalid entry: {bad_combined}"
        );
    }
}

// --- Review findings (#548) ---

/// Helper that modifies a file right when the confirmation prompt is read.
struct MutatingInput<F: FnOnce()> {
    answer: Cursor<Vec<u8>>,
    hook: Option<F>,
}

impl<F: FnOnce()> std::io::Read for MutatingInput<F> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if let Some(hook) = self.hook.take() {
            hook();
        }
        self.answer.read(buf)
    }
}

impl<F: FnOnce()> std::io::BufRead for MutatingInput<F> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if let Some(hook) = self.hook.take() {
            hook();
        }
        self.answer.fill_buf()
    }

    fn consume(&mut self, amt: usize) {
        self.answer.consume(amt);
    }
}

#[test]
fn finding_1_concurrent_change_during_confirm_is_not_overwritten_on_apply_or_undo() {
    let root = fresh_root("f1-concurrent");
    let env = make_env(&root, &["claude", "agy", "codex"]);

    fs::create_dir_all(claude_path(&env).parent().unwrap()).unwrap();
    let initial = r#"{"permissions":{"allow":["Bash(initial *)"]}}"#;
    fs::write(claude_path(&env), initial).unwrap();

    let concurrent = r#"{"permissions":{"allow":["Bash(initial *)","Bash(concurrent *)"]}}"#;
    let target = claude_path(&env);
    let mut input = MutatingInput {
        answer: Cursor::new(b"y\n".to_vec()),
        hook: Some(|| {
            fs::write(&target, concurrent).unwrap();
        }),
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run(&apply_opts(), &env, &mut input, &mut out, &mut err);
    assert_eq!(code, 1, "concurrent modification must fail that agent");
    assert_eq!(
        fs::read_to_string(claude_path(&env)).unwrap(),
        concurrent,
        "concurrent edit must not be overwritten"
    );
    // Other agents still succeeded.
    assert!(agy_path(&env).is_file());
    assert!(codex_path(&env).is_file());

    // Undo must also refuse to delete/overwrite a file changed during confirm.
    let agy_target = agy_path(&env);
    let modified_agy = r#"{"user":"edited-during-undo-prompt"}"#;
    let mut undo_input = MutatingInput {
        answer: Cursor::new(b"y\n".to_vec()),
        hook: Some(|| {
            fs::write(&agy_target, modified_agy).unwrap();
        }),
    };
    let undo_opts = Options {
        agent: Some(Agent::Agy),
        mode: Mode::Undo,
        dry_run: false,
        json: false,
        verbose: false,
    };
    let (mut uout, mut uerr) = (Vec::new(), Vec::new());
    let ucode = run(&undo_opts, &env, &mut undo_input, &mut uout, &mut uerr);
    assert_eq!(ucode, 1, "concurrent edit during undo must fail");
    assert_eq!(
        fs::read_to_string(agy_path(&env)).unwrap(),
        modified_agy,
        "undo must not delete or overwrite a file edited during confirmation"
    );
}

#[test]
fn finding_2_undo_never_restores_backup_and_keeps_it_with_path_printed() {
    let root = fresh_root("f2-never-restore");
    let env = make_env(&root, &["claude"]);

    fs::create_dir_all(claude_path(&env).parent().unwrap()).unwrap();
    let orig = "{\n  \"keep\": true,\n  \"permissions\": {\n    \"allow\": [\"Bash(user-rule *)\"]\n  }\n}\n";
    fs::write(claude_path(&env), orig).unwrap();

    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);

    // Replace backup with completely different content: undo must NEVER restore it!
    let manifest_path = env.home.join(".rusterm/setup-permission.json");
    let manifest: Value = read_json(&manifest_path);
    let backup = PathBuf::from(
        manifest["entries"]["claude"]["backup_path"]
            .as_str()
            .unwrap(),
    );
    fs::write(&backup, "{\"should\":\"never-be-restored\"}").unwrap();

    let undo = Options {
        agent: Some(Agent::Claude),
        mode: Mode::Undo,
        dry_run: false,
        json: false,
        verbose: false,
    };
    let (code, out, err) = run_cmd(&undo, &env, "y\n");
    assert_eq!(code, 0, "out={out}\nerr={err}");
    assert!(backup.is_file(), "backup must stay on disk");
    assert!(
        out.contains(&backup.to_string_lossy().into_owned()),
        "undo must print backup path: {out}"
    );
    let after: Value = read_json(&claude_path(&env));
    assert_eq!(after["keep"], true);
    assert!(after.get("should").is_none());
    assert!(strs(&after["permissions"]["allow"]).contains(&"Bash(user-rule *)".to_owned()));
}

#[test]
fn recheck_mode_change_and_manifest_change_during_confirm_stop_write() {
    let root = fresh_root("recheck-mode-manifest");
    let env = make_env(&root, &["claude", "agy"]);

    // 1. Mode change during confirm (0644 -> 0600) stops apply for that file.
    fs::create_dir_all(claude_path(&env).parent().unwrap()).unwrap();
    fs::write(claude_path(&env), "{}\n").unwrap();
    fs::set_permissions(claude_path(&env), fs::Permissions::from_mode(0o644)).unwrap();

    let claude_target = claude_path(&env);
    let mut mode_input = MutatingInput {
        answer: Cursor::new(b"y\n".to_vec()),
        hook: Some(|| {
            fs::set_permissions(&claude_target, fs::Permissions::from_mode(0o600)).unwrap();
        }),
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run(&apply_opts(), &env, &mut mode_input, &mut out, &mut err);
    assert_eq!(code, 1, "mode change must stop claude apply");
    assert_eq!(
        fs::metadata(claude_path(&env))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "new mode must not be reverted"
    );
    assert_eq!(fs::read_to_string(claude_path(&env)).unwrap(), "{}\n");
    assert!(agy_path(&env).is_file());

    // 2. Manifest modified during undo confirmation must not be overwritten.
    let manifest_path = env.home.join(".rusterm/setup-permission.json");
    let mut manifest = read_json(&manifest_path);
    let mut updated_during_prompt = manifest.clone();
    updated_during_prompt["entries"]["codex"] = serde_json::json!({
        "path": codex_path(&env).to_string_lossy(),
        "existed": false,
        "written_sha256": "abc"
    });
    let mut manifest_input = MutatingInput {
        answer: Cursor::new(b"y\n".to_vec()),
        hook: Some(|| {
            fs::write(
                &manifest_path,
                serde_json::to_string_pretty(&updated_during_prompt).unwrap(),
            )
            .unwrap();
        }),
    };
    let undo_agy = Options {
        agent: Some(Agent::Agy),
        mode: Mode::Undo,
        dry_run: false,
        json: false,
        verbose: false,
    };
    let (mut uout, mut uerr) = (Vec::new(), Vec::new());
    let ucode = run(&undo_agy, &env, &mut manifest_input, &mut uout, &mut uerr);
    assert_eq!(ucode, 1, "manifest change during undo confirm must stop");
    manifest = read_json(&manifest_path);
    assert!(
        manifest["entries"]["codex"].is_object(),
        "concurrently added manifest entry must survive"
    );
}

#[test]
fn recheck_created_file_edited_and_reapplied_is_not_deleted_on_undo() {
    let root = fresh_root("recheck-created-reapply");
    let env = make_env(&root, &["claude"]);

    // First apply creates the file (existed = false).
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);

    // User adds their own field and deletes one Rusterm rule.
    // #578: use Bash(git diff *) instead of removed Bash(git *).
    let mut claude = read_json(&claude_path(&env));
    claude["user_key"] = Value::String("keep-me".to_owned());
    claude["permissions"]["allow"]
        .as_array_mut()
        .unwrap()
        .retain(|v| v.as_str() != Some("Bash(git diff *)"));
    fs::write(
        claude_path(&env),
        serde_json::to_string_pretty(&claude).unwrap(),
    )
    .unwrap();

    // Re-apply adds back Bash(git diff *).
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);

    // Undo must NOT delete the file because user_key remains!
    let undo = Options {
        agent: Some(Agent::Claude),
        mode: Mode::Undo,
        dry_run: false,
        json: false,
        verbose: false,
    };
    assert_eq!(run_cmd(&undo, &env, "y\n").0, 0);
    assert!(
        claude_path(&env).is_file(),
        "file with user_key must survive undo"
    );
    let after = read_json(&claude_path(&env));
    assert_eq!(after["user_key"], "keep-me");
    assert!(after.get("permissions").is_none());
}

#[test]
fn recheck_codex_validation_uses_codex_cli_and_refuses_when_codex_rejects() {
    // 1. Stub codex returning exit 1 leaves existing file alone.
    let root = fresh_root("recheck-codex-stub-fail");
    let env = make_env(&root, &[]);
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let stub = bin.join("codex");
    fs::write(&stub, "#!/bin/sh\necho 'syntax error' >&2\nexit 1\n").unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

    fs::create_dir_all(codex_path(&env).parent().unwrap()).unwrap();
    let orig = "# existing\n";
    fs::write(codex_path(&env), orig).unwrap();
    let (code, _out, err) = run_cmd(&apply_opts(), &env, "y\n");
    assert_eq!(code, 1, "codex rejection must fail; err={err}");
    assert_eq!(fs::read_to_string(codex_path(&env)).unwrap(), orig);

    // 2. Real codex (when on PATH): valid variable/multiline rule succeeds, malformed fails.
    let real_codex = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join("codex"))
            .find(|p| p.is_file())
    });
    let Some(real_codex) = real_codex else {
        return;
    };
    let root2 = fresh_root("recheck-codex-real");
    let mut env2 = make_env(&root2, &[]);
    env2.path = OsString::from(real_codex.parent().unwrap());

    fs::create_dir_all(codex_path(&env2).parent().unwrap()).unwrap();
    let valid_complex = "msg = \"hello\\nworld\"\nprefix_rule(\n    pattern = [\"echo\"],\n    decision = \"allow\",\n    justification = \"\"\"line one\nline two\"\"\",\n)\n";
    fs::write(codex_path(&env2), valid_complex).unwrap();
    let (ok_code, ok_out, ok_err) = run_cmd(&apply_opts(), &env2, "y\n");
    assert_eq!(
        ok_code, 0,
        "valid Starlark rules must pass codex: out={ok_out}\nerr={ok_err}"
    );

    let root3 = fresh_root("recheck-codex-bad");
    let mut env3 = make_env(&root3, &[]);
    env3.path = OsString::from(real_codex.parent().unwrap());
    fs::create_dir_all(codex_path(&env3).parent().unwrap()).unwrap();
    let bad_syntax = "prefix_rule(pattern = , decision=\"allow\")\n";
    fs::write(codex_path(&env3), bad_syntax).unwrap();
    let (bad_code, _bad_out, bad_err) = run_cmd(&apply_opts(), &env3, "y\n");
    assert_eq!(
        bad_code, 1,
        "malformed syntax must be rejected by codex; err={bad_err}"
    );
    assert_eq!(fs::read_to_string(codex_path(&env3)).unwrap(), bad_syntax);
}

#[test]
fn recheck_undo_checks_stored_path_parents_even_after_codex_home_changes() {
    let root = fresh_root("recheck-undo-stored-symlink");
    let mut env = make_env(&root, &["codex"]);

    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);
    assert!(codex_path(&env).is_file());

    // Replace ~/.codex with a symlink and change CODEX_HOME to somewhere else.
    let old_codex = env.home.join(".codex");
    let elsewhere = root.join("elsewhere");
    fs::rename(&old_codex, &elsewhere).unwrap();
    symlink(&elsewhere, &old_codex).unwrap();
    env.codex_home = root.join("different-codex");

    let undo = Options {
        agent: Some(Agent::Codex),
        mode: Mode::Undo,
        dry_run: false,
        json: false,
        verbose: false,
    };
    let (code, _out, err) = run_cmd(&undo, &env, "y\n");
    assert_eq!(
        code, 1,
        "undo must refuse symlinked stored parent; err={err}"
    );
    assert!(elsewhere.join("rules/rusterm.rules").is_file());
}

#[test]
fn finding_3_unwritable_manifest_dir_prevents_any_config_change() {
    let root = fresh_root("f3-manifest-ro");
    let env = make_env(&root, &["claude", "agy", "codex"]);

    let manifest_dir = env.home.join(".rusterm");
    fs::create_dir_all(&manifest_dir).unwrap();
    let mut perms = fs::metadata(&manifest_dir).unwrap().permissions();
    perms.set_mode(0o500);
    fs::set_permissions(&manifest_dir, perms).unwrap();

    let (code, _out, err) = run_cmd(&apply_opts(), &env, "y\n");
    // Restore permissions so temp dir cleanup succeeds.
    let mut restore = fs::metadata(&manifest_dir).unwrap().permissions();
    restore.set_mode(0o700);
    fs::set_permissions(&manifest_dir, restore).unwrap();

    assert_eq!(code, 1, "unwritable manifest dir must fail; err={err}");
    assert!(!claude_path(&env).exists(), "claude must not be written");
    assert!(!agy_path(&env).exists(), "agy must not be written");
    assert!(!codex_path(&env).exists(), "codex must not be written");
}

#[test]
fn finding_4_broken_codex_rules_and_invalid_json_deny_are_untouched() {
    let root = fresh_root("f4-broken");
    let env = make_env(&root, &["claude", "agy", "codex"]);

    // Broken permissions.deny in Claude.
    fs::create_dir_all(claude_path(&env).parent().unwrap()).unwrap();
    let bad_claude = r#"{"permissions":{"deny":[123]}}"#;
    fs::write(claude_path(&env), bad_claude).unwrap();

    // Truncated prefix_rule( in Codex, rejected by the codex executable.
    let stub = root.join("bin/codex");
    fs::write(&stub, "#!/bin/sh\nfor a in \"$@\"; do\n  case \"$a\" in\n    *.rules) if grep -q 'pattern = \\[\"echo\"\\],' \"$a\"; then exit 1; fi ;;\n  esac\ndone\nexit 0\n").unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir_all(codex_path(&env).parent().unwrap()).unwrap();
    let bad_codex = "prefix_rule(pattern = [\"echo\"],\n";
    fs::write(codex_path(&env), bad_codex).unwrap();

    let (code, _out, err) = run_cmd(&apply_opts(), &env, "y\n");
    assert_eq!(code, 1, "broken files must fail; err={err}");
    assert_eq!(fs::read_to_string(claude_path(&env)).unwrap(), bad_claude);
    assert_eq!(fs::read_to_string(codex_path(&env)).unwrap(), bad_codex);
    // agy is valid (missing) and still succeeds.
    assert!(agy_path(&env).is_file());
}

#[test]
fn finding_5_parent_dir_symlink_and_hardlink_are_refused_and_file_mode_preserved() {
    let root = fresh_root("f5-links-mode");
    let env = make_env(&root, &["claude", "agy", "codex"]);

    // Claude parent dir `.claude` is a symlink to another directory.
    let elsewhere = root.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    symlink(&elsewhere, env.home.join(".claude")).unwrap();

    // agy file is hard-linked to another file.
    fs::create_dir_all(agy_path(&env).parent().unwrap()).unwrap();
    let shared = root.join("shared-agy.json");
    fs::write(&shared, "{}\n").unwrap();
    fs::hard_link(&shared, agy_path(&env)).unwrap();

    // Codex parent dir exists and is a regular dir; existing file has mode 0644.
    fs::create_dir_all(codex_path(&env).parent().unwrap()).unwrap();
    fs::write(codex_path(&env), "# existing\n").unwrap();
    fs::set_permissions(codex_path(&env), fs::Permissions::from_mode(0o644)).unwrap();

    let (code, _out, err) = run_cmd(&apply_opts(), &env, "y\n");
    assert_eq!(code, 1, "symlink parent and hardlink must fail; err={err}");
    assert!(!elsewhere.join("settings.json").exists());
    assert_eq!(fs::read_to_string(&shared).unwrap(), "{}\n");
    assert!(codex_path(&env).is_file());
    let mode = fs::metadata(codex_path(&env)).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o644, "existing file mode must be preserved");
}

#[test]
fn finding_8_reapply_after_removing_one_rule_merges_manifest_for_full_undo() {
    let root = fresh_root("f8-merge-manifest");
    let env = make_env(&root, &["claude"]);

    fs::create_dir_all(claude_path(&env).parent().unwrap()).unwrap();
    fs::write(
        claude_path(&env),
        r#"{"permissions":{"allow":["Bash(pre *)"]}}"#,
    )
    .unwrap();

    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);

    // User adds their own rule and removes one Rusterm-added rule.
    // #578: use Bash(git diff *) instead of removed Bash(git *).
    let mut claude = read_json(&claude_path(&env));
    let allow = claude["permissions"]["allow"].as_array_mut().unwrap();
    allow.retain(|v| v.as_str() != Some("Bash(git diff *)"));
    allow.push(Value::String("Bash(mid-edit *)".to_owned()));
    fs::write(
        claude_path(&env),
        serde_json::to_string_pretty(&claude).unwrap(),
    )
    .unwrap();

    // Re-apply adds back only Bash(git diff *).
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);

    // Undo must remove ALL rules Rusterm added across both runs, while keeping pre and mid-edit!
    let undo = Options {
        agent: Some(Agent::Claude),
        mode: Mode::Undo,
        dry_run: false,
        json: false,
        verbose: false,
    };
    assert_eq!(run_cmd(&undo, &env, "y\n").0, 0);
    let after = strs(&read_json(&claude_path(&env))["permissions"]["allow"]);
    assert!(after.contains(&"Bash(pre *)".to_owned()));
    assert!(after.contains(&"Bash(mid-edit *)".to_owned()));
    for rule in claude_allow_rules() {
        assert!(
            !after.contains(&rule),
            "rule {rule} from first run should have been removed on undo"
        );
    }
}

#[test]
fn finding_9_codex_undo_preserves_crlf_and_removes_added_header() {
    let root = fresh_root("f9-codex-crlf");
    let env = make_env(&root, &["codex"]);

    fs::create_dir_all(codex_path(&env).parent().unwrap()).unwrap();
    let orig = "# user rule\r\nprefix_rule(pattern = [\"echo\"], decision = \"allow\")";
    fs::write(codex_path(&env), orig).unwrap();

    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);

    // User deletes all managed rules manually afterward; undo still removes dangling header.
    let mut after_apply = fs::read_to_string(codex_path(&env)).unwrap();
    let without_rules: String = after_apply
        .split_inclusive('\n')
        .filter(|line| {
            !line
                .trim_start()
                .starts_with("prefix_rule(pattern = [\"rusterm")
                && !line
                    .trim_start()
                    .starts_with("prefix_rule(pattern = [\"cargo")
                && !line
                    .trim_start()
                    .starts_with("prefix_rule(pattern = [\"git")
                && !line.trim_start().starts_with("prefix_rule(pattern = [\"gh")
                && !line
                    .trim_start()
                    .starts_with("prefix_rule(pattern = [\"./scripts")
                && !line
                    .trim_start()
                    .starts_with("prefix_rule(pattern = [\"scripts")
        })
        .collect();
    after_apply = without_rules;
    after_apply.push_str("prefix_rule(pattern = [\"ls\"], decision = \"allow\")");
    fs::write(codex_path(&env), &after_apply).unwrap();

    let undo = Options {
        agent: Some(Agent::Codex),
        mode: Mode::Undo,
        dry_run: false,
        json: false,
        verbose: false,
    };
    assert_eq!(run_cmd(&undo, &env, "y\n").0, 0);
    let after_undo = fs::read_to_string(codex_path(&env)).unwrap();
    assert!(!after_undo.contains("Managed by rusterm setup permission"));
    assert!(after_undo.contains("# user rule\r\n"));
    assert!(after_undo.contains("prefix_rule(pattern = [\"echo\"], decision = \"allow\")"));
    assert!(after_undo.ends_with("prefix_rule(pattern = [\"ls\"], decision = \"allow\")"));
}

#[test]
fn finding_10_json_write_mode_shows_plan_and_limits_before_prompt_and_undo_includes_limits() {
    let root = fresh_root("f10-json-preview");
    let env = make_env(&root, &["claude"]);

    let opts = Options {
        agent: Some(Agent::Claude),
        mode: Mode::Apply,
        dry_run: false,
        json: true,
        verbose: false,
    };
    // Decline right away: stderr must already have shown the preview and known limits before prompt!
    let (code, _out, err) = run_cmd(&opts, &env, "n\n");
    assert_eq!(code, 1);
    assert!(err.contains("Apply these changes?"), "err={err}");
    assert!(err.contains("claude"), "err={err}");
    assert!(err.contains("known_limits"), "err={err}");

    // Apply, then test undo includes known limits in both text and JSON.
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);
    let undo_text = Options {
        agent: Some(Agent::Claude),
        mode: Mode::Undo,
        dry_run: true,
        json: false,
        verbose: false,
    };
    let (uc, uo, _) = run_cmd(&undo_text, &env, "");
    assert_eq!(uc, 0);
    for limit in KNOWN_LIMITS {
        assert!(
            uo.contains(limit),
            "missing limit {limit:?} in undo output: {uo}"
        );
    }
    let undo_json = Options {
        agent: Some(Agent::Claude),
        mode: Mode::Undo,
        dry_run: true,
        json: true,
        verbose: false,
    };
    let (ujc, ujo, _) = run_cmd(&undo_json, &env, "");
    assert_eq!(ujc, 0);
    let parsed: Value = serde_json::from_str(&ujo).unwrap();
    assert_eq!(
        parsed["known_limits"].as_array().unwrap().len(),
        KNOWN_LIMITS.len()
    );
}

#[test]
fn finding_11_refuses_write_when_result_exceeds_size_limit() {
    let root = fresh_root("f11-size-limit");
    let env = make_env(&root, &["codex"]);

    fs::create_dir_all(codex_path(&env).parent().unwrap()).unwrap();
    // Just below 1 MiB so reading passes, but adding Rusterm's rules crosses 1 MiB.
    let pad_len = (1 << 20) - 64;
    let big = format!("# {}\n", "a".repeat(pad_len - 3));
    assert!(big.len() <= (1 << 20));
    fs::write(codex_path(&env), &big).unwrap();

    let (code, _out, err) = run_cmd(&apply_opts(), &env, "y\n");
    assert_eq!(code, 1, "oversized result must be refused; err={err}");
    assert_eq!(fs::read_to_string(codex_path(&env)).unwrap(), big);
}

// --- Recheck C (#548) ---

#[test]
fn recheck_c_stale_manifest_entry_cleared_on_noop_undo_and_does_not_claim_user_rules() {
    let root = fresh_root("recheck-c-stale-manifest");
    let env = make_env(&root, &["claude"]);

    // Simulate a crash after write-ahead manifest save and before settings write:
    // the manifest claims Rusterm added Bash(git *), but the settings file has no rules yet.
    let manifest_path = env.home.join(".rusterm/setup-permission.json");
    fs::create_dir_all(manifest_path.parent().unwrap()).unwrap();
    let stale_manifest = serde_json::json!({
        "entries": {
            "claude": {
                "path": claude_path(&env).to_string_lossy(),
                "base_dir": env.home.to_string_lossy(),
                "existed": true,
                "added_allow": ["Bash(git *)"],
                "added_ask": [],
                "added_lines": [],
                "added_header": false,
                "created_permissions_obj": false,
                "created_allow_arr": false,
                "created_ask_arr": false
            }
        }
    });
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&stale_manifest).unwrap(),
    )
    .unwrap();
    fs::create_dir_all(claude_path(&env).parent().unwrap()).unwrap();
    fs::write(claude_path(&env), r#"{"permissions":{"allow":[]}}"#).unwrap();

    // Undo finds nothing to remove (Noop), yet MUST clear the stale manifest entry!
    let undo = Options {
        agent: Some(Agent::Claude),
        mode: Mode::Undo,
        dry_run: false,
        json: false,
        verbose: false,
    };
    let (code, out, err) = run_cmd(&undo, &env, "y\n");
    assert_eq!(code, 0, "out={out}\nerr={err}");
    assert!(
        !manifest_path.exists(),
        "stale manifest entry must be cleared on noop undo"
    );

    // User later adds Bash(git *) themselves; a subsequent undo must NOT remove it.
    let user_file = r#"{"permissions":{"allow":["Bash(git *)"]}}"#;
    fs::write(claude_path(&env), user_file).unwrap();
    let (code2, _out2, _err2) = run_cmd(&undo, &env, "y\n");
    assert_eq!(code2, 0);
    let after = strs(&read_json(&claude_path(&env))["permissions"]["allow"]);
    assert_eq!(after, vec!["Bash(git *)"]);
}

#[test]
fn recheck_c_second_codex_home_keeps_first_manifest_entry() {
    let root = fresh_root("recheck-c-two-codex-homes");
    let mut env = make_env(&root, &["codex"]);
    let codex_a = root.join("codex-a");
    let codex_b = root.join("codex-b");

    env.codex_home = codex_a.clone();
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);
    assert!(codex_a.join("rules/rusterm.rules").is_file());

    env.codex_home = codex_b.clone();
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);
    assert!(codex_b.join("rules/rusterm.rules").is_file());

    let manifest_path = env.home.join(".rusterm/setup-permission.json");
    let manifest = read_json(&manifest_path);
    let paths: Vec<String> = manifest["entries"]
        .as_object()
        .unwrap()
        .values()
        .filter_map(|v| v["path"].as_str().map(str::to_owned))
        .collect();
    assert!(
        paths.contains(
            &codex_a
                .join("rules/rusterm.rules")
                .to_string_lossy()
                .into_owned()
        ),
        "manifest lost first CODEX_HOME entry: {paths:?}"
    );
    assert!(
        paths.contains(
            &codex_b
                .join("rules/rusterm.rules")
                .to_string_lossy()
                .into_owned()
        ),
        "manifest missing second CODEX_HOME entry: {paths:?}"
    );

    // Undo removes BOTH files and clears the manifest.
    let undo = Options {
        agent: Some(Agent::Codex),
        mode: Mode::Undo,
        dry_run: false,
        json: false,
        verbose: false,
    };
    let (ucode, uout, uerr) = run_cmd(&undo, &env, "y\n");
    assert_eq!(ucode, 0, "out={uout}\nerr={uerr}");
    assert!(!codex_a.join("rules/rusterm.rules").exists());
    assert!(!codex_b.join("rules/rusterm.rules").exists());
    assert!(!manifest_path.exists());
}

#[test]
fn recheck_c_codex_undo_works_without_codex_or_with_old_codex() {
    let root = fresh_root("recheck-c-codex-undo-offline");
    let mut env = make_env(&root, &["codex"]);

    fs::create_dir_all(codex_path(&env).parent().unwrap()).unwrap();
    let user_rule = "prefix_rule(pattern = [\"echo\"], decision = \"allow\")\n";
    fs::write(codex_path(&env), user_rule).unwrap();
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);

    // 1. Remove codex from PATH completely (missing binary).
    env.path = OsString::from(root.join("empty-bin"));
    let undo = Options {
        agent: Some(Agent::Codex),
        mode: Mode::Undo,
        dry_run: false,
        json: false,
        verbose: false,
    };
    let (code, out, err) = run_cmd(&undo, &env, "y\n");
    assert_eq!(
        code, 0,
        "codex undo must not need codex binary: out={out}\nerr={err}"
    );
    assert_eq!(fs::read_to_string(codex_path(&env)).unwrap(), user_rule);

    // 2. Old codex that fails `execpolicy check`: apply again with working stub, then undo with failing stub.
    let bin = root.join("bin");
    env.path = OsString::from(&bin);
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);

    let old_bin = root.join("old-bin");
    fs::create_dir_all(&old_bin).unwrap();
    let old_codex = old_bin.join("codex");
    fs::write(
        &old_codex,
        "#!/bin/sh\necho 'unknown subcommand execpolicy' >&2\nexit 2\n",
    )
    .unwrap();
    fs::set_permissions(&old_codex, fs::Permissions::from_mode(0o755)).unwrap();
    env.path = OsString::from(&old_bin);

    let (code2, out2, err2) = run_cmd(&undo, &env, "y\n");
    assert_eq!(
        code2, 0,
        "codex undo must not call execpolicy check: out={out2}\nerr={err2}"
    );
    assert_eq!(fs::read_to_string(codex_path(&env)).unwrap(), user_rule);
}

#[test]
fn relative_codex_home_is_made_absolute_against_cwd() {
    let root = fresh_root("relative-codex-home");
    let proj_a = root.join("proj-a");
    let proj_b = root.join("proj-b");
    let home = root.join("home");
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();
    fs::create_dir_all(&home).unwrap();

    let resolved_a = rusterm::setup_permission::resolve_codex_home(
        Some(std::ffi::OsStr::new(".codex")),
        &home,
        &proj_a,
    );
    let resolved_b = rusterm::setup_permission::resolve_codex_home(
        Some(std::ffi::OsStr::new(".codex")),
        &home,
        &proj_b,
    );
    assert_eq!(resolved_a, proj_a.join(".codex"));
    assert_eq!(resolved_b, proj_b.join(".codex"));
    assert_ne!(resolved_a, resolved_b);

    // Default when unset or empty falls back to home/.codex.
    assert_eq!(
        rusterm::setup_permission::resolve_codex_home(None, &home, &proj_a),
        home.join(".codex")
    );
    assert_eq!(
        rusterm::setup_permission::resolve_codex_home(
            Some(std::ffi::OsStr::new("")),
            &home,
            &proj_a
        ),
        home.join(".codex")
    );

    // Two runs with relative `codex_home` (resolved via the helper) keep two separate entries.
    let mut env = make_env(&root, &["codex"]);
    env.codex_home = resolved_a.clone();
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);
    env.codex_home = resolved_b.clone();
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);

    let manifest_path = env.home.join(".rusterm/setup-permission.json");
    let manifest = read_json(&manifest_path);
    assert_eq!(manifest["entries"].as_object().unwrap().len(), 2);
}

// --- Issue #578: allow by what can be lost, upgrade from #546, plain-word --check ---

/// Documented Claude Code Bash(...) glob matching for a single command segment.
/// Not Claude Code's own runtime evaluator (stated in docs/setup-permission.md).
fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

fn claude_matches_rule(rule: &str, cmd: &str) -> bool {
    let Some(inner) = rule.strip_prefix("Bash(").and_then(|s| s.strip_suffix(')')) else {
        return false;
    };
    glob_match(inner, cmd)
}

/// Split plain shell compound commands on `&&`, `||`, `;`, `|` (outside quotes).
/// If a command contains a redirect (`>` / `<`), command substitution, or shell
/// variable/loop keyword, return `None` (no rule matches as a split segment).
fn split_simple_compound(line: &str) -> Option<Vec<String>> {
    if line.contains('>') || line.contains('<') || line.contains("$(") || line.contains('`') {
        return None;
    }
    let mut parts = Vec::new();
    let mut cur = String::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len()
            && ((bytes[i] == b'&' && bytes[i + 1] == b'&')
                || (bytes[i] == b'|' && bytes[i + 1] == b'|'))
        {
            parts.push(cur.trim().to_owned());
            cur.clear();
            i += 2;
        } else if bytes[i] == b';' || bytes[i] == b'|' {
            parts.push(cur.trim().to_owned());
            cur.clear();
            i += 1;
        } else {
            cur.push(bytes[i] as char);
            i += 1;
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur.trim().to_owned());
    }
    Some(parts)
}

/// Evaluate a command line against Claude Code rules by documented matching
/// (ask beats allow across split segments; redirects/unsplit forms fall through).
/// Note: this is a model of documented matching, NOT Claude Code itself.
fn eval_claude_documented(allow: &[String], ask: &[String], line: &str) -> &'static str {
    let segs = match split_simple_compound(line) {
        Some(s) if !s.is_empty() => s,
        _ => return "none",
    };
    let mut any_allow = true;
    for seg in &segs {
        if ask.iter().any(|r| claude_matches_rule(r, seg)) {
            return "ask";
        }
        if !allow.iter().any(|r| claude_matches_rule(r, seg)) {
            any_allow = false;
        }
    }
    if any_allow {
        "allow"
    } else {
        "none"
    }
}

/// Evaluate a command line against agy rules by documented prefix matching
/// (`command(<prefix>)` matches token prefix; ask beats allow; no split on compound).
/// Note: this is a model of documented matching, NOT agy itself.
fn eval_agy_documented(allow: &[String], ask: &[String], line: &str) -> &'static str {
    if line.contains("&&")
        || line.contains("||")
        || line.contains(';')
        || line.contains('|')
        || line.contains('>')
    {
        return "none";
    }
    let matches_prefix = |rule: &str| {
        let Some(inner) = rule
            .strip_prefix("command(")
            .and_then(|s| s.strip_suffix(')'))
        else {
            return false;
        };
        line == inner
            || line
                .strip_prefix(inner)
                .is_some_and(|rest| rest.starts_with(' '))
    };
    if ask.iter().any(|r| matches_prefix(r)) {
        return "ask";
    }
    if allow.iter().any(|r| matches_prefix(r)) {
        return "allow";
    }
    "none"
}

/// Reference short list of #515 for Codex (used until #515 merges).
/// Codex may only allow safe `rusterm` commands and read-only `gh` commands.
const CODEX_515_ALLOWED_PREFIXES: &[&[&str]] = &[
    &["rusterm", "msg"],
    &["rusterm", "ask"],
    &["rusterm", "help"],
    &["rusterm", "inside"],
    &["rusterm", "agent", "models"],
    &["rusterm", "tab", "list"],
    &["rusterm", "tab", "status"],
    &["rusterm", "tab", "read"],
    &["rusterm", "tab", "wait"],
    &["rusterm", "ws", "list"],
    &["rusterm", "ws", "discover"],
    &["rusterm", "profile", "current"],
    &["gh", "pr", "view"],
    &["gh", "pr", "list"],
    &["gh", "pr", "diff"],
    &["gh", "pr", "checks"],
    &["gh", "pr", "status"],
    &["gh", "issue", "view"],
    &["gh", "issue", "list"],
    &["gh", "issue", "status"],
    &["gh", "run", "view"],
    &["gh", "run", "list"],
    &["gh", "run", "watch"],
    &["gh", "search"],
    &["gh", "release", "list"],
    &["gh", "release", "view"],
    &["gh", "repo", "view"],
];

fn codex_allowed_prefixes_from_text(text: &str) -> Vec<Vec<String>> {
    text.lines()
        .filter(|l| l.contains("decision = \"allow\""))
        .map(|l| {
            let start = l.find("pattern = [").unwrap() + "pattern = [".len();
            let end = l[start..].find(']').unwrap() + start;
            let json_arr = format!("[{}]", &l[start..end]);
            serde_json::from_str::<Vec<String>>(&json_arr).unwrap()
        })
        .collect()
}

fn fixture_dir_546() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/setup_permission_546")
}

fn load_546_home(root: &Path) -> Env {
    let env = make_env(root, &["claude", "agy", "codex"]);
    let fx = fixture_dir_546();
    fs::create_dir_all(claude_path(&env).parent().unwrap()).unwrap();
    fs::copy(fx.join("claude_settings.json"), claude_path(&env)).unwrap();
    fs::create_dir_all(agy_path(&env).parent().unwrap()).unwrap();
    fs::copy(fx.join("agy_settings.json"), agy_path(&env)).unwrap();
    fs::create_dir_all(codex_path(&env).parent().unwrap()).unwrap();
    fs::copy(fx.join("codex_rusterm.rules"), codex_path(&env)).unwrap();
    let manifest_dst = env.home.join(".rusterm/setup-permission.json");
    fs::create_dir_all(manifest_dst.parent().unwrap()).unwrap();
    let manifest_text = fs::read_to_string(fx.join("setup-permission.json"))
        .unwrap()
        .replace("<HOME>", &env.home.to_string_lossy())
        .replace("<CODEX_HOME>", &env.codex_home.to_string_lossy());
    fs::write(manifest_dst, manifest_text).unwrap();
    env
}

#[test]
fn policy_578_has_no_broad_programs_no_codex_git_cargo_scripts_or_interpreters() {
    let claude_allow = claude_allow_rules();
    let agy_allow = agy_allow_rules();
    let codex_text = codex_rules_text();
    let codex_allow = codex_allowed_prefixes_from_text(&codex_text);

    // No rule allows whole rusterm, git, or gh in any agent.
    for whole in ["Bash(rusterm *)", "Bash(git *)", "Bash(gh *)"] {
        assert!(
            !claude_allow.iter().any(|r| r == whole),
            "Claude must not allow {whole}"
        );
    }
    for whole in ["command(rusterm)", "command(git)", "command(gh)"] {
        assert!(
            !agy_allow.iter().any(|r| r == whole),
            "agy must not allow {whole}"
        );
    }
    for whole in [vec!["rusterm"], vec!["git"], vec!["gh"]] {
        assert!(
            !codex_allow
                .iter()
                .any(|p| p.iter().map(String::as_str).collect::<Vec<_>>() == whole),
            "Codex must not allow {whole:?}"
        );
    }

    // No interpreter, shell, xargs, find, or env anywhere.
    let forbidden_bins = [
        "sh", "bash", "zsh", "fish", "dash", "python", "python3", "node", "ruby", "perl", "xargs",
        "find", "env",
    ];
    for rule in policy_rules() {
        let first = rule.tokens.first().copied().unwrap_or("");
        assert!(
            !forbidden_bins.contains(&first),
            "policy must not contain {first}: {:?}",
            rule.tokens
        );
    }

    // Codex must NOT allow git, cargo, scripts, gh writes, wt new, or tab open.
    let expected_codex: Vec<Vec<&str>> = CODEX_515_ALLOWED_PREFIXES
        .iter()
        .map(|s| s.to_vec())
        .collect();
    let actual_codex: Vec<Vec<&str>> = codex_allow
        .iter()
        .map(|p| p.iter().map(String::as_str).collect())
        .collect();
    assert_eq!(
        actual_codex, expected_codex,
        "Codex allow list must match the #515 short list exactly"
    );
    for p in &codex_allow {
        assert_ne!(p[0], "git", "Codex must not allow git: {p:?}");
        assert_ne!(p[0], "cargo", "Codex must not allow cargo: {p:?}");
        assert!(
            !p[0].ends_with(".sh"),
            "Codex must not allow scripts: {p:?}"
        );
    }
}

#[test]
fn command_decision_table_578_covers_40_plus_commands_for_all_three_agents() {
    let claude_allow = claude_allow_rules();
    let claude_ask = claude_ask_rules();
    let agy_allow = agy_allow_rules();
    let agy_ask = agy_ask_rules();
    let codex_text = codex_rules_text();

    // (command line, claude, agy, codex, note)
    // "allow" | "ask" | "none"
    let cases: &[(&str, &str, &str, &str, &str)] = &[
        // --- Required forms from issue #578 ---
        (
            "git -C . push --force",
            "none",
            "none",
            "none",
            "not allowed wholesale",
        ),
        (
            "rusterm tty -- sh",
            "ask",
            "ask",
            "ask",
            "starts any program",
        ),
        (
            "rusterm tab open --cmd x",
            "ask",
            "ask",
            "ask",
            "tab open with --cmd",
        ),
        (
            "rusterm tab open --cwd x --cmd y",
            "ask",
            "ask",
            "ask",
            "tab open with --cmd after --cwd",
        ),
        (
            "rusterm tab open --cwd x --cmd=y",
            "ask",
            "ask",
            "ask",
            "tab open with --cmd= form",
        ),
        (
            "rusterm tab open --cmd=y",
            "ask",
            "ask",
            "ask",
            "tab open with leading --cmd=",
        ),
        (
            "rusterm tab open --cwd /tmp/w --agent claude",
            "allow",
            "ask",
            "ask",
            "safe tab open in Claude only",
        ),
        (
            "rusterm wt new feat --agent claude",
            "allow",
            "none",
            "none",
            "wt new in Claude only",
        ),
        (
            "rusterm tab send 1 hi",
            "ask",
            "ask",
            "ask",
            "types into another tab",
        ),
        (
            "rusterm setup permission",
            "ask",
            "ask",
            "ask",
            "changes permissions",
        ),
        ("rusterm update", "ask", "ask", "ask", "installs update"),
        ("rusterm upgrade", "ask", "ask", "ask", "installs upgrade"),
        ("cargo test", "allow", "allow", "none", "no cargo in Codex"),
        ("cargo publish", "ask", "ask", "ask", "asks in all three"),
        (
            "cargo +stable publish",
            "ask",
            "allow",
            "none",
            "NOT CAUGHT on agy (prefix limit)",
        ),
        (
            "gh api repos/o/r",
            "ask",
            "ask",
            "ask",
            "arbitrary GitHub API",
        ),
        // --- Safe rusterm commands (all agents) ---
        (
            "rusterm msg send 1 hi",
            "allow",
            "allow",
            "allow",
            "queued message",
        ),
        ("rusterm ask", "allow", "allow", "allow", "question dialog"),
        ("rusterm help agent", "allow", "allow", "allow", "help text"),
        (
            "rusterm inside",
            "allow",
            "allow",
            "allow",
            "detect managed tab",
        ),
        (
            "rusterm agent models",
            "allow",
            "allow",
            "allow",
            "list models",
        ),
        (
            "rusterm tab list --json",
            "allow",
            "allow",
            "allow",
            "list tabs",
        ),
        (
            "rusterm tab status 1 --json",
            "allow",
            "allow",
            "allow",
            "tab status",
        ),
        (
            "rusterm tab read 1 --lines 20",
            "allow",
            "allow",
            "allow",
            "read tab",
        ),
        (
            "rusterm tab wait 1",
            "allow",
            "allow",
            "allow",
            "wait snapshot",
        ),
        (
            "rusterm ws list --json",
            "allow",
            "allow",
            "allow",
            "list workspaces",
        ),
        (
            "rusterm ws discover",
            "allow",
            "allow",
            "allow",
            "discover workspaces",
        ),
        (
            "rusterm profile current --json",
            "allow",
            "allow",
            "allow",
            "current profile",
        ),
        // --- git reading & writing ---
        (
            "git status --short",
            "allow",
            "allow",
            "none",
            "no git in Codex",
        ),
        (
            "git diff origin/main...HEAD",
            "allow",
            "allow",
            "none",
            "no git in Codex",
        ),
        (
            "git diff --output=/tmp/out",
            "ask",
            "allow",
            "none",
            "NOT CAUGHT on agy (prefix limit)",
        ),
        (
            "git diff --ext-diff HEAD",
            "ask",
            "allow",
            "none",
            "NOT CAUGHT on agy (prefix limit)",
        ),
        ("git log -n 5", "allow", "allow", "none", "no git in Codex"),
        (
            "git log --output=/tmp/out",
            "ask",
            "allow",
            "none",
            "NOT CAUGHT on agy (prefix limit)",
        ),
        ("git show HEAD", "allow", "allow", "none", "no git in Codex"),
        (
            "git grep foo src/",
            "allow",
            "none",
            "none",
            "left out of agy because of -O",
        ),
        (
            "git grep -O sh foo",
            "ask",
            "none",
            "none",
            "pager exec asks in Claude, absent in agy",
        ),
        (
            "git ls-remote origin",
            "allow",
            "none",
            "none",
            "left out of agy because of --upload-pack",
        ),
        (
            "git ls-remote --upload-pack=sh origin",
            "ask",
            "none",
            "none",
            "exec asks in Claude",
        ),
        (
            "git fetch origin",
            "allow",
            "allow",
            "none",
            "fetch allowed",
        ),
        (
            "git fetch --upload-pack=sh origin",
            "ask",
            "allow",
            "none",
            "NOT CAUGHT on agy (prefix limit)",
        ),
        (
            "git branch --show-current",
            "allow",
            "allow",
            "none",
            "current branch",
        ),
        (
            "git worktree list",
            "allow",
            "allow",
            "none",
            "list worktrees",
        ),
        ("git remote -v", "allow", "allow", "none", "list remotes"),
        (
            "git remote -v update",
            "none",
            "allow",
            "none",
            "NOT CAUGHT on agy (prefix limit)",
        ),
        ("git add src/lib.rs", "allow", "allow", "none", "stage file"),
        ("git commit -m msg", "allow", "allow", "none", "commit"),
        (
            "git push origin feat",
            "allow",
            "allow",
            "none",
            "normal push",
        ),
        (
            "git push origin feat --force",
            "ask",
            "allow",
            "none",
            "NOT CAUGHT on agy (prefix limit)",
        ),
        (
            "git push --force origin feat",
            "ask",
            "ask",
            "ask",
            "leading --force",
        ),
        (
            "git checkout main",
            "none",
            "none",
            "none",
            "left out on purpose",
        ),
        (
            "git reset --hard HEAD~1",
            "ask",
            "ask",
            "ask",
            "ask in all three",
        ),
        // --- gh reading & writing ---
        ("gh pr view 1", "allow", "allow", "allow", "read PR"),
        ("gh pr list", "allow", "allow", "allow", "list PRs"),
        ("gh pr diff 1", "allow", "allow", "allow", "PR diff"),
        ("gh pr checks 1", "allow", "allow", "allow", "PR checks"),
        ("gh pr status", "allow", "allow", "allow", "PR status"),
        (
            "gh pr create --draft",
            "allow",
            "allow",
            "none",
            "PR write not in Codex",
        ),
        ("gh pr merge 1", "ask", "ask", "ask", "ask in all three"),
        ("gh issue view 1", "allow", "allow", "allow", "read issue"),
        (
            "gh issue comment 1 --body hi",
            "allow",
            "allow",
            "none",
            "issue write not in Codex",
        ),
        ("gh run view 1", "allow", "allow", "allow", "read run"),
        ("gh run cancel 1", "none", "none", "none", "not allowed"),
        ("gh repo view o/r", "allow", "allow", "allow", "read repo"),
        (
            "gh release list",
            "allow",
            "allow",
            "allow",
            "list releases",
        ),
        (
            "gh release create v1",
            "ask",
            "ask",
            "ask",
            "ask in all three",
        ),
        // --- Scripts ---
        (
            "./scripts/ci-docs.sh",
            "allow",
            "allow",
            "none",
            "no scripts in Codex",
        ),
        (
            "./scripts/bundle-app.sh",
            "ask",
            "ask",
            "ask",
            "asks in all three",
        ),
        // --- Compound, redirect, full path, env wrapper ---
        (
            "git status && git diff",
            "allow",
            "none",
            "none",
            "Claude splits &&; agy/Codex no git",
        ),
        (
            "rusterm tab list && rusterm tab send 1 hi",
            "ask",
            "none",
            "ask",
            "ask beats allow in split",
        ),
        (
            "gh pr view 1 > /tmp/out",
            "none",
            "none",
            "none",
            "redirect prevents rule match",
        ),
        (
            "/usr/bin/git status",
            "none",
            "none",
            "none",
            "full path not matched",
        ),
        (
            "env git status",
            "none",
            "none",
            "none",
            "env wrapper not matched",
        ),
    ];
    assert!(cases.len() >= 40);

    for &(cmd, exp_claude, exp_agy, _exp_codex, note) in cases {
        let got_c = eval_claude_documented(&claude_allow, &claude_ask, cmd);
        assert_eq!(
            got_c, exp_claude,
            "Claude mismatch for {cmd:?} ({note}): got {got_c}, expected {exp_claude}"
        );
        let got_a = eval_agy_documented(&agy_allow, &agy_ask, cmd);
        assert_eq!(
            got_a, exp_agy,
            "agy mismatch for {cmd:?} ({note}): got {got_a}, expected {exp_agy}"
        );
    }

    // Check Codex rows with real `codex execpolicy check` when installed.
    let codex_bin = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join("codex"))
            .find(|p| p.is_file())
    });
    let Some(codex_bin) = codex_bin else {
        eprintln!("codex not found on PATH; skipping real codex execpolicy check for table");
        return;
    };

    let root = fresh_root("table-578-codex");
    let rules_file = root.join("rusterm.rules");
    fs::write(&rules_file, &codex_text).unwrap();
    let codex_home = root.join("codex");
    fs::create_dir_all(&codex_home).unwrap();

    let codex_exec = |argv: &[&str]| -> &'static str {
        let out = Command::new(&codex_bin)
            .alone()
            .env("CODEX_HOME", &codex_home)
            .args(["execpolicy", "check", "--rules"])
            .arg(&rules_file)
            .arg("--")
            .args(argv)
            .output()
            .unwrap();
        assert!(out.status.success(), "execpolicy failed for {argv:?}");
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
        match parsed["decision"].as_str() {
            Some("allow") => "allow",
            Some("prompt") => "ask",
            _ => "none",
        }
    };

    for &(cmd, _exp_claude, _exp_agy, exp_codex, note) in cases {
        let got = if cmd.contains("&&") || cmd.contains('>') {
            // Compound/redirect rows: documented splitter model (redirect matches no rule;
            // plain `&&` segments are each evaluated by real `codex execpolicy check`).
            match split_simple_compound(cmd) {
                None => "none",
                Some(segs) => {
                    let mut all_allow = true;
                    let mut any_ask = false;
                    for seg in &segs {
                        let argv: Vec<&str> = seg.split_whitespace().collect();
                        match codex_exec(&argv) {
                            "ask" => any_ask = true,
                            "allow" => {}
                            _ => all_allow = false,
                        }
                    }
                    if any_ask {
                        "ask"
                    } else if all_allow {
                        "allow"
                    } else {
                        "none"
                    }
                }
            }
        } else {
            let argv: Vec<&str> = cmd.split_whitespace().collect();
            codex_exec(&argv)
        };
        assert_eq!(
            got, exp_codex,
            "Codex execpolicy mismatch for {cmd:?} ({note}): got {got}, expected {exp_codex}"
        );
    }
}

#[test]
fn upgrade_from_546_fixtures_reaches_exact_new_lists_noop_twice_and_undoes_cleanly() {
    let root = fresh_root("upgrade-546");
    let env = load_546_home(&root);

    let (code, out, err) = run_cmd(&apply_opts(), &env, "y\n");
    assert_eq!(code, 0, "out={out}\nerr={err}");
    // Preview must show both additions and removals.
    assert!(
        out.contains('-'),
        "upgrade output must show removals: {out}"
    );

    // Exact new rule sets for all three agents (order of kept overlapping rules
    // is preserved, new rules are appended, and no duplicates exist).
    let sorted = |mut v: Vec<String>| {
        v.sort();
        v
    };
    let claude = read_json(&claude_path(&env));
    assert_eq!(
        sorted(strs(&claude["permissions"]["allow"])),
        sorted(claude_allow_rules())
    );
    assert_eq!(
        sorted(strs(&claude["permissions"]["ask"])),
        sorted(claude_ask_rules())
    );
    assert_eq!(
        strs(&claude["permissions"]["allow"]).len(),
        claude_allow_rules().len()
    );

    let agy = read_json(&agy_path(&env));
    assert_eq!(
        sorted(strs(&agy["permissions"]["allow"])),
        sorted(agy_allow_rules())
    );
    assert_eq!(
        sorted(strs(&agy["permissions"]["ask"])),
        sorted(agy_ask_rules())
    );

    let codex_after: Vec<String> = fs::read_to_string(codex_path(&env))
        .unwrap()
        .lines()
        .filter(|l| l.starts_with("prefix_rule("))
        .map(str::to_owned)
        .collect();
    let codex_want: Vec<String> = codex_rules_text()
        .lines()
        .filter(|l| l.starts_with("prefix_rule("))
        .map(str::to_owned)
        .collect();
    assert_eq!(sorted(codex_after), sorted(codex_want));

    // Manifest has version >= 2.
    let manifest = read_json(&env.home.join(".rusterm/setup-permission.json"));
    assert!(
        manifest["version"].as_u64().unwrap_or(0) >= 2,
        "manifest must record policy version: {manifest}"
    );

    // Running twice changes nothing (even with "n\n").
    let (code2, out2, err2) = run_cmd(&apply_opts(), &env, "n\n");
    assert_eq!(code2, 0, "out={out2}\nerr={err2}");

    // Undo restores the pre-#546 state (files didn't exist before #546).
    let undo = Options {
        agent: None,
        mode: Mode::Undo,
        dry_run: false,
        json: false,
        verbose: false,
    };
    let (ucode, uout, uerr) = run_cmd(&undo, &env, "y\n");
    assert_eq!(ucode, 0, "out={uout}\nerr={uerr}");
    assert!(!claude_path(&env).exists());
    assert!(!agy_path(&env).exists());
    assert!(!codex_path(&env).exists());
    assert!(!env.home.join(".rusterm/setup-permission.json").exists());
}

#[test]
fn upgrade_preserves_own_old_rule_added_later_removed_rule_and_deny_ask() {
    let root = fresh_root("upgrade-ownership");
    let env = load_546_home(&root);

    // Simulate: user ALREADY had `Bash(git *)` before #546 (so NOT in manifest),
    // added `Bash(npm test *)` after #546, removed `Bash(cargo *)` after #546,
    // and has own deny + ask rules.
    let mut claude = read_json(&claude_path(&env));
    let allow = claude["permissions"]["allow"].as_array_mut().unwrap();
    allow.retain(|v| v.as_str() != Some("Bash(cargo *)"));
    allow.push(Value::String("Bash(npm test *)".to_owned()));
    claude["permissions"]["ask"]
        .as_array_mut()
        .unwrap()
        .push(Value::String("Bash(rm *)".to_owned()));
    claude["permissions"]["deny"] = serde_json::json!(["Bash(sudo *)"]);
    fs::write(
        claude_path(&env),
        serde_json::to_string_pretty(&claude).unwrap(),
    )
    .unwrap();

    let manifest_path = env.home.join(".rusterm/setup-permission.json");
    let mut manifest = read_json(&manifest_path);
    manifest["entries"]["claude"]["existed"] = Value::Bool(true);
    manifest["entries"]["claude"]["added_allow"]
        .as_array_mut()
        .unwrap()
        .retain(|v| v.as_str() != Some("Bash(git *)"));
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let (code, out, err) = run_cmd(&apply_opts(), &env, "y\n");
    assert_eq!(code, 0, "out={out}\nerr={err}");

    let after = read_json(&claude_path(&env));
    let after_allow = strs(&after["permissions"]["allow"]);
    assert!(
        after_allow.contains(&"Bash(git *)".to_owned()),
        "user's preexisting Bash(git *) must stay"
    );
    assert!(
        after_allow.contains(&"Bash(npm test *)".to_owned()),
        "user's later rule must stay"
    );
    assert!(
        !after_allow.contains(&"Bash(rusterm *)".to_owned()),
        "Rusterm's old Bash(rusterm *) must be removed"
    );
    assert!(strs(&after["permissions"]["ask"]).contains(&"Bash(rm *)".to_owned()));
    assert_eq!(strs(&after["permissions"]["deny"]), vec!["Bash(sudo *)"]);

    // Undo keeps user's rules, deny, and ask, and removes Rusterm's rules.
    let undo = Options {
        agent: Some(Agent::Claude),
        mode: Mode::Undo,
        dry_run: false,
        json: false,
        verbose: false,
    };
    let (ucode, uout, uerr) = run_cmd(&undo, &env, "y\n");
    assert_eq!(ucode, 0, "out={uout}\nerr={uerr}");
    let undone = read_json(&claude_path(&env));
    let undone_allow = strs(&undone["permissions"]["allow"]);
    assert!(undone_allow.contains(&"Bash(git *)".to_owned()));
    assert!(undone_allow.contains(&"Bash(npm test *)".to_owned()));
    assert!(!undone_allow.contains(&"Bash(git diff *)".to_owned()));
    assert_eq!(strs(&undone["permissions"]["deny"]), vec!["Bash(sudo *)"]);
    assert!(strs(&undone["permissions"]["ask"]).contains(&"Bash(rm *)".to_owned()));
}

#[test]
fn upgrade_error_in_second_file_keeps_other_files_and_record_consistent() {
    let root = fresh_root("upgrade-mid-fail");
    let env = load_546_home(&root);

    // Corrupt the second file (agy) so it fails while claude and codex upgrade.
    let bad_agy = "{not json";
    fs::write(agy_path(&env), bad_agy).unwrap();

    let (code, _out, err) = run_cmd(&apply_opts(), &env, "y\n");
    assert_eq!(code, 1, "failed second file must exit 1; err={err}");
    assert_eq!(fs::read_to_string(agy_path(&env)).unwrap(), bad_agy);

    let sorted = |mut v: Vec<String>| {
        v.sort();
        v
    };
    let claude = read_json(&claude_path(&env));
    assert_eq!(
        sorted(strs(&claude["permissions"]["allow"])),
        sorted(claude_allow_rules())
    );
    let codex_after: Vec<String> = fs::read_to_string(codex_path(&env))
        .unwrap()
        .lines()
        .filter(|l| l.starts_with("prefix_rule("))
        .map(str::to_owned)
        .collect();
    let codex_want: Vec<String> = codex_rules_text()
        .lines()
        .filter(|l| l.starts_with("prefix_rule("))
        .map(str::to_owned)
        .collect();
    assert_eq!(sorted(codex_after), sorted(codex_want));

    // Manifest still records agy's old entries untouched while claude & codex are updated.
    let manifest = read_json(&env.home.join(".rusterm/setup-permission.json"));
    assert!(manifest["entries"]["agy"]["added_allow"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v.as_str() == Some("command(git)")));
    assert!(!manifest["entries"]["claude"]["added_allow"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v.as_str() == Some("Bash(rusterm *)")));
}

#[test]
fn check_reports_plain_words_wider_rules_json_verbose_and_exit_codes_without_writing() {
    let root = fresh_root("check-578");
    let env = make_env(&root, &["claude", "agy", "codex"]);

    // 1. Missing -> exit 1, writes nothing.
    let check_opts = parse(&["permission".to_owned(), "--check".to_owned()]).unwrap();
    let (code_missing, out_missing, _err) = run_cmd(&check_opts, &env, "");
    assert_eq!(code_missing, 1);
    assert!(
        out_missing.to_lowercase().contains("without asking"),
        "missing plain-word section in: {out_missing}"
    );
    assert!(
        out_missing.to_lowercase().contains("asks first"),
        "missing asks-first section in: {out_missing}"
    );
    assert!(!claude_path(&env).exists());

    // 2. Old #546 home -> exit 1.
    let old_root = fresh_root("check-578-old");
    let old_env = load_546_home(&old_root);
    let (code_old, out_old, _) = run_cmd(&check_opts, &old_env, "");
    assert_eq!(code_old, 1, "old #546 file must exit 1: {out_old}");
    assert!(
        out_old.to_lowercase().contains("old") || out_old.to_lowercase().contains("remove"),
        "check on old file must say it is old/would remove: {out_old}"
    );

    // 3. Complete -> exit 0.
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);
    let (code_ok, out_ok, _) = run_cmd(&check_opts, &env, "");
    assert_eq!(code_ok, 0, "complete file must exit 0: {out_ok}");
    assert!(out_ok.to_lowercase().contains("without asking"));
    assert!(out_ok.to_lowercase().contains("asks first"));
    assert!(out_ok.to_lowercase().contains("allow more"));

    // 4. Complete + own wider rule (e.g. Bash(gh *)) -> exit 0;
    //    default text shows count ONLY (hides raw rule string);
    //    --verbose and --json show the rule string.
    let mut claude = read_json(&claude_path(&env));
    claude["permissions"]["allow"]
        .as_array_mut()
        .unwrap()
        .push(Value::String("Bash(gh *)".to_owned()));
    let before_bytes = serde_json::to_string_pretty(&claude).unwrap();
    fs::write(claude_path(&env), &before_bytes).unwrap();

    let (code_wider, out_wider, _) = run_cmd(&check_opts, &env, "");
    assert_eq!(
        code_wider, 0,
        "own wider rule must NOT change exit code: {out_wider}"
    );
    assert!(
        out_wider.contains('1'),
        "check must report count of wider rules: {out_wider}"
    );
    assert!(
        !out_wider.contains("Bash(gh *)"),
        "non-verbose --check must hide raw rule text: {out_wider}"
    );

    let verbose_opts = parse(&[
        "permission".to_owned(),
        "--check".to_owned(),
        "--verbose".to_owned(),
    ])
    .unwrap();
    let (code_v, out_v, _) = run_cmd(&verbose_opts, &env, "");
    assert_eq!(code_v, 0);
    assert!(
        out_v.contains("Bash(gh *)"),
        "--verbose must show wider rule: {out_v}"
    );

    let json_opts = parse(&[
        "permission".to_owned(),
        "--check".to_owned(),
        "--json".to_owned(),
    ])
    .unwrap();
    let (code_j, out_j, _) = run_cmd(&json_opts, &env, "");
    assert_eq!(code_j, 0);
    let parsed: Value = serde_json::from_str(&out_j).unwrap();
    let claude_entry = parsed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["agent"] == "claude")
        .unwrap();
    assert_eq!(claude_entry["wider_count"], 1);
    assert!(claude_entry["wider_rules"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r.as_str() == Some("Bash(gh *)")));
    assert_eq!(fs::read_to_string(claude_path(&env)).unwrap(), before_bytes);
}

#[test]
fn upgrade_with_two_codex_homes_upgrades_and_undoes_both() {
    let root = fresh_root("upgrade-two-codex");
    let mut env = load_546_home(&root);
    let codex_a = env.codex_home.clone();
    let codex_b = root.join("codex-b");

    // Copy the #546 fixture into a second CODEX_HOME and record it in the unversioned manifest.
    fs::create_dir_all(codex_b.join("rules")).unwrap();
    let fx = fixture_dir_546();
    fs::copy(
        fx.join("codex_rusterm.rules"),
        codex_b.join("rules/rusterm.rules"),
    )
    .unwrap();
    let manifest_path = env.home.join(".rusterm/setup-permission.json");
    let mut manifest = read_json(&manifest_path);
    let mut entry_b = manifest["entries"]["codex"].clone();
    let path_b = codex_b.join("rules/rusterm.rules");
    entry_b["path"] = Value::String(path_b.to_string_lossy().into_owned());
    entry_b["base_dir"] = Value::String(codex_b.to_string_lossy().into_owned());
    let key_b = format!("codex:{}", path_b.to_string_lossy());
    manifest["entries"][key_b] = entry_b;
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    // Upgrade codex_a then codex_b.
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);
    env.codex_home = codex_b.clone();
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);

    let sorted = |mut v: Vec<String>| {
        v.sort();
        v
    };
    let codex_want: Vec<String> = codex_rules_text()
        .lines()
        .filter(|l| l.starts_with("prefix_rule("))
        .map(str::to_owned)
        .collect();
    for dir in [&codex_a, &codex_b] {
        let got: Vec<String> = fs::read_to_string(dir.join("rules/rusterm.rules"))
            .unwrap()
            .lines()
            .filter(|l| l.starts_with("prefix_rule("))
            .map(str::to_owned)
            .collect();
        assert_eq!(sorted(got), sorted(codex_want.clone()));
    }

    // Undo removes both files and clears manifest.
    let undo = Options {
        agent: None,
        mode: Mode::Undo,
        dry_run: false,
        json: false,
        verbose: false,
    };
    assert_eq!(run_cmd(&undo, &env, "y\n").0, 0);
    assert!(!codex_a.join("rules/rusterm.rules").exists());
    assert!(!codex_b.join("rules/rusterm.rules").exists());
    assert!(!manifest_path.exists());
}

// --- Review 1 regressions (#584) ---

#[test]
fn review_p1_corrupt_manifest_fails_check_and_manifest_change_during_confirm_stops_apply() {
    // 1. Complete files + corrupt manifest -> --check must exit 1 and write nothing.
    let root = fresh_root("rev1-p1-corrupt-manifest");
    let env = make_env(&root, &["claude", "agy", "codex"]);
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);

    let manifest_path = env.home.join(".rusterm/setup-permission.json");
    let bad_manifest = "{not valid json";
    fs::write(&manifest_path, bad_manifest).unwrap();

    let check = Options {
        agent: None,
        mode: Mode::Check,
        dry_run: false,
        json: false,
        verbose: false,
    };
    let (code, _out, err) = run_cmd(&check, &env, "");
    assert_eq!(code, 1, "corrupt manifest must fail --check: err={err}");
    assert_eq!(fs::read_to_string(&manifest_path).unwrap(), bad_manifest);

    // 2. Manifest changed while waiting for confirmation -> apply must exit 1,
    //    leave settings untouched, and preserve the concurrent manifest edit.
    let root2 = fresh_root("rev1-p1-manifest-race");
    let env2 = load_546_home(&root2);
    let claude_before = fs::read_to_string(claude_path(&env2)).unwrap();
    let manifest_path2 = env2.home.join(".rusterm/setup-permission.json");
    let mut edited_manifest = read_json(&manifest_path2);
    edited_manifest["entries"]["claude"]["added_allow"]
        .as_array_mut()
        .unwrap()
        .retain(|v| v.as_str() != Some("Bash(rusterm *)"));
    let edited_bytes = serde_json::to_string_pretty(&edited_manifest).unwrap();

    let target = manifest_path2.clone();
    let mut input = MutatingInput {
        answer: Cursor::new(b"y\n".to_vec()),
        hook: Some(|| {
            fs::write(&target, &edited_bytes).unwrap();
        }),
    };
    let (mut out, mut err2) = (Vec::new(), Vec::new());
    let code2 = run(&apply_opts(), &env2, &mut input, &mut out, &mut err2);
    assert_eq!(
        code2,
        1,
        "manifest change during confirm must fail apply: err={}",
        String::from_utf8_lossy(&err2)
    );
    assert_eq!(
        fs::read_to_string(claude_path(&env2)).unwrap(),
        claude_before,
        "settings file must not be changed when manifest changed during confirm"
    );
    assert_eq!(
        fs::read_to_string(&manifest_path2).unwrap(),
        edited_bytes,
        "concurrent manifest change must not be overwritten"
    );
}

#[test]
fn review_p2_upgrade_removes_only_recorded_count_of_duplicate_rules() {
    let root = fresh_root("rev1-p2-dup-count");
    let env = load_546_home(&root);

    // Claude: #546 recorded 1 copy of `Bash(rusterm *)`; user adds a 2nd copy.
    let mut claude = read_json(&claude_path(&env));
    claude["permissions"]["allow"]
        .as_array_mut()
        .unwrap()
        .push(Value::String("Bash(rusterm *)".to_owned()));
    fs::write(
        claude_path(&env),
        serde_json::to_string_pretty(&claude).unwrap(),
    )
    .unwrap();

    // Codex: #546 recorded 1 copy of `prefix_rule(pattern = ["git"], decision = "allow")`;
    // user adds a 2nd identical copy.
    let mut codex = fs::read_to_string(codex_path(&env)).unwrap();
    codex.push_str("prefix_rule(pattern = [\"git\"], decision = \"allow\")\n");
    fs::write(codex_path(&env), codex).unwrap();

    let (code, out, err) = run_cmd(&apply_opts(), &env, "y\n");
    assert_eq!(code, 0, "out={out}\nerr={err}");

    let claude_after = strs(&read_json(&claude_path(&env))["permissions"]["allow"]);
    let rusterm_count = claude_after
        .iter()
        .filter(|r| r.as_str() == "Bash(rusterm *)")
        .count();
    assert_eq!(
        rusterm_count, 1,
        "upgrade must remove only the 1 recorded copy of Bash(rusterm *), keeping user's duplicate"
    );

    let codex_after = fs::read_to_string(codex_path(&env)).unwrap();
    let git_count = codex_after
        .lines()
        .filter(|l| l.trim() == "prefix_rule(pattern = [\"git\"], decision = \"allow\")")
        .count();
    assert_eq!(
        git_count, 1,
        "upgrade must remove only the 1 recorded copy of git allow rule, keeping user's duplicate"
    );

    // Subsequent undo must also keep the user's duplicate copies.
    let undo = Options {
        agent: None,
        mode: Mode::Undo,
        dry_run: false,
        json: false,
        verbose: false,
    };
    let (ucode, uout, uerr) = run_cmd(&undo, &env, "y\n");
    assert_eq!(ucode, 0, "out={uout}\nerr={uerr}");
    let claude_undone = strs(&read_json(&claude_path(&env))["permissions"]["allow"]);
    assert_eq!(
        claude_undone
            .iter()
            .filter(|r| r.as_str() == "Bash(rusterm *)")
            .count(),
        1
    );
    let codex_undone = fs::read_to_string(codex_path(&env)).unwrap();
    assert_eq!(
        codex_undone
            .lines()
            .filter(|l| l.trim() == "prefix_rule(pattern = [\"git\"], decision = \"allow\")")
            .count(),
        1
    );
}

#[test]
fn review_p2_apply_cleans_dropped_old_manifest_entry_without_touching_matching_settings() {
    let root = fresh_root("rev1-p2-clean-record");
    let env = make_env(&root, &["claude"]);
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);

    // Settings already match #578 completely, but manifest still holds a stale
    // old #546 rule (`Bash(rusterm *)`) that the user removed earlier.
    let manifest_path = env.home.join(".rusterm/setup-permission.json");
    let mut manifest = read_json(&manifest_path);
    manifest["version"] = serde_json::json!(1);
    manifest["entries"]["claude"]["added_allow"]
        .as_array_mut()
        .unwrap()
        .push(Value::String("Bash(rusterm *)".to_owned()));
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let settings_before = fs::read_to_string(claude_path(&env)).unwrap();
    let (code, out, err) = run_cmd(&apply_opts(), &env, "y\n");
    assert_eq!(code, 0, "out={out}\nerr={err}");

    // Settings file untouched (no backup created either).
    assert_eq!(
        fs::read_to_string(claude_path(&env)).unwrap(),
        settings_before
    );
    let backups: Vec<_> = fs::read_dir(claude_path(&env).parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains("bak"))
        .collect();
    assert!(backups.is_empty(), "record-only cleanup must not create a backup");

    // Stale old rule is gone from manifest.
    let manifest_after = read_json(&manifest_path);
    assert!(
        !manifest_after["entries"]["claude"]["added_allow"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some("Bash(rusterm *)")),
        "dropped old rule must be cleaned from manifest: {manifest_after}"
    );
    assert_eq!(manifest_after["version"], 2);

    // User later adds `Bash(rusterm *)` themselves -> next apply and undo keep it!
    let mut claude = read_json(&claude_path(&env));
    claude["permissions"]["allow"]
        .as_array_mut()
        .unwrap()
        .push(Value::String("Bash(rusterm *)".to_owned()));
    fs::write(
        claude_path(&env),
        serde_json::to_string_pretty(&claude).unwrap(),
    )
    .unwrap();
    assert_eq!(run_cmd(&apply_opts(), &env, "n\n").0, 0);
    let after_recheck = strs(&read_json(&claude_path(&env))["permissions"]["allow"]);
    assert!(after_recheck.contains(&"Bash(rusterm *)".to_owned()));
}

#[test]
fn review_p2_check_counts_explicitly_left_out_commands_as_wider_without_changing_exit_code() {
    let root = fresh_root("rev1-p2-left-out");
    let env = make_env(&root, &["agy"]);
    assert_eq!(run_cmd(&apply_opts(), &env, "y\n").0, 0);

    let mut agy = read_json(&agy_path(&env));
    agy["permissions"]["allow"]
        .as_array_mut()
        .unwrap()
        .push(Value::String("command(git switch)".to_owned()));
    let before = serde_json::to_string_pretty(&agy).unwrap();
    fs::write(agy_path(&env), &before).unwrap();

    let check = Options {
        agent: Some(Agent::Agy),
        mode: Mode::Check,
        dry_run: false,
        json: false,
        verbose: false,
    };
    let (code, out, err) = run_cmd(&check, &env, "");
    assert_eq!(code, 0, "out={out}\nerr={err}");
    assert!(
        out.contains("own rules that allow more: 1"),
        "expected left-out command(git switch) to be counted: {out}"
    );
    assert!(
        !out.contains("command(git switch)"),
        "non-verbose --check must hide raw rule text: {out}"
    );

    let check_v = Options {
        verbose: true,
        ..check.clone()
    };
    let (cv, ov, _) = run_cmd(&check_v, &env, "");
    assert_eq!(cv, 0);
    assert!(ov.contains("command(git switch)"), "verbose={ov}");

    let check_j = Options {
        json: true,
        ..check
    };
    let (cj, oj, _) = run_cmd(&check_j, &env, "");
    assert_eq!(cj, 0);
    let parsed: Value = serde_json::from_str(&oj).unwrap();
    let agy_entry = &parsed["agents"][0];
    assert_eq!(agy_entry["wider_count"], 1);
    assert_eq!(
        agy_entry["wider_rules"][0].as_str(),
        Some("command(git switch)")
    );
    assert_eq!(fs::read_to_string(agy_path(&env)).unwrap(), before);
}

#[test]
fn review_p2_upgrade_keeps_existing_codex_update_and_upgrade_lines_unchanged() {
    let root = fresh_root("rev1-p2-codex-lines");
    let env = load_546_home(&root);

    let (code, out, err) = run_cmd(&apply_opts(), &env, "y\n");
    assert_eq!(code, 0, "out={out}\nerr={err}");
    // In #546 fixtures with complete reasons, rusterm update/upgrade must NOT
    // be removed and re-added during upgrade.
    let dry_root = fresh_root("rev1-p2-codex-lines-dry");
    let dry_env = load_546_home(&dry_root);
    let dry_opts = Options {
        agent: Some(Agent::Codex),
        mode: Mode::Apply,
        dry_run: true,
        json: true,
        verbose: false,
    };
    let (dc, do_out, de) = run_cmd(&dry_opts, &dry_env, "");
    assert_eq!(dc, 0, "err={de}");
    let parsed: Value = serde_json::from_str(&do_out).unwrap();
    let codex_entry = &parsed["agents"][0];
    let removed = codex_entry["removed_rules"].as_array().unwrap();
    let added = codex_entry["added_rules"].as_array().unwrap();
    assert!(
        !removed
            .iter()
            .any(|v| v.as_str().unwrap().contains("\"rusterm\", \"update\"")),
        "rusterm update must not be needlessly removed: {removed:?}"
    );
    assert!(
        !added
            .iter()
            .any(|v| v.as_str().unwrap().contains("\"rusterm\", \"upgrade\"")),
        "rusterm upgrade must not be needlessly re-added: {added:?}"
    );
}
