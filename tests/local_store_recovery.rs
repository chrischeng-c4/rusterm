//! Batch 2 RED recovery and safety tests for `rusterm::local_store`.
//!
//! Uses only isolated temporary directories under `tests/support/home.rs` and synthetic
//! task-handoff-style schemas (never real user data, mailbox tables, or Hive).

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rusterm::local_store::{
    integrity_check_copy, sync_dir, Clock, EngineKind, FaultPoint, FormatMarker, FormatStage,
    ManualClock, SqlEngine, SqlValue, StoreError, StoreHandle, StoreSpec,
};

const BOTH_ENGINES: [EngineKind; 2] = [EngineKind::Rsqlite, EngineKind::Rusqlite];
const CHANNEL: &str = "shared-store-recovery-test";
const BASE_MS: i64 = 1_767_100_000_000;

const TASK_SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS task_meta (
        id INTEGER PRIMARY KEY,
        channel TEXT NOT NULL,
        engine TEXT NOT NULL,
        db_id TEXT NOT NULL,
        schema_version INTEGER NOT NULL,
        min_writer_version INTEGER NOT NULL,
        created_at_ms INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS task_handoffs (
        task_id TEXT PRIMARY KEY,
        state TEXT NOT NULL,
        updated_at_ms INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS task_keys (
        idem_key TEXT PRIMARY KEY,
        task_id TEXT NOT NULL
    )",
];

const TASK_SCHEMA_MISSING_KEYS: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS task_meta (
        id INTEGER PRIMARY KEY,
        channel TEXT NOT NULL,
        engine TEXT NOT NULL,
        db_id TEXT NOT NULL,
        schema_version INTEGER NOT NULL,
        min_writer_version INTEGER NOT NULL,
        created_at_ms INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS task_handoffs (
        task_id TEXT PRIMARY KEY,
        state TEXT NOT NULL,
        updated_at_ms INTEGER NOT NULL
    )",
];

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let base = home::home();
        for _ in 0..1000 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("ls-rec-{label}-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("atomic create_dir failed for {}: {err}", dir.display()),
            }
        }
        panic!("exhausted unique temp dir attempts for {label}");
    }

    fn sub(&self, name: &str) -> PathBuf {
        self.0.join(name)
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

fn task_spec(dir: PathBuf, engine: EngineKind) -> StoreSpec {
    StoreSpec {
        dir,
        db_file: "handoff.sqlite3".into(),
        lock_file: "handoff.lock".into(),
        marker_file: "format".into(),
        bell_file: "bell".into(),
        channel: CHANNEL.into(),
        engine,
        schema_version: 1,
        min_writer_version: 1,
        required_tables: vec![
            "task_meta".into(),
            "task_handoffs".into(),
            "task_keys".into(),
        ],
        rusqlite_secure_delete: engine == EngineKind::Rusqlite,
        busy_retry_attempts: 40,
        lock_timeout: Duration::from_secs(5),
    }
}

fn init_task_meta(
    engine: &mut dyn SqlEngine,
    marker: &FormatMarker,
    now_ms: i64,
) -> Result<(), StoreError> {
    engine.execute(
        "INSERT INTO task_meta (id, channel, engine, db_id, schema_version, min_writer_version, created_at_ms)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)",
        &[
            SqlValue::Text(marker.channel.clone()),
            SqlValue::Text(marker.engine.as_str().into()),
            SqlValue::Text(marker.db_id.clone()),
            SqlValue::Integer(marker.schema_version as i64),
            SqlValue::Integer(marker.min_writer_version as i64),
            SqlValue::Integer(now_ms),
        ],
    )
}

fn verify_task_meta(engine: &mut dyn SqlEngine, marker: &FormatMarker) -> Result<(), StoreError> {
    let rows = engine.query(
        "SELECT channel, engine, db_id, schema_version, min_writer_version FROM task_meta WHERE id = 1",
        &[],
    )?;
    let Some(row) = rows.first() else {
        return Err(StoreError::Corrupt("missing task_meta row".into()));
    };
    if row.first().and_then(SqlValue::as_text) != Some(marker.channel.as_str())
        || row.get(1).and_then(SqlValue::as_text) != Some(marker.engine.as_str())
        || row.get(2).and_then(SqlValue::as_text) != Some(marker.db_id.as_str())
        || row.get(3).and_then(SqlValue::as_i64) != Some(marker.schema_version as i64)
        || row.get(4).and_then(SqlValue::as_i64) != Some(marker.min_writer_version as i64)
    {
        return Err(StoreError::Corrupt("task_meta mismatch".into()));
    }
    Ok(())
}

fn count_rows(handle: &StoreHandle, table: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    handle
        .with_engine_checked(verify_task_meta, |db| {
            let rows = db.query(&sql, &[])?;
            Ok(rows
                .first()
                .and_then(|r| r.first())
                .and_then(SqlValue::as_i64)
                .unwrap_or(-1))
        })
        .expect("count query")
}

#[test]
fn mid_transaction_forbidden_rolls_back_both_tables() {
    let temp = TempDir::new("mid-tx-forbidden");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let spec = task_spec(dir, engine);
        let _init = StoreHandle::init_new(
            spec.clone(),
            clock.clone(),
            TASK_SCHEMA,
            init_task_meta,
            None,
        )
        .expect("init");

        let handle = StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
            .expect("open")
            .with_fault(Arc::new(|pt| {
                if pt == FaultPoint::MidTransactionBeforeCommit {
                    Err(StoreError::Forbidden("mid-tx policy denied".into()))
                } else {
                    Ok(())
                }
            }));

        let res = handle.run_tx_reconcile(
            verify_task_meta,
            |db, now_ms| {
                db.execute(
                    "INSERT INTO task_handoffs (task_id, state, updated_at_ms) VALUES ('t-mid', 'submitted', ?1)",
                    &[SqlValue::Integer(now_ms)],
                )?;
                db.execute(
                    "INSERT INTO task_keys (idem_key, task_id) VALUES ('k-mid', 't-mid')",
                    &[],
                )?;
                Ok(("t-mid".to_owned(), true))
            },
            |_| Ok(None),
        );
        assert!(
            matches!(res, Err(StoreError::Forbidden(_))),
            "{engine:?}: expected Forbidden, got {res:?}"
        );

        let reopened = StoreHandle::open_existing(spec, clock.clone(), verify_task_meta)
            .expect("reopen after mid-tx rollback");
        assert_eq!(
            count_rows(&reopened, "task_handoffs"),
            0,
            "{engine:?}: task_handoffs must have 0 rows after rollback"
        );
        assert_eq!(
            count_rows(&reopened, "task_keys"),
            0,
            "{engine:?}: task_keys must have 0 rows after rollback"
        );
    }
}

