//! Isolation and path-resolution RED tests for `resolve_loop_store_path`
//! (`#398` / `#507`).
//!
//! Runs every assertion inside an isolated child invocation of this test
//! binary (`alone()` from `tests/support/home.rs`, preserving
//! `__CF_USER_TEXT_ENCODING`, `HISTFILE`, `RUSTERM_TEST_HOME`, private
//! `HOME`/`TMPDIR`, and `cwd`) so the test runner's global environment and
//! real user paths/sockets are never touched.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use home::Alone;
use rusterm::daemon::resolve_loop_store_path;

static SEQ: AtomicU64 = AtomicU64::new(0);
const CHILD_CASE: &str = "RUSTERM_TEST_LOOP_PATH_CASE";

struct PrivateDir(PathBuf);

impl PrivateDir {
    fn new(label: &str, mode: u32) -> Self {
        let dir = (0..64)
            .find_map(|_| {
                let n = SEQ.fetch_add(1, Ordering::Relaxed);
                let d = PathBuf::from(format!("/tmp/rlp-{}-{label}-{n}", std::process::id()));
                match fs::DirBuilder::new().mode(mode).create(&d) {
                    Ok(()) => Some(d),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create test dir failed: {e}"),
                }
            })
            .expect("allocate unique /tmp test dir within 64 attempts");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_0600(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dir");
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .expect("create 0600 file");
    std::io::Write::write_all(&mut f, bytes).expect("write 0600 file");
}

fn run_case_in_child(
    test_name: &str,
    case: &str,
    home_dir: &Path,
    extra_env: &[(&str, &str)],
) -> String {
    let exe = std::env::current_exe().expect("current test exe");
    let mut cmd = Command::new(exe);
    cmd.alone()
        .current_dir(home_dir)
        .env("RUSTERM_TEST_HOME", home_dir)
        .env("HOME", home_dir)
        .env("TMPDIR", home_dir)
        .env("PATH", "/usr/bin:/bin")
        .env(CHILD_CASE, case)
        .args(["--exact", test_name, "--nocapture"]);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn isolated child test");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "isolated child case `{case}` failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    stdout
}

#[test]
fn custom_socket_matching_env_rusterm_pty_socket_must_not_select_release_store() {
    if std::env::var_os(CHILD_CASE).as_deref() == Some("env-custom-sock".as_ref()) {
        let sock = PathBuf::from(std::env::var_os("RUSTERM_PTY_SOCKET").expect("sock env"));
        let home_dir = PathBuf::from(std::env::var_os("HOME").expect("home env"));
        let release_store = home_dir.join("Library/Application Support/rusterm/loops.json");
        let resolved = resolve_loop_store_path(&sock);
        let expected_sidecar = home_dir.join("custom.sock.loops.json");
        assert_ne!(
            resolved.as_deref(),
            Some(release_store.as_path()),
            "custom RUSTERM_PTY_SOCKET must NEVER map to release loops.json (got {resolved:?})"
        );
        assert_eq!(
            resolved,
            Some(expected_sidecar),
            "custom RUSTERM_PTY_SOCKET must resolve to its exact private sidecar <socket>.loops.json"
        );
        return;
    }
    let dir = PrivateDir::new("env-sock", 0o700);
    let custom_sock = dir.path().join("custom.sock");
    let sock_str = custom_sock.to_string_lossy().into_owned();
    run_case_in_child(
        "custom_socket_matching_env_rusterm_pty_socket_must_not_select_release_store",
        "env-custom-sock",
        dir.path(),
        &[("RUSTERM_PTY_SOCKET", &sock_str)],
    );
}

#[test]
fn normal_private_custom_socket_resolves_to_sidecar_store() {
    if std::env::var_os(CHILD_CASE).as_deref() == Some("normal-custom".as_ref()) {
        let home_dir = PathBuf::from(std::env::var_os("HOME").expect("home env"));
        let sock = home_dir.join("custom.sock");
        let expected = home_dir.join("custom.sock.loops.json");
        assert_eq!(
            resolve_loop_store_path(&sock),
            Some(expected),
            "private 0700 custom socket must resolve to <socket>.loops.json"
        );
        return;
    }
    let dir = PrivateDir::new("ok-custom", 0o700);
    run_case_in_child(
        "normal_private_custom_socket_resolves_to_sidecar_store",
        "normal-custom",
        dir.path(),
        &[],
    );
}

#[test]
fn custom_socket_inside_release_or_preview_dir_must_be_rejected() {
    use std::os::unix::fs::PermissionsExt;

    if std::env::var_os(CHILD_CASE).as_deref() == Some("inside-channel-dir".as_ref()) {
        let home_dir = PathBuf::from(std::env::var_os("HOME").expect("home env"));
        let release_sock = home_dir.join("Library/Application Support/rusterm/custom.sock");
        let preview_sock = home_dir.join("Library/Application Support/rusterm-preview/custom.sock");
        let alias_sock = home_dir.join("rel-dir-alias/custom.sock");
        assert_eq!(
            resolve_loop_store_path(&release_sock),
            None,
            "custom socket inside 0700 release data dir must be rejected"
        );
        assert_eq!(
            resolve_loop_store_path(&preview_sock),
            None,
            "custom socket inside 0700 preview data dir must be rejected"
        );
        assert_eq!(
            resolve_loop_store_path(&alias_sock),
            None,
            "custom socket inside symlink alias to 0700 release data dir must be rejected"
        );
        return;
    }
    let dir = PrivateDir::new("in-chan", 0o700);
    let release_dir = dir.path().join("Library/Application Support/rusterm");
    let preview_dir = dir
        .path()
        .join("Library/Application Support/rusterm-preview");
    fs::create_dir_all(&release_dir).expect("create synthetic release dir");
    fs::create_dir_all(&preview_dir).expect("create synthetic preview dir");
    fs::set_permissions(&release_dir, fs::Permissions::from_mode(0o700))
        .expect("chmod 0700 synthetic release dir");
    fs::set_permissions(&preview_dir, fs::Permissions::from_mode(0o700))
        .expect("chmod 0700 synthetic preview dir");
    std::os::unix::fs::symlink(&release_dir, dir.path().join("rel-dir-alias"))
        .expect("create symlink alias to synthetic release dir");
    run_case_in_child(
        "custom_socket_inside_release_or_preview_dir_must_be_rejected",
        "inside-channel-dir",
        dir.path(),
        &[],
    );
}

#[test]
fn custom_socket_in_non_private_dir_must_be_rejected() {
    if std::env::var_os(CHILD_CASE).as_deref() == Some("non-private-dir".as_ref()) {
        let home_dir = PathBuf::from(std::env::var_os("HOME").expect("home env"));
        let sock = home_dir.join("shared.sock");
        assert_eq!(
            resolve_loop_store_path(&sock),
            None,
            "custom socket in non-private (0755) dir must be rejected"
        );
        return;
    }
    let dir = PrivateDir::new("nonpriv", 0o755);
    run_case_in_child(
        "custom_socket_in_non_private_dir_must_be_rejected",
        "non-private-dir",
        dir.path(),
        &[],
    );
}

#[test]
fn custom_socket_hardlink_alias_to_release_store_must_be_rejected() {
    if std::env::var_os(CHILD_CASE).as_deref() == Some("hardlink-alias".as_ref()) {
        let home_dir = PathBuf::from(std::env::var_os("HOME").expect("home env"));
        let sock = home_dir.join("alias.sock");
        let resolved = resolve_loop_store_path(&sock);
        assert_eq!(
            resolved, None,
            "custom store that is a hardlink alias to release loops.json must be rejected (got {resolved:?})"
        );
        return;
    }
    let dir = PrivateDir::new("hardlink", 0o700);
    let release_store = dir
        .path()
        .join("Library/Application Support/rusterm/loops.json");
    let sentinel = b"{\"sentinel\":\"hardlink-release\"}";
    write_0600(&release_store, sentinel);
    let alias_store = dir.path().join("alias.sock.loops.json");
    fs::hard_link(&release_store, &alias_store).expect("create hardlink alias");

    run_case_in_child(
        "custom_socket_hardlink_alias_to_release_store_must_be_rejected",
        "hardlink-alias",
        dir.path(),
        &[],
    );
    assert_eq!(
        fs::read(&release_store).expect("read release sentinel"),
        sentinel,
        "release loops.json sentinel must stay untouched"
    );
}

#[test]
fn special_hive_preview_mode_must_return_none() {
    if std::env::var_os(CHILD_CASE).as_deref() == Some("hive-preview".as_ref()) {
        let home_dir = PathBuf::from(std::env::var_os("HOME").expect("home env"));
        let sock = home_dir.join("custom.sock");
        assert_eq!(
            resolve_loop_store_path(&sock),
            None,
            "RUSTERM_HIVE_PREVIEW must never resolve a loop store path"
        );
        return;
    }
    let dir = PrivateDir::new("hive-prev", 0o700);
    run_case_in_child(
        "special_hive_preview_mode_must_return_none",
        "hive-preview",
        dir.path(),
        &[("RUSTERM_HIVE_PREVIEW", "1")],
    );
}

#[test]
fn empty_or_relative_home_must_be_rejected() {
    if std::env::var_os(CHILD_CASE).as_deref() == Some("bad-home".as_ref()) {
        // Inside this isolated `alone()` child (cwd = private 0700 dir),
        // verify both empty and relative HOME fail closed for the pure resolver
        // without starting other processes or touching real paths.
        let sock = std::env::current_dir()
            .expect("private cwd")
            .join("custom.sock");
        std::env::set_var("HOME", "");
        assert_eq!(
            resolve_loop_store_path(&sock),
            None,
            "empty HOME must be rejected"
        );
        std::env::set_var("HOME", "rel/home");
        assert_eq!(
            resolve_loop_store_path(&sock),
            None,
            "relative HOME must be rejected"
        );
        return;
    }
    let dir = PrivateDir::new("bad-home", 0o700);
    run_case_in_child(
        "empty_or_relative_home_must_be_rejected",
        "bad-home",
        dir.path(),
        &[],
    );
}
