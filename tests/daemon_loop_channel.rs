//! Channel directory compatibility and lock/alias isolation RED tests for
//! `resolve_loop_store_path` and `attach_loop_scheduler_with_lock`
//! (`#398` / `#507`).
//!
//! Runs every resolver assertion inside an isolated child invocation of this
//! test binary (`alone()` from `tests/support/home.rs`, preserving
//! `__CF_USER_TEXT_ENCODING`, `HISTFILE`, `RUSTERM_TEST_HOME`, private
//! `HOME`/`TMPDIR`, and `cwd`). Only pure default socket path strings from
//! `resolve_pty_socket_path(None)` are passed; no real socket or user file is
//! ever opened, bound, or connected.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use home::Alone;
use rusterm::daemon::{resolve_loop_store_path, resolve_pty_socket_path, DaemonState};
use rusterm::loops::SystemLoopClock;

static SEQ: AtomicU64 = AtomicU64::new(0);
const CHILD_CASE: &str = "RUSTERM_TEST_LOOP_CHANNEL_CASE";

struct PrivateDir(PathBuf);

impl PrivateDir {
    fn new(label: &str, mode: u32) -> Self {
        let dir = (0..64)
            .find_map(|_| {
                let n = SEQ.fetch_add(1, Ordering::Relaxed);
                let d = PathBuf::from(format!("/tmp/rlc-{}-{label}-{n}", std::process::id()));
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

fn dir_mode(path: &Path) -> u32 {
    fs::symlink_metadata(path)
        .expect("stat path")
        .permissions()
        .mode()
        & 0o7777
}

fn write_file_with_mode(path: &Path, mode: u32, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dir");
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .expect("create file");
    f.write_all(bytes).expect("write file");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("set file mode");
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
fn existing_0755_release_dir_is_accepted_without_chmod() {
    if std::env::var_os(CHILD_CASE).as_deref() == Some("existing-0755".as_ref()) {
        let home_dir = PathBuf::from(std::env::var_os("HOME").expect("home env"));
        let release_dir = home_dir.join("Library/Application Support/rusterm");
        let expected = release_dir.join("loops.json");
        let default_sock = resolve_pty_socket_path(None);
        let resolved = resolve_loop_store_path(&default_sock);
        assert_eq!(
            resolved,
            Some(expected),
            "existing owner-only-writable 0755 release dir must be accepted"
        );
        assert_eq!(
            dir_mode(&release_dir),
            0o755,
            "existing 0755 release dir must NOT be chmod'd"
        );
        return;
    }
    let dir = PrivateDir::new("ex755", 0o700);
    let release_dir = dir.path().join("Library/Application Support/rusterm");
    fs::create_dir_all(&release_dir).expect("create synthetic release dir");
    fs::set_permissions(&release_dir, fs::Permissions::from_mode(0o755))
        .expect("set synthetic release dir to 0755");
    run_case_in_child(
        "existing_0755_release_dir_is_accepted_without_chmod",
        "existing-0755",
        dir.path(),
        &[],
    );
}

#[test]
fn group_writable_release_dir_is_rejected() {
    if std::env::var_os(CHILD_CASE).as_deref() == Some("group-write".as_ref()) {
        let home_dir = PathBuf::from(std::env::var_os("HOME").expect("home env"));
        let release_dir = home_dir.join("Library/Application Support/rusterm");
        let default_sock = resolve_pty_socket_path(None);
        let resolved = resolve_loop_store_path(&default_sock);
        assert_eq!(
            resolved, None,
            "group-writable 0775 release dir must be rejected (got {resolved:?})"
        );
        assert_eq!(
            dir_mode(&release_dir),
            0o775,
            "rejected release dir must NOT be chmod'd"
        );
        return;
    }
    let dir = PrivateDir::new("gwrite", 0o700);
    let release_dir = dir.path().join("Library/Application Support/rusterm");
    fs::create_dir_all(&release_dir).expect("create synthetic release dir");
    fs::set_permissions(&release_dir, fs::Permissions::from_mode(0o775))
        .expect("set synthetic release dir to 0775");
    run_case_in_child(
        "group_writable_release_dir_is_rejected",
        "group-write",
        dir.path(),
        &[],
    );
}

#[test]
fn fresh_release_dir_is_created_with_mode_0700() {
    if std::env::var_os(CHILD_CASE).as_deref() == Some("fresh-0700".as_ref()) {
        let home_dir = PathBuf::from(std::env::var_os("HOME").expect("home env"));
        let release_dir = home_dir.join("Library/Application Support/rusterm");
        let expected = release_dir.join("loops.json");
        let default_sock = resolve_pty_socket_path(None);
        let resolved = resolve_loop_store_path(&default_sock);
        assert_eq!(
            resolved,
            Some(expected),
            "fresh formal channel dir must resolve to loops.json inside isolated HOME"
        );
        assert_eq!(
            dir_mode(&release_dir),
            0o700,
            "newly created formal channel dir must use mode 0700"
        );
        return;
    }
    let dir = PrivateDir::new("fresh", 0o700);
    run_case_in_child(
        "fresh_release_dir_is_created_with_mode_0700",
        "fresh-0700",
        dir.path(),
        &[],
    );
}

#[test]
fn symlinked_library_or_app_support_to_other_fake_home_is_rejected() {
    if std::env::var_os(CHILD_CASE).as_deref() == Some("symlink-ancestor".as_ref()) {
        let default_sock = resolve_pty_socket_path(None);
        let resolved = resolve_loop_store_path(&default_sock);
        assert_eq!(
            resolved, None,
            "formal path through symlinked Library or Application Support must be rejected (got {resolved:?})"
        );
        return;
    }

    let other_home = PrivateDir::new("other", 0o700);
    let other_release = other_home
        .path()
        .join("Library/Application Support/rusterm");
    fs::create_dir_all(&other_release).expect("create other fake release dir");
    fs::set_permissions(&other_release, fs::Permissions::from_mode(0o700))
        .expect("set other fake release dir to 0700");

    // Case A: HOME/Library is a symlink pointing to another fake HOME's Library.
    let home_lib = PrivateDir::new("sym-lib", 0o700);
    std::os::unix::fs::symlink(
        other_home.path().join("Library"),
        home_lib.path().join("Library"),
    )
    .expect("symlink Library");
    run_case_in_child(
        "symlinked_library_or_app_support_to_other_fake_home_is_rejected",
        "symlink-ancestor",
        home_lib.path(),
        &[],
    );

    // Case B: HOME/Library/Application Support is a symlink to another fake HOME.
    let home_app_sup = PrivateDir::new("sym-as", 0o700);
    fs::create_dir_all(home_app_sup.path().join("Library")).expect("create real Library");
    std::os::unix::fs::symlink(
        other_home.path().join("Library/Application Support"),
        home_app_sup.path().join("Library/Application Support"),
    )
    .expect("symlink Application Support");
    run_case_in_child(
        "symlinked_library_or_app_support_to_other_fake_home_is_rejected",
        "symlink-ancestor",
        home_app_sup.path(),
        &[],
    );
}

#[test]
fn custom_socket_symlink_alias_must_not_resolve_through_mutable_alias() {
    if std::env::var_os(CHILD_CASE).as_deref() == Some("custom-alias".as_ref()) {
        let home_dir = PathBuf::from(std::env::var_os("HOME").expect("home env"));
        let alias_dir = home_dir.join("alias_dir");
        let alias_sock = alias_dir.join("custom.sock");
        let resolved = resolve_loop_store_path(&alias_sock);
        if let Some(ref path) = resolved {
            assert!(
                !path.starts_with(&alias_dir),
                "custom socket store path must NOT retain mutable symlink alias dir (got {path:?})"
            );
        }
        return;
    }
    let dir = PrivateDir::new("calias", 0o700);
    let real_dir = dir.path().join("real_dir");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&real_dir)
        .expect("create real 0700 dir");
    std::os::unix::fs::symlink(&real_dir, dir.path().join("alias_dir"))
        .expect("create symlink alias dir");
    run_case_in_child(
        "custom_socket_symlink_alias_must_not_resolve_through_mutable_alias",
        "custom-alias",
        dir.path(),
        &[],
    );
}

const VALID_EMPTY_V2: &[u8] = br#"{"version":2,"records":[],"tab_holds":[],"tab_barriers":[]}"#;

#[test]
fn existing_0644_lock_file_is_rejected() {
    if std::env::var_os(CHILD_CASE).as_deref() == Some("lock-0644".as_ref()) {
        let home_dir = PathBuf::from(std::env::var_os("HOME").expect("home env"));
        let store_path = home_dir.join("loops.json");
        let lock_path = home_dir.join("loops.json.lock");
        let lock_sentinel = b"lock-0644-sentinel";

        // Verify preconditions before attempting attach.
        assert_eq!(dir_mode(&store_path), 0o600);
        assert_eq!(fs::read(&store_path).expect("read store before"), VALID_EMPTY_V2);
        assert_eq!(dir_mode(&lock_path), 0o644);
        assert_eq!(fs::read(&lock_path).expect("read lock before"), lock_sentinel);

        let state = Arc::new(DaemonState::new());
        let handle = state.attach_loop_scheduler_with_lock(&store_path, Arc::new(SystemLoopClock));
        assert!(
            handle.is_none(),
            "existing 0644 lock file must be rejected as invalid"
        );
        assert!(
            !state.hello_info().supports_loop_gate,
            "gate must stay false when lock file has non-private mode 0644"
        );
        assert_eq!(
            dir_mode(&store_path),
            0o600,
            "store mode must stay 0600 after lock rejection"
        );
        assert_eq!(
            fs::read(&store_path).expect("read store after"),
            VALID_EMPTY_V2,
            "store bytes must stay unchanged after lock rejection"
        );
        assert_eq!(
            dir_mode(&lock_path),
            0o644,
            "rejected 0644 lock file must NOT be chmod'd"
        );
        assert_eq!(
            fs::read(&lock_path).expect("read lock after"),
            lock_sentinel,
            "rejected 0644 lock file bytes must stay unchanged"
        );
        return;
    }
    let dir = PrivateDir::new("lock644", 0o700);
    let store_path = dir.path().join("loops.json");
    let lock_path = dir.path().join("loops.json.lock");
    write_file_with_mode(&store_path, 0o600, VALID_EMPTY_V2);
    write_file_with_mode(&lock_path, 0o644, b"lock-0644-sentinel");
    run_case_in_child(
        "existing_0644_lock_file_is_rejected",
        "lock-0644",
        dir.path(),
        &[],
    );
}

#[test]
fn existing_0644_store_file_with_0600_lock_is_rejected() {
    if std::env::var_os(CHILD_CASE).as_deref() == Some("store-0644".as_ref()) {
        let home_dir = PathBuf::from(std::env::var_os("HOME").expect("home env"));
        let store_path = home_dir.join("loops.json");
        let lock_path = home_dir.join("loops.json.lock");
        let lock_sentinel = b"lock-0600-sentinel";

        // Verify preconditions before attempting attach.
        assert_eq!(dir_mode(&store_path), 0o644);
        assert_eq!(fs::read(&store_path).expect("read store before"), VALID_EMPTY_V2);
        assert_eq!(dir_mode(&lock_path), 0o600);
        assert_eq!(fs::read(&lock_path).expect("read lock before"), lock_sentinel);

        let state = Arc::new(DaemonState::new());
        let handle = state.attach_loop_scheduler_with_lock(&store_path, Arc::new(SystemLoopClock));
        assert!(
            handle.is_none(),
            "existing 0644 store file must be rejected even when lock is 0600"
        );
        assert!(
            !state.hello_info().supports_loop_gate,
            "gate must stay false when store file has non-private mode 0644"
        );
        assert_eq!(
            dir_mode(&store_path),
            0o644,
            "rejected 0644 store file must NOT be chmod'd"
        );
        assert_eq!(
            fs::read(&store_path).expect("read store after"),
            VALID_EMPTY_V2,
            "rejected 0644 store bytes must stay unchanged"
        );
        assert_eq!(
            dir_mode(&lock_path),
            0o600,
            "lock mode must stay 0600 after store rejection"
        );
        assert_eq!(
            fs::read(&lock_path).expect("read lock after"),
            lock_sentinel,
            "lock bytes must stay unchanged after store rejection"
        );
        return;
    }
    let dir = PrivateDir::new("store644", 0o700);
    let store_path = dir.path().join("loops.json");
    let lock_path = dir.path().join("loops.json.lock");
    write_file_with_mode(&store_path, 0o644, VALID_EMPTY_V2);
    write_file_with_mode(&lock_path, 0o600, b"lock-0600-sentinel");
    run_case_in_child(
        "existing_0644_store_file_with_0600_lock_is_rejected",
        "store-0644",
        dir.path(),
        &[],
    );
}

#[test]
fn valid_0600_store_and_0600_lock_attach_successfully() {
    if std::env::var_os(CHILD_CASE).as_deref() == Some("store-lock-0600".as_ref()) {
        let home_dir = PathBuf::from(std::env::var_os("HOME").expect("home env"));
        let store_path = home_dir.join("loops.json");
        let lock_path = home_dir.join("loops.json.lock");
        let state = Arc::new(DaemonState::new());
        let handle = state
            .attach_loop_scheduler_with_lock(&store_path, Arc::new(SystemLoopClock))
            .expect("valid 0600 store and 0600 lock must attach cleanly");
        assert!(
            state.hello_info().supports_loop_gate,
            "gate must become true after attaching valid 0600/0600 store and lock"
        );
        assert_eq!(dir_mode(&store_path), 0o600);
        assert_eq!(dir_mode(&lock_path), 0o600);
        handle.stop_and_join();
        assert!(
            !state.hello_info().supports_loop_gate,
            "gate must return false after scheduler stops"
        );
        return;
    }
    let dir = PrivateDir::new("ok600", 0o700);
    let store_path = dir.path().join("loops.json");
    let lock_path = dir.path().join("loops.json.lock");
    write_file_with_mode(&store_path, 0o600, VALID_EMPTY_V2);
    write_file_with_mode(&lock_path, 0o600, b"");
    run_case_in_child(
        "valid_0600_store_and_0600_lock_attach_successfully",
        "store-lock-0600",
        dir.path(),
        &[],
    );
}
