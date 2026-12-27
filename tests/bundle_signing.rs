//! Signing of `Rusterm.app` and `rush` by `scripts/bundle-app.sh`.
//!
//! No real certificate is used and no keychain is changed. Each test puts a
//! stub `security` and a stub `codesign` first on `PATH`. The stubs log every
//! call, one argument per line, and `security find-identity` prints the list
//! of identities that the test writes. The script runs with `--print-sign-identity`
//! or `--sign-only`, which never build.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_IDENTITY: &str = "Rusterm Local Signing";
/// The default until 0.9.1 (#458). It can still be in a keychain.
const FORMER_IDENTITY: &str = "Hangar Local Signing";
const IDENTITY_KEY: &str = "RUSTERM_SIGN_IDENTITY";

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn script_path() -> PathBuf {
    repo_root().join("scripts/bundle-app.sh")
}

/// A temporary folder, removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after 1970")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rusterm-signing-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create scratch folder");
        Scratch(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Stub `security` and `codesign` in `dir`, plus the log file and the
/// identity list that the stubs read.
struct Stubs {
    bin: PathBuf,
    log: PathBuf,
    identities: PathBuf,
}

impl Stubs {
    fn new(dir: &Path) -> Self {
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).expect("create stub folder");
        let log = dir.join("calls.log");
        let identities = dir.join("identities.txt");

        // find-identity prints the identities file. An empty file means no identity.
        write_executable(
            &bin.join("security"),
            r#"#!/bin/bash
{ echo "CALL security"; printf '%s\n' "$@"; } >> "$STUB_LOG"
if [ "$1" = "find-identity" ]; then
    if [ -f "$STUB_IDENTITIES" ]; then cat "$STUB_IDENTITIES"; fi
    echo "     0 valid identities found"
fi
exit 0
"#,
        );
        write_executable(
            &bin.join("codesign"),
            r#"#!/bin/bash
{ echo "CALL codesign"; printf '%s\n' "$@"; } >> "$STUB_LOG"
exit 0
"#,
        );
        Stubs {
            bin,
            log,
            identities,
        }
    }

    /// Makes the stub keychain list `names` as valid code-signing identities.
    fn set_identities(&self, names: &[&str]) {
        let mut text = String::new();
        for (i, name) in names.iter().enumerate() {
            text.push_str(&format!(
                "  {})  0123456789ABCDEF{i:04} \"{name}\"\n",
                i + 1
            ));
        }
        text.push_str(&format!("     {} valid identities found\n", names.len()));
        fs::write(&self.identities, text).expect("write identities");
    }

    /// The calls made to the stubs, in order. Each call is its program name and arguments.
    fn calls(&self) -> Vec<Vec<String>> {
        let text = fs::read_to_string(&self.log).unwrap_or_default();
        let mut calls: Vec<Vec<String>> = Vec::new();
        for line in text.lines() {
            if let Some(name) = line.strip_prefix("CALL ") {
                calls.push(vec![name.to_string()]);
            } else if let Some(call) = calls.last_mut() {
                call.push(line.to_string());
            }
        }
        calls
    }

    fn codesign_calls(&self) -> Vec<Vec<String>> {
        self.calls()
            .into_iter()
            .filter(|call| call[0] == "codesign")
            .map(|call| call[1..].to_vec())
            .collect()
    }
}

fn write_executable(path: &Path, text: &str) {
    fs::write(path, text).expect("write stub");
    let mut perms = fs::metadata(path).expect("stat stub").permissions();
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).expect("chmod stub");
}