#[test]
fn post_commit_permission_error_distinguishes_committed_state_and_retains_cause() {
    let temp = TempDir::new("post-commit-perm");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let spec = task_spec(dir, engine);
        let _init = StoreHandle::init_new(
            spec.clone(),
            clock.clone(),
            TASK_SCHEMA,
            init_task_meta,
            None,
        )
        .expect("init");

        let cause = "post-commit chmod failed";
        let handle = StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
            .expect("open")
            .with_fault(Arc::new(move |pt| {
                if pt == FaultPoint::PostCommitPermissionCheck {
                    Err(StoreError::Forbidden(cause.into()))
                } else {
                    Ok(())
                }
            }));

        let res = handle.run_tx_reconcile(
            verify_task_meta,
            |db, now_ms| {
                db.execute(
                    "INSERT INTO task_handoffs (task_id, state, updated_at_ms) VALUES ('t-pc-1', 'submitted', ?1)",
                    &[SqlValue::Integer(now_ms)],
                )?;
                db.execute(
                    "INSERT INTO task_keys (idem_key, task_id) VALUES ('k-pc-1', 't-pc-1')",
                    &[],
                )?;
                Ok(("t-pc-1".to_owned(), false))
            },
            |_| Ok(None),
        );

        // Preserve committed state, Forbidden error type, and underlying cause verification.
        assert!(
            matches!(
                res,
                Err(StoreError::PostCommit { ref cause })
                    if matches!(cause.as_ref(), StoreError::Forbidden(_))
            ),
            "{engine:?}: expected PostCommit wrapping Forbidden preserving post-commit error, got {res:?}"
        );
        let err_text = res.unwrap_err().to_string();
        assert!(
            err_text.contains(cause),
            "{engine:?}: error must retain original cause '{cause}', got '{err_text}'"
        );

        // Verify both tables durably persisted 1 row each on reopen.
        let reopened = StoreHandle::open_existing(spec, clock.clone(), verify_task_meta)
            .expect("reopen after post-commit permission error");
        assert_eq!(count_rows(&reopened, "task_handoffs"), 1);
        assert_eq!(count_rows(&reopened, "task_keys"), 1);

        // Idempotent retry with the same key returns the original ID without duplicating.
        let retry = reopened
            .run_tx_reconcile(
                verify_task_meta,
                |db, now_ms| {
                    let existing = db.query(
                        "SELECT task_id FROM task_keys WHERE idem_key = 'k-pc-1'",
                        &[],
                    )?;
                    if let Some(id) = existing
                        .first()
                        .and_then(|r| r.first())
                        .and_then(SqlValue::as_text)
                    {
                        return Ok((id.to_owned(), false));
                    }
                    db.execute(
                        "INSERT INTO task_handoffs (task_id, state, updated_at_ms) VALUES ('t-pc-dup', 'submitted', ?1)",
                        &[SqlValue::Integer(now_ms)],
                    )?;
                    db.execute(
                        "INSERT INTO task_keys (idem_key, task_id) VALUES ('k-pc-1', 't-pc-dup')",
                        &[],
                    )?;
                    Ok(("t-pc-dup".to_owned(), false))
                },
                |_| Ok(None),
            )
            .expect("idempotent retry");
        assert_eq!(retry.value, "t-pc-1");
        assert_eq!(count_rows(&reopened, "task_handoffs"), 1);
        assert_eq!(count_rows(&reopened, "task_keys"), 1);

        // RED check: using the existing API, bare `Forbidden("post-commit chmod failed")`
        // must NOT be indistinguishable from a pre-commit rolled-back `Forbidden`.
        // The error message must explicitly indicate the transaction already committed.
        let lower = err_text.to_ascii_lowercase();
        assert!(
            lower.contains("committed") || lower.contains("after commit"),
            "{engine:?}: post-commit Forbidden must distinguish committed state (not bare '{err_text}')"
        );
    }
}

