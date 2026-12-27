//! `scripts/create-signing-identity.sh`: the one-time setup of the signing identity.
//!
//! Stub `security` and `openssl` (and a stub for an alternative `openssl`) are put first
//! on `PATH`. `HOME` is a scratch folder, so the real login keychain is never touched.
//! No certificate is created. The stubs keep their state in files in the scratch folder:
//! the identities that `find-identity -v` lists, the certificates that `find-certificate`
//! prints, and whether `add-trusted-cert` succeeds.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn script_path(file: &str) -> PathBuf {
    repo_root().join("scripts").join(file)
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
            "rusterm-setup-{tag}-{}-{nanos}",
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

fn write_executable(path: &Path, text: &str) {
    fs::write(path, text).expect("write stub");
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path).expect("stat stub").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).expect("chmod stub");
}

/// Stub tools in `bin`, the call log and the state files in `dir`.
struct Stubs {
    dir: PathBuf,
    bin: PathBuf,
    log: PathBuf,
    identities: PathBuf,
    certs: PathBuf,
}

impl Stubs {
    fn new(dir: &Path) -> Self {
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).expect("create stub folder");
        let stubs = Stubs {
            dir: dir.to_path_buf(),
            bin: bin.clone(),
            log: dir.join("calls.log"),
            identities: dir.join("identities.txt"),
            certs: dir.join("certs.pem"),
        };

        // security: find-identity -v lists the identities file; find-certificate prints the
        // certificates file (exit 44 when there is none, as the real tool does); import stores
        // one certificate; add-trusted-cert succeeds or fails as STUB_TRUST says, and on success
        // makes the identity valid.
        write_executable(
            &bin.join("security"),
            r#"#!/bin/bash
{ echo "CALL security"; printf '%s\n' "$@"; } >> "$STUB_LOG"
case "$1" in
    find-identity)
        if [ -f "$STUB_IDENTITIES" ]; then cat "$STUB_IDENTITIES"; fi
        exit 0 ;;
    find-certificate)
        if [ -s "$STUB_CERTS" ]; then cat "$STUB_CERTS"; exit 0; fi
        exit 44 ;;
    import)
        printf -- '-----BEGIN CERTIFICATE-----\nstub\n-----END CERTIFICATE-----\n' > "$STUB_CERTS"
        exit 0 ;;
    add-trusted-cert)
        [ -f "${@: -1}" ] || exit 1
        if [ "$STUB_TRUST" = "ok" ]; then
            echo '  1) 0123456789ABCDEF "Rusterm Local Signing"' >> "$STUB_IDENTITIES"
            exit 0
        fi
        exit 1 ;;
esac
exit 0
"#,
        );

        // openssl: rand prints a value; req and pkcs12 create their -keyout and -out files.
        let openssl = r#"#!/bin/bash
{ echo "CALL $(basename "$0")"; printf '%s\n' "$@"; } >> "$STUB_LOG"
if [ "$1" = "rand" ]; then echo 00112233445566778899aabbccddeeff; exit 0; fi
prev=""
for arg in "$@"; do
    case "$prev" in
        -keyout|-out) printf 'stub\n' > "$arg" ;;
    esac
    prev="$arg"
done
exit 0
"#;
        write_executable(&bin.join("openssl"), openssl);
        write_executable(&bin.join("openssl-alt"), openssl);
        stubs
    }

    fn set_identities(&self, valid: bool) {
        if valid {
            fs::write(
                &self.identities,
                "  1) 0123456789ABCDEF \"Rusterm Local Signing\"\n",
            )
            .expect("write identities");
        }
    }

    /// Puts `count` certificates named `NAME` in the stub keychain.
    fn set_certs(&self, count: usize) {
        let mut text = String::new();
        for _ in 0..count {
            text.push_str("-----BEGIN CERTIFICATE-----\nstub\n-----END CERTIFICATE-----\n");
        }
        fs::write(&self.certs, text).expect("write certs");
    }

    fn calls(&self) -> Vec<(String, Vec<String>)> {
        let text = fs::read_to_string(&self.log).unwrap_or_default();
        let mut calls: Vec<(String, Vec<String>)> = Vec::new();
        for line in text.lines() {
            if let Some(name) = line.strip_prefix("CALL ") {
                calls.push((name.to_string(), Vec::new()));
            } else if let Some(call) = calls.last_mut() {
                call.1.push(line.to_string());
            }
        }
        calls
    }

    fn calls_to(&self, program: &str) -> Vec<Vec<String>> {
        self.calls()
            .into_iter()
            .filter(|(name, _)| name == program)
            .map(|(_, args)| args)
            .collect()
    }

    fn count(&self, program: &str, first_arg: &str) -> usize {
        self.calls_to(program)
            .iter()
            .filter(|args| args.first().map(String::as_str) == Some(first_arg))
            .count()
    }
}

