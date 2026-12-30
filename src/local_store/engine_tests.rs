//! RED unit tests for `integrity_check_copy` replacement and cleanup safety.
//!
//! Uses only isolated temp directories under `crate::home::home()` created
//! atomically with `fs::create_dir`, synthetic SQLite databases, and deterministic
//! `#[cfg(test)]` observation hooks (no sleeps, no external data).

use std::fs::{self, OpenOptions};
use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use rusqlite::Connection;

use super::{
    integrity_check_copy, CopyCleanupFailGuard, CopyIoFaultGuard, CopyIoFaultKind,
    CopyTestHookGuard, CopyTestPoint, StoreError,
};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let base = crate::home::home();
        for _ in 0..1000 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("eng-red-{label}-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                        .expect("chmod 0700 temp dir");
                    return Self(dir);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("atomic create_dir failed for {}: {err}", dir.display()),
            }
        }
        panic!("exhausted unique temp dir attempts for {label}");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.0) {
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }
}

fn create_synthetic_db(path: &Path) -> Vec<u8> {
    let conn = Connection::open(path).expect("create synthetic db");
    conn.execute_batch(
        "PRAGMA journal_mode = DELETE;
         CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL);
         INSERT INTO items (id, label) VALUES (1, 'synthetic-a');",
    )
    .expect("seed synthetic db");
    drop(conn);
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("chmod 0600 db");
    fs::read(path).expect("read synthetic db bytes")
}

#[test]
fn copy_replaced_before_open_must_not_be_read_or_deleted() {
    let temp = TempDir::new("replace-before-open");
    let src = temp.path().join("src.sqlite3");
    let copy = temp.path().join("copy.sqlite3");
    let staged = temp.path().join("staged-replacement.bin");
    let original_bytes = create_synthetic_db(&src);
    let sentinel = b"replacement-before-open";
    fs::write(&staged, sentinel).expect("write staged replacement");

    let hook_hit = Arc::new(AtomicBool::new(false));
    let hook_hit_c = hook_hit.clone();
    let copy_c = copy.clone();
    let staged_c = staged.clone();
    let _guard = CopyTestHookGuard::install(Arc::new(move |pt| {
        if pt == CopyTestPoint::AfterCopySyncedBeforeOpen
            && !hook_hit_c.swap(true, Ordering::SeqCst)
        {
            fs::rename(&staged_c, &copy_c).expect("swap replacement onto copy path");
        }
    }));

    let res = integrity_check_copy(&src, &copy);
    assert!(hook_hit.load(Ordering::SeqCst), "hook must fire");
    assert!(
        res.is_err(),
        "replaced copy before open must not be read as valid: {res:?}"
    );
    assert_eq!(
        fs::read(&copy).expect("replacement file must not be deleted"),
        sentinel,
        "cleanup must never delete a file that replaced the original copy"
    );
    assert_eq!(
        fs::read(&src).expect("read src"),
        original_bytes,
        "source database must remain unchanged"
    );
}

#[test]
fn copy_replaced_before_cleanup_must_not_be_deleted() {
    let temp = TempDir::new("replace-before-cleanup");
    let src = temp.path().join("src.sqlite3");
    let copy = temp.path().join("copy.sqlite3");
    let staged = temp.path().join("staged-replacement.bin");
    let original_bytes = create_synthetic_db(&src);
    let sentinel = b"replacement-before-cleanup";
    fs::write(&staged, sentinel).expect("write staged replacement");

    let hook_hit = Arc::new(AtomicBool::new(false));
    let hook_hit_c = hook_hit.clone();
    let copy_c = copy.clone();
    let staged_c = staged.clone();
    let _guard = CopyTestHookGuard::install(Arc::new(move |pt| {
        if pt == CopyTestPoint::AfterCheckBeforeCleanup && !hook_hit_c.swap(true, Ordering::SeqCst)
        {
            fs::rename(&staged_c, &copy_c).expect("swap replacement onto copy path");
        }
    }));

    let _res = integrity_check_copy(&src, &copy);
    assert!(hook_hit.load(Ordering::SeqCst), "hook must fire");
    assert_eq!(
        fs::read(&copy).expect("replacement file must not be deleted"),
        sentinel,
        "cleanup must never delete a file that replaced the original copy before drop"
    );
    assert_eq!(
        fs::read(&src).expect("read src"),
        original_bytes,
        "source database must remain unchanged"
    );
}