#[test]
fn uncertain_commit_reconcile_success_returns_original_id_and_failure_stays_unknown() {
    let temp = TempDir::new("reconcile-paths");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let spec = task_spec(dir, engine);
        let _init = StoreHandle::init_new(
            spec.clone(),
            clock.clone(),
            TASK_SCHEMA,
            init_task_meta,
            None,
        )
        .expect("init");

        // Subcase A: uncertain reply after commit succeeds, reconcile finds key and returns original ID.
        let fired_ok = Arc::new(AtomicBool::new(false));
        let fired_ok_c = fired_ok.clone();
        let h_ok = StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
            .expect("open")
            .with_fault(Arc::new(move |pt| {
                if pt == FaultPoint::AfterCommitBeforeReplyUnknownOutcome
                    && !fired_ok_c.swap(true, Ordering::SeqCst)
                {
                    Err(StoreError::Io("reply dropped after commit".into()))
                } else {
                    Ok(())
                }
            }));
        let out_ok = h_ok
            .run_tx_reconcile(
                verify_task_meta,
                |db, now_ms| {
                    db.execute(
                        "INSERT INTO task_handoffs (task_id, state, updated_at_ms) VALUES ('t-rec-ok', 'submitted', ?1)",
                        &[SqlValue::Integer(now_ms)],
                    )?;
                    db.execute(
                        "INSERT INTO task_keys (idem_key, task_id) VALUES ('k-rec-ok', 't-rec-ok')",
                        &[],
                    )?;
                    Ok(("t-rec-ok".to_owned(), true))
                },
                |db| {
                    let rows = db.query(
                        "SELECT task_id FROM task_keys WHERE idem_key = 'k-rec-ok'",
                        &[],
                    )?;
                    Ok(rows
                        .first()
                        .and_then(|r| r.first())
                        .and_then(SqlValue::as_text)
                        .map(|id| (id.to_owned(), true)))
                },
            )
            .expect("reconcile success returns original id");
        assert_eq!(out_ok.value, "t-rec-ok");
        assert_eq!(count_rows(&h_ok, "task_handoffs"), 1);
        assert_eq!(count_rows(&h_ok, "task_keys"), 1);

        // Subcase B: uncertain reply after commit, reconcile reopen fails -> OutcomeUnknown.
        let fired_fail = Arc::new(AtomicBool::new(false));
        let fired_fail_c = fired_fail.clone();
        let h_fail = StoreHandle::open_existing(spec, clock.clone(), verify_task_meta)
            .expect("open")
            .with_fault(Arc::new(move |pt| {
                if pt == FaultPoint::AfterCommitBeforeReplyUnknownOutcome
                    && !fired_fail_c.swap(true, Ordering::SeqCst)
                {
                    Err(StoreError::Io("reply dropped after commit".into()))
                } else if pt == FaultPoint::DuringReconcileReopen {
                    Err(StoreError::Io("reconcile reopen failed".into()))
                } else {
                    Ok(())
                }
            }));
        let res_fail = h_fail.run_tx_reconcile(
            verify_task_meta,
            |db, now_ms| {
                db.execute(
                    "INSERT INTO task_handoffs (task_id, state, updated_at_ms) VALUES ('t-rec-fail', 'submitted', ?1)",
                    &[SqlValue::Integer(now_ms)],
                )?;
                db.execute(
                    "INSERT INTO task_keys (idem_key, task_id) VALUES ('k-rec-fail', 't-rec-fail')",
                    &[],
                )?;
                Ok(("t-rec-fail".to_owned(), true))
            },
            |_| Ok(None),
        );
        assert!(
            matches!(res_fail, Err(StoreError::OutcomeUnknown(_))),
            "{engine:?}: failed reconcile must preserve OutcomeUnknown, got {res_fail:?}"
        );
    }
}