/// Runs the script with `args` and the stubs first on `PATH`. The signing
/// override is removed from the environment first.
fn run_script(stubs: &Stubs, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let path = format!(
        "{}:{}",
        stubs.bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = Command::new("bash");
    cmd.arg(script_path())
        .args(args)
        .env("PATH", path)
        .env("STUB_LOG", &stubs.log)
        .env("STUB_IDENTITIES", &stubs.identities)
        .env_remove(IDENTITY_KEY);
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.output().expect("run bundle-app.sh")
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("utf-8 stdout")
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("utf-8 stderr")
}

/// `--print-sign-identity` and return its trimmed stdout.
fn print_identity(stubs: &Stubs, extra_env: &[(&str, &str)]) -> String {
    let output = run_script(stubs, &["--print-sign-identity"], extra_env);
    assert!(
        output.status.success(),
        "--print-sign-identity failed:\n{}",
        stderr_text(&output)
    );
    stdout_text(&output).trim().to_string()
}

#[test]
fn print_sign_identity_prints_the_default_identity_when_present() {
    let root = Scratch::new("default");
    let stubs = Stubs::new(&root.0);
    stubs.set_identities(&[DEFAULT_IDENTITY]);

    assert_eq!(print_identity(&stubs, &[]), DEFAULT_IDENTITY);
}

#[test]
fn print_sign_identity_only_looks_the_identity_up() {
    let root = Scratch::new("lookup");
    let stubs = Stubs::new(&root.0);
    stubs.set_identities(&[DEFAULT_IDENTITY]);

    print_identity(&stubs, &[]);

    let calls = stubs.calls();
    assert_eq!(
        calls,
        vec![vec![
            "security".to_string(),
            "find-identity".to_string(),
            "-v".to_string(),
            "-p".to_string(),
            "codesigning".to_string(),
        ],],
        "printing the identity must only run the keychain lookup"
    );
}

#[test]
fn environment_override_is_printed_when_it_is_in_the_keychain() {
    let root = Scratch::new("override");
    let stubs = Stubs::new(&root.0);
    stubs.set_identities(&[DEFAULT_IDENTITY, "Other Local Signing"]);

    assert_eq!(
        print_identity(&stubs, &[(IDENTITY_KEY, "Other Local Signing")]),
        "Other Local Signing"
    );
}

#[test]
fn environment_override_that_is_missing_falls_back_and_names_it_in_the_warning() {
    let root = Scratch::new("override-missing");
    let stubs = Stubs::new(&root.0);
    stubs.set_identities(&[DEFAULT_IDENTITY]);

    let output = run_script(
        &stubs,
        &["--print-sign-identity"],
        &[(IDENTITY_KEY, "Other Local Signing")],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    assert_eq!(stdout_text(&output).trim(), "adhoc");
    assert!(
        stderr_text(&output).contains("Other Local Signing"),
        "warning does not name the override:\n{}",
        stderr_text(&output)
    );
}

#[test]
fn without_the_identity_it_prints_adhoc_and_one_warning() {
    let root = Scratch::new("fallback");
    let stubs = Stubs::new(&root.0);
    stubs.set_identities(&[]);

    let output = run_script(&stubs, &["--print-sign-identity"], &[]);
    assert!(output.status.success(), "{}", stderr_text(&output));
    assert_eq!(stdout_text(&output).trim(), "adhoc");

    let warning = stderr_text(&output);
    assert!(
        warning.contains("warning:"),
        "no warning in stderr:\n{warning}"
    );
    assert!(
        warning.contains(DEFAULT_IDENTITY),
        "warning does not name the identity:\n{warning}"
    );
    assert!(
        warning.contains("create-signing-identity.sh"),
        "warning does not say how to create the identity:\n{warning}"
    );
    assert_eq!(
        warning.matches("warning:").count(),
        1,
        "expected one warning line:\n{warning}"
    );
}

/// The old certificate is never used by itself: the warning says that the name
/// has changed, how to create the new identity and how to keep the old one.
#[test]
fn with_only_the_former_identity_it_signs_adhoc_and_says_that_the_name_changed() {
    let root = Scratch::new("former");
    let stubs = Stubs::new(&root.0);
    stubs.set_identities(&[FORMER_IDENTITY]);
    let target = make_target(&root.0);
    let target_arg = target.to_str().expect("utf-8 path");

    assert_eq!(print_identity(&stubs, &[]), "adhoc");
    let output = run_script(&stubs, &["--sign-only", target_arg], &[]);
    assert!(output.status.success(), "{}", stderr_text(&output));

    let warning = stderr_text(&output);
    for words in [
        DEFAULT_IDENTITY,
        FORMER_IDENTITY,
        "has a new name",
        "create-signing-identity.sh",
        IDENTITY_KEY,
    ] {
        assert!(warning.contains(words), "no {words:?} in:\n{warning}");
    }
    assert_eq!(warning.matches("warning:").count(), 1, "{warning}");
    let calls = stubs.codesign_calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0][3], "-", "not ad hoc: {calls:?}");
}

#[test]
fn the_former_identity_is_used_when_it_is_named() {
    let root = Scratch::new("former-named");
    let stubs = Stubs::new(&root.0);
    stubs.set_identities(&[FORMER_IDENTITY]);

    assert_eq!(
        print_identity(&stubs, &[(IDENTITY_KEY, FORMER_IDENTITY)]),
        FORMER_IDENTITY
    );
}

#[test]
fn printing_the_identity_never_calls_codesign() {
    let root = Scratch::new("no-codesign");
    let stubs = Stubs::new(&root.0);
    stubs.set_identities(&[DEFAULT_IDENTITY]);

    print_identity(&stubs, &[]);

    assert!(
        stubs.codesign_calls().is_empty(),
        "printing the identity signed something"
    );
}

/// A file to sign in place of an app bundle or binary.
fn make_target(root: &Path) -> PathBuf {
    let target = root.join("Rusterm.app");
    fs::write(&target, b"not a real binary").expect("write target");
    target
}