#[test]
fn copy_replaced_with_symlink_before_open_must_not_be_followed_or_deleted() {
    let temp = TempDir::new("replace-symlink");
    let src = temp.path().join("src.sqlite3");
    let copy = temp.path().join("copy.sqlite3");
    let victim = temp.path().join("victim.sqlite3");
    let original_bytes = create_synthetic_db(&src);
    let victim_bytes = create_synthetic_db(&victim);

    let hook_hit = Arc::new(AtomicBool::new(false));
    let hook_hit_c = hook_hit.clone();
    let copy_c = copy.clone();
    let victim_c = victim.clone();
    let _guard = CopyTestHookGuard::install(Arc::new(move |pt| {
        if pt == CopyTestPoint::AfterCopySyncedBeforeOpen
            && !hook_hit_c.swap(true, Ordering::SeqCst)
        {
            let _ = fs::remove_file(&copy_c);
            symlink(&victim_c, &copy_c).expect("replace copy with symlink");
        }
    }));

    let res = integrity_check_copy(&src, &copy);
    assert!(hook_hit.load(Ordering::SeqCst), "hook must fire");
    assert!(
        res.is_err(),
        "symlink replacement before open must be refused: {res:?}"
    );
    let meta = fs::symlink_metadata(&copy).expect("symlink must not be deleted");
    assert!(meta.file_type().is_symlink(), "symlink must remain intact");
    assert_eq!(
        fs::read(&victim).expect("read victim"),
        victim_bytes,
        "symlink target must remain unchanged"
    );
    assert_eq!(
        fs::read(&src).expect("read src"),
        original_bytes,
        "source database must remain unchanged"
    );
}

#[test]
fn copy_success_and_failure_clean_only_created_copy_leaving_source_intact() {
    let temp = TempDir::new("clean-only-created");
    let src = temp.path().join("src.sqlite3");
    let copy_ok = temp.path().join("copy-ok.sqlite3");
    let original_bytes = create_synthetic_db(&src);

    // Success path removes only its own created copy and leaves source unchanged.
    let ok = integrity_check_copy(&src, &copy_ok).expect("valid copy check");
    assert_eq!(ok, "ok");
    assert!(
        !copy_ok.exists(),
        "successful check must clean up its own created copy"
    );
    assert_eq!(fs::read(&src).expect("read src"), original_bytes);

    // Failure path (corrupt source) also cleans up its own created copy and leaves source intact.
    let corrupt_src = temp.path().join("corrupt.sqlite3");
    let copy_fail = temp.path().join("copy-fail.sqlite3");
    let corrupt_bytes = b"not-a-valid-sqlite-database-at-all";
    fs::write(&corrupt_src, corrupt_bytes).expect("write corrupt src");
    fs::set_permissions(&corrupt_src, fs::Permissions::from_mode(0o600)).expect("chmod 0600");

    let fail = integrity_check_copy(&corrupt_src, &copy_fail);
    assert!(fail.is_err(), "corrupt database check must fail: {fail:?}");
    assert!(
        !copy_fail.exists(),
        "failed check must still clean up its own created copy"
    );
    assert_eq!(fs::read(&corrupt_src).expect("read corrupt"), corrupt_bytes);
}

