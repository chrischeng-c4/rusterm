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

use super::{integrity_check_copy, CopyTestHookGuard, CopyTestPoint, StoreError};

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