#[test]
fn sign_uses_the_identity_and_never_adhoc_when_the_identity_exists() {
    let root = Scratch::new("sign-identity");
    let stubs = Stubs::new(&root.0);
    stubs.set_identities(&[DEFAULT_IDENTITY]);
    let target = make_target(&root.0);
    let target_arg = target.to_str().expect("utf-8 path");

    let output = run_script(&stubs, &["--sign-only", target_arg], &[]);
    assert!(output.status.success(), "{}", stderr_text(&output));

    let calls = stubs.codesign_calls();
    assert_eq!(calls.len(), 1, "expected one codesign call, got {calls:?}");
    let args = &calls[0];
    assert_eq!(
        args,
        &[
            "--force".to_string(),
            "--deep".to_string(),
            "--sign".to_string(),
            DEFAULT_IDENTITY.to_string(),
            target_arg.to_string(),
        ],
        "codesign was not called with the identity"
    );
    assert!(
        !args.iter().any(|arg| arg == "-"),
        "codesign was called ad hoc (-) although the identity exists: {args:?}"
    );
    assert!(
        stderr_text(&output).is_empty(),
        "no warning expected when the identity exists:\n{}",
        stderr_text(&output)
    );
}

#[test]
fn sign_falls_back_to_adhoc_with_the_warning_when_the_identity_is_missing() {
    let root = Scratch::new("sign-adhoc");
    let stubs = Stubs::new(&root.0);
    stubs.set_identities(&[]);
    let target = make_target(&root.0);
    let target_arg = target.to_str().expect("utf-8 path");

    let output = run_script(&stubs, &["--sign-only", target_arg], &[]);
    assert!(output.status.success(), "{}", stderr_text(&output));
    assert!(stderr_text(&output).contains("warning:"));

    let calls = stubs.codesign_calls();
    assert_eq!(calls.len(), 1, "expected one codesign call, got {calls:?}");
    assert_eq!(
        calls[0],
        [
            "--force".to_string(),
            "--deep".to_string(),
            "--sign".to_string(),
            "-".to_string(),
            target_arg.to_string(),
        ]
    );
}

#[test]
fn sign_rejects_a_missing_path_without_calling_codesign() {
    let root = Scratch::new("sign-missing");
    let stubs = Stubs::new(&root.0);
    stubs.set_identities(&[DEFAULT_IDENTITY]);
    let missing = root.0.join("missing.app");

    let output = run_script(
        &stubs,
        &["--sign-only", missing.to_str().expect("utf-8 path")],
        &[],
    );
    assert!(!output.status.success(), "a missing path was accepted");
    assert!(stubs.codesign_calls().is_empty());
}

#[test]
fn help_lists_the_signing_options() {
    let root = Scratch::new("help");
    let stubs = Stubs::new(&root.0);

    let output = run_script(&stubs, &["-h"], &[]);
    assert!(output.status.success(), "{}", stderr_text(&output));
    let text = stdout_text(&output);
    for option in ["--print-sign-identity", "--sign-only", IDENTITY_KEY] {
        assert!(text.contains(option), "usage misses {option}:\n{text}");
    }
}

#[test]
fn sign_passes_a_fixed_identifier_to_codesign_when_given() {
    let root = Scratch::new("identifier");
    let stubs = Stubs::new(&root.0);
    stubs.set_identities(&[DEFAULT_IDENTITY]);
    let target = make_target(&root.0);
    let target_arg = target.to_str().expect("utf-8 path");

    let output = run_script(
        &stubs,
        &[
            "--sign-only",
            target_arg,
            "--identifier",
            "com.faberline.rush",
        ],
        &[],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));

    let calls = stubs.codesign_calls();
    assert_eq!(calls.len(), 1, "expected one codesign call, got {calls:?}");
    assert_eq!(
        calls[0],
        [
            "--force".to_string(),
            "--deep".to_string(),
            "--identifier".to_string(),
            "com.faberline.rush".to_string(),
            "--sign".to_string(),
            DEFAULT_IDENTITY.to_string(),
            target_arg.to_string(),
        ]
    );
}

#[test]
fn sign_without_identifier_leaves_codesign_its_default() {
    let root = Scratch::new("no-identifier");
    let stubs = Stubs::new(&root.0);
    stubs.set_identities(&[DEFAULT_IDENTITY]);
    let target = make_target(&root.0);

    let output = run_script(
        &stubs,
        &["--sign-only", target.to_str().expect("utf-8 path")],
        &[],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    assert!(
        !stubs.codesign_calls()[0]
            .iter()
            .any(|arg| arg == "--identifier"),
        "an identifier was passed without --identifier"
    );
}