#[test]
fn copy_refuses_unrelated_existing_file_and_symlink_destination() {
    let temp = TempDir::new("refuse-existing-symlink");
    let src = temp.path().join("src.sqlite3");
    let existing = temp.path().join("existing.bin");
    let link_dest = temp.path().join("link.sqlite3");
    let original_bytes = create_synthetic_db(&src);

    let sentinel = b"unrelated-existing-file";
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&existing)
        .expect("create existing");
    fs::write(&existing, sentinel).expect("write sentinel");

    let res_existing = integrity_check_copy(&src, &existing);
    assert!(
        matches!(res_existing, Err(StoreError::Conflict(_))),
        "existing destination must be refused with Conflict, got {res_existing:?}"
    );
    assert_eq!(fs::read(&existing).expect("read existing"), sentinel);
    assert_eq!(fs::read(&src).expect("read src"), original_bytes);

    symlink(&existing, &link_dest).expect("create symlink dest");
    let res_link = integrity_check_copy(&src, &link_dest);
    assert!(
        matches!(res_link, Err(StoreError::Forbidden(_))),
        "symlink destination must be refused with Forbidden, got {res_link:?}"
    );
    assert!(fs::symlink_metadata(&link_dest)
        .expect("symlink metadata")
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(&existing).expect("read existing"), sentinel);
    assert_eq!(fs::read(&src).expect("read src"), original_bytes);
}

#[test]
fn copy_succeeds_in_private_0700_parent_dir() {
    let temp = TempDir::new("private-0700-ok");
    let src = temp.path().join("src.sqlite3");
    let private_dir = temp.path().join("private-copy-dir");
    fs::create_dir(&private_dir).expect("mkdir private-copy-dir");
    fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let original_bytes = create_synthetic_db(&src);
    let copy = private_dir.join("copy.sqlite3");

    let res = integrity_check_copy(&src, &copy).expect("0700 private parent must succeed");
    assert_eq!(res, "ok");
    assert!(!copy.exists(), "copy must be cleaned up after check");
    assert_eq!(fs::read(&src).expect("read src"), original_bytes);
}

#[test]
fn copy_refuses_non_private_parent_dir_without_modifying_files() {
    let temp = TempDir::new("non-private-parent");
    let src = temp.path().join("src.sqlite3");
    let public_dir = temp.path().join("world-readable-dir");
    fs::create_dir(&public_dir).expect("mkdir world-readable-dir");
    fs::set_permissions(&public_dir, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
    let original_bytes = create_synthetic_db(&src);
    let copy = public_dir.join("copy.sqlite3");

    let res = integrity_check_copy(&src, &copy);
    assert!(
        matches!(res, Err(StoreError::Forbidden(_))),
        "non-0700 parent directory must be refused with Forbidden, got {res:?}"
    );
    assert!(
        !copy.exists(),
        "must not create copy inside non-private parent directory"
    );
    assert_eq!(
        fs::symlink_metadata(&public_dir)
            .expect("public dir metadata")
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "must not silently chmod caller's non-private directory"
    );
    assert_eq!(fs::read(&src).expect("read src"), original_bytes);
}

#[test]
fn copy_refuses_symlink_parent_dir_without_modifying_files() {
    let temp = TempDir::new("symlink-parent");
    let src = temp.path().join("src.sqlite3");
    let target_dir = temp.path().join("real-0700-dir");
    fs::create_dir(&target_dir).expect("mkdir real-0700-dir");
    fs::set_permissions(&target_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let link_parent = temp.path().join("link-parent");
    symlink(&target_dir, &link_parent).expect("create symlink parent");
    let original_bytes = create_synthetic_db(&src);
    let copy = link_parent.join("copy.sqlite3");

    let res = integrity_check_copy(&src, &copy);
    assert!(
        matches!(res, Err(StoreError::Forbidden(_))),
        "symlink parent directory must be refused with Forbidden, got {res:?}"
    );
    assert!(
        !target_dir.join("copy.sqlite3").exists(),
        "must not create copy through symlink parent directory"
    );
    assert!(fs::symlink_metadata(&link_parent)
        .expect("symlink parent metadata")
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(&src).expect("read src"), original_bytes);
}

#[test]
fn copy_refuses_regular_file_parent_without_modifying_files() {
    let temp = TempDir::new("file-parent");
    let src = temp.path().join("src.sqlite3");
    let not_a_dir = temp.path().join("not-a-dir");
    let sentinel = b"regular-file-not-a-directory";
    fs::write(&not_a_dir, sentinel).expect("write regular file parent");
    let original_bytes = create_synthetic_db(&src);
    let copy = not_a_dir.join("copy.sqlite3");

    let res = integrity_check_copy(&src, &copy);
    assert!(
        matches!(res, Err(StoreError::Forbidden(_)) | Err(StoreError::Io(_))),
        "regular file parent must be refused, got {res:?}"
    );
    assert_eq!(fs::read(&not_a_dir).expect("read parent file"), sentinel);
    assert_eq!(fs::read(&src).expect("read src"), original_bytes);
}

#[test]
fn copy_cleanup_failure_must_return_error() {
    let temp = TempDir::new("cleanup-fail");
    let src = temp.path().join("src.sqlite3");
    let private_dir = temp.path().join("private-copy-dir");
    fs::create_dir(&private_dir).expect("mkdir private-copy-dir");
    fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let original_bytes = create_synthetic_db(&src);
    let copy = private_dir.join("copy.sqlite3");

    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fail = CopyCleanupFailGuard::inject("injected cleanup unlink failure", hits.clone());
    let res = integrity_check_copy(&src, &copy);
    drop(fail);

    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "injected cleanup remove fault must actually be hit once"
    );
    assert!(
        copy.exists(),
        "created copy must still exist when injected remove fails"
    );
    assert!(
        res.is_err(),
        "integrity_check_copy must report an error when removing its own copy fails, got {res:?}"
    );
    assert_eq!(fs::read(&src).expect("read src"), original_bytes);
}

#[test]
fn partial_copy_failure_cleans_up_created_copy() {
    let temp = TempDir::new("partial-copy-fail");
    let src = temp.path().join("src.sqlite3");
    let private_dir = temp.path().join("private-copy-dir");
    fs::create_dir(&private_dir).expect("mkdir private-copy-dir");
    fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let original_bytes = create_synthetic_db(&src);
    let copy = private_dir.join("copy.sqlite3");

    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fault = CopyIoFaultGuard::inject(CopyIoFaultKind::PartialCopy, hits.clone());
    let res = integrity_check_copy(&src, &copy);
    drop(fault);

    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "partial copy fault must fire"
    );
    assert!(
        res.is_err(),
        "partial copy failure must return Err, got {res:?}"
    );
    assert!(
        !copy.exists(),
        "partial copy failure must clean up the newly created copy file"
    );
    assert_eq!(fs::read(&src).expect("read src"), original_bytes);
}