#[test]
fn integrity_check_copy_refuses_same_path_without_modifying_source() {
    let temp = TempDir::new("integrity-copy-same");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let spec = task_spec(dir.clone(), engine);
        let _init = StoreHandle::init_new(spec, clock.clone(), TASK_SCHEMA, init_task_meta, None)
            .expect("init");

        let db_path = dir.join("handoff.sqlite3");
        let original_bytes = fs::read(&db_path).expect("read original db");

        let same_res = integrity_check_copy(&db_path, &db_path);
        assert!(
            same_res.is_err(),
            "{engine:?}: integrity_check_copy must refuse same src and copy path, got {same_res:?}"
        );
        assert_eq!(
            fs::read(&db_path).expect("read db after same-path call"),
            original_bytes,
            "{engine:?}: source database must remain unchanged"
        );
    }
}

#[test]
fn integrity_check_copy_refuses_existing_destination_without_modifying_files() {
    let temp = TempDir::new("integrity-copy-existing");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let spec = task_spec(dir.clone(), engine);
        let _init = StoreHandle::init_new(spec, clock.clone(), TASK_SCHEMA, init_task_meta, None)
            .expect("init");

        let db_path = dir.join("handoff.sqlite3");
        let original_bytes = fs::read(&db_path).expect("read original db");

        let copy_dir = temp.sub(&format!("existing-dir-{}", engine.as_str()));
        fs::create_dir(&copy_dir).expect("mkdir existing copy dir");
        fs::set_permissions(
            &copy_dir,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .expect("chmod 0700 existing copy dir");
        let existing_copy = copy_dir.join(format!("existing-{}.sqlite3", engine.as_str()));
        let sentinel = b"do-not-overwrite-sentinel";
        fs::write(&existing_copy, sentinel).expect("write sentinel");
        let exists_res = integrity_check_copy(&db_path, &existing_copy);
        assert!(
            exists_res.is_err(),
            "{engine:?}: integrity_check_copy must refuse existing destination, got {exists_res:?}"
        );
        assert_eq!(
            fs::read(&existing_copy).expect("read sentinel after call"),
            sentinel,
            "{engine:?}: existing destination file must remain unchanged"
        );
        assert_eq!(
            fs::read(&db_path).expect("read db after existing-dest call"),
            original_bytes,
            "{engine:?}: source database must remain unchanged"
        );
    }
}