/// Runs the setup script with the stubs first on `PATH`. `HOME` is the scratch folder.
fn run_setup(stubs: &Stubs, trust: &str, extra_env: &[(&str, &str)]) -> Output {
    let path = format!(
        "{}:{}",
        stubs.bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let home = stubs.dir.join("home");
    fs::create_dir_all(&home).expect("create fake home");
    let mut cmd = Command::new("bash");
    cmd.arg(script_path("create-signing-identity.sh"))
        .env("PATH", path)
        .env("HOME", &home)
        .env("STUB_LOG", &stubs.log)
        .env("STUB_IDENTITIES", &stubs.identities)
        .env("STUB_CERTS", &stubs.certs)
        .env("STUB_TRUST", trust)
        .env_remove("RUSTERM_SIGN_IDENTITY")
        .env_remove("RUSTERM_OPENSSL");
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.output().expect("run create-signing-identity.sh")
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn fresh_setup_imports_once_and_trusts_the_identity() {
    let root = Scratch::new("fresh");
    let stubs = Stubs::new(&root.0);

    let output = run_setup(&stubs, "ok", &[]);
    assert!(output.status.success(), "{}", stderr_text(&output));
    assert_eq!(stubs.count("security", "import"), 1);
    assert_eq!(stubs.count("security", "add-trusted-cert"), 1);
    assert_eq!(stubs.count("openssl", "pkcs12"), 1);
}

#[test]
fn pkcs12_uses_explicit_options_that_macos_import_accepts() {
    let root = Scratch::new("pkcs12");
    let stubs = Stubs::new(&root.0);

    let output = run_setup(&stubs, "ok", &[]);
    assert!(output.status.success(), "{}", stderr_text(&output));

    let pkcs12 = stubs
        .calls_to("openssl")
        .into_iter()
        .find(|args| args.first().map(String::as_str) == Some("pkcs12"))
        .expect("openssl pkcs12 was called");
    for pair in [
        ["-keypbe", "PBE-SHA1-3DES"],
        ["-certpbe", "PBE-SHA1-3DES"],
        ["-macalg", "sha1"],
    ] {
        let found = pkcs12
            .windows(2)
            .any(|window| window[0] == pair[0] && window[1] == pair[1]);
        assert!(
            found,
            "pkcs12 is missing {} {}: {pkcs12:?}",
            pair[0], pair[1]
        );
    }
}

#[test]
fn openssl_is_the_one_on_path_unless_rusterm_openssl_is_set() {
    let root = Scratch::new("openssl-path");
    let stubs = Stubs::new(&root.0);

    let output = run_setup(&stubs, "ok", &[]);
    assert!(output.status.success(), "{}", stderr_text(&output));
    assert!(
        stubs.count("openssl", "req") >= 1,
        "PATH openssl was not used"
    );
    assert!(stubs.calls_to("openssl-alt").is_empty());
}

#[test]
fn rusterm_openssl_overrides_the_openssl_on_path() {
    let root = Scratch::new("openssl-override");
    let stubs = Stubs::new(&root.0);
    let alt = stubs.bin.join("openssl-alt");

    let output = run_setup(
        &stubs,
        "ok",
        &[("RUSTERM_OPENSSL", alt.to_str().expect("utf-8 path"))],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    assert!(stubs.count("openssl-alt", "rand") == 1);
    assert!(
        stubs.calls_to("openssl").is_empty(),
        "PATH openssl was used"
    );
}

#[test]
fn a_valid_identity_is_left_alone() {
    let root = Scratch::new("valid");
    let stubs = Stubs::new(&root.0);
    stubs.set_identities(true);

    let output = run_setup(&stubs, "ok", &[]);
    assert!(output.status.success(), "{}", stderr_text(&output));
    assert!(stubs.calls_to("openssl").is_empty());
    assert_eq!(stubs.count("security", "import"), 0);
    assert_eq!(stubs.count("security", "add-trusted-cert"), 0);
}

#[test]
fn an_untrusted_certificate_is_not_imported_again() {
    let root = Scratch::new("untrusted");
    let stubs = Stubs::new(&root.0);
    stubs.set_certs(1);

    let output = run_setup(&stubs, "ok", &[]);
    assert!(output.status.success(), "{}", stderr_text(&output));
    assert!(stubs.calls_to("openssl").is_empty(), "a new key was made");
    assert_eq!(stubs.count("security", "import"), 0, "imported a duplicate");
    assert_eq!(
        stubs.count("security", "add-trusted-cert"),
        1,
        "the trust step was not repeated"
    );
}

#[test]
fn a_cancelled_trust_step_does_not_duplicate_on_rerun() {
    let root = Scratch::new("cancelled");
    let stubs = Stubs::new(&root.0);

    let first = run_setup(&stubs, "fail", &[]);
    assert!(
        !first.status.success(),
        "a failed trust step was reported as success"
    );
    assert_eq!(stubs.count("security", "import"), 1);

    let second = run_setup(&stubs, "ok", &[]);
    assert!(second.status.success(), "{}", stderr_text(&second));
    assert_eq!(
        stubs.count("security", "import"),
        1,
        "the rerun imported a second key and certificate"
    );
    assert_eq!(stubs.count("security", "add-trusted-cert"), 2);
}

#[test]
fn several_certificates_with_the_name_stop_the_script() {
    let root = Scratch::new("several");
    let stubs = Stubs::new(&root.0);
    stubs.set_certs(2);

    let output = run_setup(&stubs, "ok", &[]);
    assert!(
        !output.status.success(),
        "two same-named certificates were accepted"
    );
    assert!(stderr_text(&output).contains("Keychain Access"));
    assert_eq!(stubs.count("security", "import"), 0);
    assert_eq!(stubs.count("security", "add-trusted-cert"), 0);
}

#[test]
fn the_setup_script_has_no_security_pipe_into_grep() {
    for file in ["create-signing-identity.sh", "bundle-app.sh"] {
        let text = fs::read_to_string(script_path(file)).expect("read script");
        for line in text.lines() {
            assert!(
                !(line.contains("security") && line.contains("| grep")),
                "{file} pipes security output into grep: {line}"
            );
        }
    }
}