#[test]
fn sync_failure_cleans_up_created_copy() {
    let temp = TempDir::new("sync-fail");
    let src = temp.path().join("src.sqlite3");
    let private_dir = temp.path().join("private-copy-dir");
    fs::create_dir(&private_dir).expect("mkdir private-copy-dir");
    fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let original_bytes = create_synthetic_db(&src);
    let copy = private_dir.join("copy.sqlite3");

    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fault = CopyIoFaultGuard::inject(CopyIoFaultKind::SyncFail, hits.clone());
    let res = integrity_check_copy(&src, &copy);
    drop(fault);

    assert_eq!(hits.load(Ordering::SeqCst), 1, "sync fault must fire");
    assert!(res.is_err(), "sync failure must return Err, got {res:?}");
    assert!(
        !copy.exists(),
        "sync failure must clean up the newly created copy file"
    );
    assert_eq!(fs::read(&src).expect("read src"), original_bytes);
}

#[test]
fn cleanup_metadata_non_not_found_error_must_be_reported() {
    let temp = TempDir::new("cleanup-meta-err");
    let src = temp.path().join("src.sqlite3");
    let private_dir = temp.path().join("private-copy-dir");
    fs::create_dir(&private_dir).expect("mkdir private-copy-dir");
    fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let original_bytes = create_synthetic_db(&src);
    let copy = private_dir.join("copy.sqlite3");

    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fault = CopyIoFaultGuard::inject(CopyIoFaultKind::CleanupMetadataError, hits.clone());
    let res = integrity_check_copy(&src, &copy);
    drop(fault);

    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "cleanup metadata fault must fire"
    );
    assert!(
        copy.exists(),
        "copy must not be blindly unlinked when metadata check fails"
    );
    assert!(
        res.is_err(),
        "non-NotFound cleanup metadata error must be reported, got {res:?}"
    );
    assert_eq!(fs::read(&src).expect("read src"), original_bytes);
}