#[test]
fn integrity_check_copy_refuses_symlink_destination_pointing_to_source() {
    let temp = TempDir::new("integrity-copy-symlink");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let spec = task_spec(dir.clone(), engine);
        let _init = StoreHandle::init_new(spec, clock.clone(), TASK_SCHEMA, init_task_meta, None)
            .expect("init");

        let db_path = dir.join("handoff.sqlite3");
        let original_bytes = fs::read(&db_path).expect("read original db");

        let copy_dir = temp.sub(&format!("link-dir-{}", engine.as_str()));
        fs::create_dir(&copy_dir).expect("mkdir link copy dir");
        fs::set_permissions(
            &copy_dir,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .expect("chmod 0700 link copy dir");
        let link_copy = copy_dir.join(format!("link-{}.sqlite3", engine.as_str()));
        std::os::unix::fs::symlink(&db_path, &link_copy).expect("create symlink");
        let link_res = integrity_check_copy(&db_path, &link_copy);
        assert!(
            link_res.is_err(),
            "{engine:?}: integrity_check_copy must refuse symlink destination, got {link_res:?}"
        );
        let link_meta = fs::symlink_metadata(&link_copy).expect("symlink must still exist");
        assert!(
            link_meta.file_type().is_symlink(),
            "{engine:?}: destination symlink must remain intact"
        );
        assert_eq!(
            fs::read(&db_path).expect("read db after symlink-dest call"),
            original_bytes,
            "{engine:?}: source database must remain unchanged"
        );
    }
}

#[test]
fn integrity_check_copy_succeeds_for_fresh_destination_without_modifying_source() {
    let temp = TempDir::new("integrity-copy-fresh");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let spec = task_spec(dir.clone(), engine);
        let _init = StoreHandle::init_new(spec, clock.clone(), TASK_SCHEMA, init_task_meta, None)
            .expect("init");

        let db_path = dir.join("handoff.sqlite3");
        let original_bytes = fs::read(&db_path).expect("read original db");

        let copy_dir = temp.sub(&format!("fresh-dir-{}", engine.as_str()));
        fs::create_dir(&copy_dir).expect("mkdir fresh copy dir");
        fs::set_permissions(
            &copy_dir,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .expect("chmod 0700 fresh copy dir");
        let fresh_copy = copy_dir.join(format!("fresh-{}.sqlite3", engine.as_str()));
        let res = integrity_check_copy(&db_path, &fresh_copy);
        assert_eq!(
            res.expect("integrity_check_copy on fresh destination"),
            "ok",
            "{engine:?}: expected ok on fresh copy"
        );
        assert_eq!(
            fs::read(&db_path).expect("read db after fresh copy check"),
            original_bytes,
            "{engine:?}: source database must remain unchanged"
        );
    }
}

#[test]
fn init_new_missing_required_table_must_not_mark_format_ready() {
    let temp = TempDir::new("init-missing-table");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let spec = task_spec(dir.clone(), engine);
        let res = StoreHandle::init_new(
            spec,
            clock.clone(),
            TASK_SCHEMA_MISSING_KEYS,
            init_task_meta,
            None,
        );
        assert!(
            res.is_err(),
            "{engine:?}: init_new must fail when a required table is missing"
        );
        if let Ok(marker) = FormatMarker::read(&dir, "format") {
            assert_ne!(
                marker.stage,
                FormatStage::Ready,
                "{engine:?}: format marker must not become Ready when a required table is missing"
            );
        }
    }
}

#[test]
fn sync_dir_rejects_regular_file() {
    let temp = TempDir::new("sync-dir-file");
    let regular = temp.sub("plain-file");
    fs::write(&regular, b"not-a-directory").expect("write regular file");
    let res = sync_dir(&regular);
    assert!(
        matches!(res, Err(StoreError::Io(_)) | Err(StoreError::Forbidden(_))),
        "sync_dir must reject regular files, got {res:?}"
    );
}

#[test]
fn new_connection_reads_pragmas_before_probe_capabilities() {
    let temp = TempDir::new("pragmas-before-probe");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let spec = task_spec(dir, engine);
        let _init = StoreHandle::init_new(
            spec.clone(),
            clock.clone(),
            TASK_SCHEMA,
            init_task_meta,
            None,
        )
        .expect("init");

        // Check PRAGMAs directly on two fresh connections BEFORE calling probe_capabilities().
        for round in 0..2 {
            let handle = StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
                .expect("open fresh connection");
            let (mode, secure_delete) = handle
                .with_engine_checked(verify_task_meta, |db| {
                    let mode_rows = db.query("PRAGMA journal_mode", &[])?;
                    let mode = mode_rows
                        .first()
                        .and_then(|r| r.first())
                        .and_then(SqlValue::as_text)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let sd_rows = db.query("PRAGMA secure_delete", &[])?;
                    let sd = sd_rows
                        .first()
                        .and_then(|r| r.first())
                        .and_then(SqlValue::as_i64);
                    Ok((mode, sd))
                })
                .expect("read pragmas");
            assert_eq!(
                mode, "delete",
                "{engine:?} round {round}: journal_mode must be 'delete' before probe"
            );
            assert_eq!(
                secure_delete,
                Some(1),
                "{engine:?} round {round}: secure_delete must be 1 before probe"
            );
        }
    }
}

#[test]
fn outcome_unknown_retry_with_same_key_yields_single_row() {
    let temp = TempDir::new("unknown-retry-single");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let spec = task_spec(dir, engine);
        let _init = StoreHandle::init_new(
            spec.clone(),
            clock.clone(),
            TASK_SCHEMA,
            init_task_meta,
            None,
        )
        .expect("init");

        let fired = Arc::new(AtomicBool::new(false));
        let fired_c = fired.clone();
        let h_unk = StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
            .expect("open")
            .with_fault(Arc::new(move |pt| {
                if pt == FaultPoint::AfterCommitBeforeReplyUnknownOutcome
                    && !fired_c.swap(true, Ordering::SeqCst)
                {
                    Err(StoreError::Io("reply lost after commit".into()))
                } else if pt == FaultPoint::DuringReconcileReopen {
                    Err(StoreError::Io("reconcile reopen failed".into()))
                } else {
                    Ok(())
                }
            }));

        let first = h_unk.run_tx_reconcile(
            verify_task_meta,
            |db, now_ms| {
                db.execute(
                    "INSERT INTO task_handoffs (task_id, state, updated_at_ms) VALUES ('t-unk-1', 'submitted', ?1)",
                    &[SqlValue::Integer(now_ms)],
                )?;
                db.execute(
                    "INSERT INTO task_keys (idem_key, task_id) VALUES ('k-unk-retry', 't-unk-1')",
                    &[],
                )?;
                Ok(("t-unk-1".to_owned(), true))
            },
            |_| Ok(None),
        );
        assert!(
            matches!(first, Err(StoreError::OutcomeUnknown(_))),
            "{engine:?}: expected OutcomeUnknown, got {first:?}"
        );

        let reopened = StoreHandle::open_existing(spec, clock.clone(), verify_task_meta)
            .expect("reopen after OutcomeUnknown");
        let retry = reopened
            .run_tx_reconcile(
                verify_task_meta,
                |db, now_ms| {
                    let existing = db.query(
                        "SELECT task_id FROM task_keys WHERE idem_key = 'k-unk-retry'",
                        &[],
                    )?;
                    if let Some(id) = existing
                        .first()
                        .and_then(|r| r.first())
                        .and_then(SqlValue::as_text)
                    {
                        return Ok((id.to_owned(), false));
                    }
                    db.execute(
                        "INSERT INTO task_handoffs (task_id, state, updated_at_ms) VALUES ('t-unk-dup', 'submitted', ?1)",
                        &[SqlValue::Integer(now_ms)],
                    )?;
                    db.execute(
                        "INSERT INTO task_keys (idem_key, task_id) VALUES ('k-unk-retry', 't-unk-dup')",
                        &[],
                    )?;
                    Ok(("t-unk-dup".to_owned(), true))
                },
                |_| Ok(None),
            )
            .expect("retry with same key");
        assert_eq!(retry.value, "t-unk-1");
        assert_eq!(count_rows(&reopened, "task_handoffs"), 1);
        assert_eq!(count_rows(&reopened, "task_keys"), 1);
    }
}

#[test]
fn outcome_unknown_reconcile_metadata_or_key_query_failure_stays_unknown() {
    let temp = TempDir::new("unknown-rec-meta-key");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let spec = task_spec(dir, engine);
        let _init = StoreHandle::init_new(
            spec.clone(),
            clock.clone(),
            TASK_SCHEMA,
            init_task_meta,
            None,
        )
        .expect("init");

        // Subcase A: verify_meta fails during reconcile reopen -> OutcomeUnknown.
        let meta_calls = Arc::new(AtomicU64::new(0));
        let meta_calls_c = meta_calls.clone();
        let fired_a = Arc::new(AtomicBool::new(false));
        let fired_a_c = fired_a.clone();
        let h_meta = StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
            .expect("open")
            .with_fault(Arc::new(move |pt| {
                if pt == FaultPoint::AfterCommitBeforeReplyUnknownOutcome
                    && !fired_a_c.swap(true, Ordering::SeqCst)
                {
                    Err(StoreError::Io("reply lost after commit".into()))
                } else {
                    Ok(())
                }
            }));
        let res_meta = h_meta.run_tx_reconcile(
            move |db, marker| {
                let n = meta_calls_c.fetch_add(1, Ordering::SeqCst);
                if n >= 1 {
                    return Err(StoreError::Corrupt("metadata check failed on reconcile".into()));
                }
                verify_task_meta(db, marker)
            },
            |db, now_ms| {
                db.execute(
                    "INSERT INTO task_handoffs (task_id, state, updated_at_ms) VALUES ('t-meta-unk', 'submitted', ?1)",
                    &[SqlValue::Integer(now_ms)],
                )?;
                Ok(("t-meta-unk".to_owned(), true))
            },
            |_| Ok(None),
        );
        assert!(
            matches!(res_meta, Err(StoreError::OutcomeUnknown(_))),
            "{engine:?}: metadata failure during reconcile must stay OutcomeUnknown, got {res_meta:?}"
        );

        // Subcase B: reconcile key lookup returns error -> OutcomeUnknown.
        let fired_b = Arc::new(AtomicBool::new(false));
        let fired_b_c = fired_b.clone();
        let h_key = StoreHandle::open_existing(spec, clock.clone(), verify_task_meta)
            .expect("open")
            .with_fault(Arc::new(move |pt| {
                if pt == FaultPoint::AfterCommitBeforeReplyUnknownOutcome
                    && !fired_b_c.swap(true, Ordering::SeqCst)
                {
                    Err(StoreError::Io("reply lost after commit".into()))
                } else {
                    Ok(())
                }
            }));
        let res_key = h_key.run_tx_reconcile(
            verify_task_meta,
            |db, now_ms| {
                db.execute(
                    "INSERT INTO task_handoffs (task_id, state, updated_at_ms) VALUES ('t-key-unk', 'submitted', ?1)",
                    &[SqlValue::Integer(now_ms)],
                )?;
                Ok(("t-key-unk".to_owned(), true))
            },
            |_| Err(StoreError::Corrupt("key index unreadable".into())),
        );
        assert!(
            matches!(res_key, Err(StoreError::OutcomeUnknown(_))),
            "{engine:?}: key lookup error during reconcile must stay OutcomeUnknown, got {res_key:?}"
        );
    }
}
