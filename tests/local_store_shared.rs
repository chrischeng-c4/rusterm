//! Isolated qualification tests for the reusable `rusterm::local_store` primitives.
//!
//! Uses a task-handoff-style schema (`handoff.sqlite3`, `handoff.lock`, `task_handoffs`,
//! `task_keys`) completely separate from mailbox tables (`#502` / `#503` isolation).

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusterm::local_store::{
    ensure_private_dir, ensure_private_side_files, integrity_check_copy, read_bell_nonce,
    refuse_existing_store_files, sync_dir, touch_bell, CancelFlag, Clock, EngineKind, FaultPoint,
    FormatMarker, LockWait, ManualClock, SqlEngine, SqlValue, StoreError, StoreHandle, StoreLock,
    StoreSpec,
};

const BOTH_ENGINES: [EngineKind; 2] = [EngineKind::Rsqlite, EngineKind::Rusqlite];
const CHANNEL: &str = "shared-store-test";
const BASE_MS: i64 = 1_767_000_000_000;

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

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = home::home().join(format!("ls-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        Self(dir)
    }

    fn sub(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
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

#[test]
fn shared_store_isolated_task_schema_tx_reconcile_and_bell_reporting() {
    let temp = TempDir::new("task-schema");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let spec = task_spec(dir.clone(), engine);
        let handle = StoreHandle::init_new(
            spec.clone(),
            clock.clone(),
            TASK_SCHEMA,
            init_task_meta,
            None,
        )
        .expect("init_new task store");

        // Pre-commit busy retry (2 transient failures, then commits once).
        let busy_left = Arc::new(AtomicU64::new(2));
        let busy_c = busy_left.clone();
        let busy_handle = StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
            .expect("open")
            .with_fault(Arc::new(move |pt| {
                if pt == FaultPoint::PreCommitBusy && busy_c.load(Ordering::SeqCst) > 0 {
                    busy_c.fetch_sub(1, Ordering::SeqCst);
                    Err(StoreError::Busy("transient busy".into()))
                } else {
                    Ok(())
                }
            }));
        let out = busy_handle
            .run_tx_reconcile(
                verify_task_meta,
                |db, now_ms| {
                    db.execute(
                        "INSERT INTO task_handoffs (task_id, state, updated_at_ms) VALUES ('t-1', 'submitted', ?1)",
                        &[SqlValue::Integer(now_ms)],
                    )?;
                    db.execute(
                        "INSERT INTO task_keys (idem_key, task_id) VALUES ('k-1', 't-1')",
                        &[],
                    )?;
                    Ok(("t-1".to_owned(), true))
                },
                |_| Ok(None),
            )
            .expect("transient busy succeeds");
        assert_eq!(out.value, "t-1");
        assert_eq!(busy_left.load(Ordering::SeqCst), 0);
        assert!(out.bell_error.is_none());
        let bell_after_first = read_bell_nonce(&dir, "bell").expect("bell nonce");
        assert!(bell_after_first >= 2);

        // Uncertain commit where commit actually succeeded on disk before reply dropped.
        let fired = Arc::new(AtomicBool::new(false));
        let fired_c = fired.clone();
        let rec_handle = StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
            .expect("open")
            .with_fault(Arc::new(move |pt| {
                if pt == FaultPoint::AfterCommitBeforeReplyUnknownOutcome
                    && !fired_c.swap(true, Ordering::SeqCst)
                {
                    Err(StoreError::Io("reply lost".into()))
                } else {
                    Ok(())
                }
            }));
        let rec_out = rec_handle
            .run_tx_reconcile(
                verify_task_meta,
                |db, now_ms| {
                    db.execute(
                        "INSERT INTO task_handoffs (task_id, state, updated_at_ms) VALUES ('t-2', 'submitted', ?1)",
                        &[SqlValue::Integer(now_ms)],
                    )?;
                    db.execute(
                        "INSERT INTO task_keys (idem_key, task_id) VALUES ('k-2', 't-2')",
                        &[],
                    )?;
                    Ok(("t-2".to_owned(), true))
                },
                |db| {
                    let rows = db.query(
                        "SELECT task_id FROM task_keys WHERE idem_key = 'k-2'",
                        &[],
                    )?;
                    Ok(rows
                        .first()
                        .and_then(|r| r.first())
                        .and_then(SqlValue::as_text)
                        .map(|id| (id.to_owned(), true)))
                },
            )
            .expect("reconciled in-lock");
        assert_eq!(rec_out.value, "t-2");

        // Uncertain commit where commit did NOT happen returns OutcomeUnknown.
        let unc_fired = Arc::new(AtomicBool::new(false));
        let unc_c = unc_fired.clone();
        let unc_handle = StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
            .expect("open")
            .with_fault(Arc::new(move |pt| {
                if pt == FaultPoint::DuringCommitUnknownOutcome
                    && !unc_c.swap(true, Ordering::SeqCst)
                {
                    Err(StoreError::Io("commit failed".into()))
                } else {
                    Ok(())
                }
            }));
        let unc_res = unc_handle.run_tx_reconcile(
            verify_task_meta,
            |db, now_ms| {
                db.execute(
                    "INSERT INTO task_handoffs (task_id, state, updated_at_ms) VALUES ('t-3', 'submitted', ?1)",
                    &[SqlValue::Integer(now_ms)],
                )?;
                Ok(("t-3".to_owned(), true))
            },
            |_| Ok(None),
        );
        assert!(matches!(unc_res, Err(StoreError::OutcomeUnknown(_))));

        // PostCommitBeforeBell failure MUST be reported in TxOutcome.bell_error while commit stays durable.
        let bell_fail_handle =
            StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
                .expect("open")
                .with_fault(Arc::new(|pt| {
                    if pt == FaultPoint::PostCommitBeforeBell {
                        Err(StoreError::Io("disk full on bell".into()))
                    } else {
                        Ok(())
                    }
                }));
        let bell_out = bell_fail_handle
            .run_tx_reconcile(
                verify_task_meta,
                |db, now_ms| {
                    db.execute(
                        "INSERT INTO task_handoffs (task_id, state, updated_at_ms) VALUES ('t-4', 'submitted', ?1)",
                        &[SqlValue::Integer(now_ms)],
                    )?;
                    Ok(("t-4".to_owned(), true))
                },
                |_| Ok(None),
            )
            .expect("commit stays durable even if bell fails");
        assert!(
            bell_out.bell_error.is_some(),
            "{engine:?}: bell failure must be reported in TxOutcome.bell_error"
        );

        // Atomic touch_bell advances monotonically and corrupt/empty bell fails loudly.
        let n1 = touch_bell(&dir, "bell").expect("touch 1");
        let n2 = touch_bell(&dir, "bell").expect("touch 2");
        assert_eq!(n2, n1 + 1);
        fs::write(dir.join("bell"), b"").expect("corrupt empty bell");
        fs::set_permissions(dir.join("bell"), fs::Permissions::from_mode(0o600)).expect("chmod");
        assert!(
            read_bell_nonce(&dir, "bell").is_err(),
            "{engine:?}: empty bell must not silently reset to 0"
        );
        assert!(
            touch_bell(&dir, "bell").is_err(),
            "{engine:?}: touch_bell must refuse to overwrite corrupt bell with 1"
        );

        // Verify copy integrity check returns ok inside a dedicated 0700 directory.
        let copy_dir = temp.sub(&format!("chk-dir-{}", engine.as_str()));
        fs::create_dir(&copy_dir).expect("mkdir copy dir");
        fs::set_permissions(&copy_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        let copy = copy_dir.join(format!("chk-{}.sqlite3", engine.as_str()));
        assert_eq!(
            integrity_check_copy(&dir.join("handoff.sqlite3"), &copy).expect("integrity"),
            "ok"
        );
        let _ = handle;
    }
}

#[test]
fn shared_store_lock_deadline_cancellation_and_journal_guards() {
    let temp = TempDir::new("lock-journal");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let spec = task_spec(dir.clone(), engine);
        let _handle = StoreHandle::init_new(
            spec.clone(),
            clock.clone(),
            TASK_SCHEMA,
            init_task_meta,
            None,
        )
        .expect("init");

        // Hold lock from current thread -> separate thread hits deadline cleanly.
        let held = StoreLock::acquire(&dir, "handoff.lock", &LockWait::default()).expect("lock");
        let dir_c = dir.clone();
        let start = Instant::now();
        let busy_res = std::thread::spawn(move || {
            StoreLock::acquire(
                &dir_c,
                "handoff.lock",
                &LockWait::with_timeout(Duration::from_millis(100)),
            )
        })
        .join()
        .expect("join");
        assert!(matches!(busy_res, Err(StoreError::Busy(_))));
        assert!(start.elapsed() < Duration::from_secs(1));

        // Cooperative cancellation interrupts wait well before deadline.
        let cancel = CancelFlag::new();
        let cancel_c = cancel.clone();
        let dir_c2 = dir.clone();
        let c_start = Instant::now();
        let cancel_res = std::thread::spawn(move || {
            let trigger = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(40));
                cancel_c.cancel();
            });
            let r = StoreLock::acquire(
                &dir_c2,
                "handoff.lock",
                &LockWait::with_timeout(Duration::from_secs(5)).with_cancel(cancel),
            );
            trigger.join().expect("trigger join");
            r
        })
        .join()
        .expect("join");
        assert!(matches!(cancel_res, Err(StoreError::Cancelled(_))));
        assert!(c_start.elapsed() < Duration::from_secs(1));
        drop(held);

        // Symlinked -journal refused before opening DB.
        let target = temp.sub(&format!("outside-journal-{}", engine.as_str()));
        fs::write(&target, b"not-a-journal").expect("write target");
        let jpath = dir.join("handoff.sqlite3-journal");
        symlink(&target, &jpath).expect("symlink journal");
        let sym_res = StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta);
        assert!(matches!(sym_res, Err(StoreError::Forbidden(_))));
        fs::remove_file(&jpath).expect("remove symlink");

        // Permissive 0644 -journal tightened to 0600 on open/guard.
        fs::write(&jpath, b"").expect("write empty journal");
        fs::set_permissions(&jpath, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        let _ = StoreHandle::open_existing(spec, clock.clone(), verify_task_meta).expect("open");
        if let Ok(meta) = fs::symlink_metadata(&jpath) {
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }
    }
}

#[test]
fn uncertain_commit_reconcile_io_or_busy_preserves_outcome_unknown() {
    let temp = TempDir::new("reconcile-unknown");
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

        for commit_pt in [
            FaultPoint::DuringCommitUnknownOutcome,
            FaultPoint::AfterCommitBeforeReplyUnknownOutcome,
        ] {
            for rec_kind in ["io", "busy"] {
                let fired = Arc::new(AtomicBool::new(false));
                let fired_c = fired.clone();
                let rec_hit = Arc::new(AtomicBool::new(false));
                let rec_hit_c = rec_hit.clone();
                let handle =
                    StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
                        .expect("open")
                        .with_fault(Arc::new(move |pt| {
                            if pt == commit_pt && !fired_c.swap(true, Ordering::SeqCst) {
                                Err(StoreError::Io("commit outcome lost".into()))
                            } else if pt == FaultPoint::DuringReconcileReopen {
                                rec_hit_c.store(true, Ordering::SeqCst);
                                if rec_kind == "io" {
                                    Err(StoreError::Io("reopen io failed".into()))
                                } else {
                                    Err(StoreError::Busy("reopen busy".into()))
                                }
                            } else {
                                Ok(())
                            }
                        }));
                let res = handle.run_tx_reconcile(
                    verify_task_meta,
                    |db, now_ms| {
                        db.execute(
                            "INSERT INTO task_handoffs (task_id, state, updated_at_ms) VALUES (?1, 'submitted', ?2)",
                            &[
                                SqlValue::Text(format!("t-{commit_pt:?}-{rec_kind}")),
                                SqlValue::Integer(now_ms),
                            ],
                        )?;
                        Ok(("ok".to_owned(), true))
                    },
                    |_| Ok(None),
                );
                assert!(
                    rec_hit.load(Ordering::SeqCst),
                    "{engine:?} {commit_pt:?}/{rec_kind}: DuringReconcileReopen fault must be reached"
                );
                assert!(
                    matches!(res, Err(StoreError::OutcomeUnknown(_))),
                    "{engine:?} {commit_pt:?}/{rec_kind}: expected OutcomeUnknown, got {res:?}"
                );
            }
        }
    }
}

#[test]
fn prior_busy_does_not_mask_final_outcome() {
    let temp = TempDir::new("prior-busy");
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

        // 1 transient PreCommitBusy followed by DuringCommitUnknownOutcome -> OutcomeUnknown.
        let busy_left = Arc::new(AtomicU64::new(1));
        let busy_c = busy_left.clone();
        let h1 = StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
            .expect("open")
            .with_fault(Arc::new(move |pt| {
                if pt == FaultPoint::PreCommitBusy && busy_c.load(Ordering::SeqCst) > 0 {
                    busy_c.fetch_sub(1, Ordering::SeqCst);
                    Err(StoreError::Busy("transient busy".into()))
                } else if pt == FaultPoint::DuringCommitUnknownOutcome {
                    Err(StoreError::Io("commit lost".into()))
                } else {
                    Ok(())
                }
            }));
        let r1 = h1.run_tx_reconcile(verify_task_meta, |_, _| Ok(((), false)), |_| Ok(None));
        assert!(
            matches!(r1, Err(StoreError::OutcomeUnknown(_))),
            "{engine:?}: prior Busy must not mask OutcomeUnknown, got {r1:?}"
        );

        // 1 transient PreCommitBusy followed by Conflict -> Conflict.
        let busy_left2 = Arc::new(AtomicU64::new(1));
        let busy_c2 = busy_left2.clone();
        let h2 = StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
            .expect("open")
            .with_fault(Arc::new(move |pt| {
                if pt == FaultPoint::PreCommitBusy && busy_c2.load(Ordering::SeqCst) > 0 {
                    busy_c2.fetch_sub(1, Ordering::SeqCst);
                    Err(StoreError::Busy("transient busy".into()))
                } else {
                    Ok(())
                }
            }));
        let r2: Result<rusterm::local_store::TxOutcome<()>, StoreError> = h2.run_tx_reconcile(
            verify_task_meta,
            |_, _| Err(StoreError::Conflict("domain conflict".into())),
            |_| Ok(None),
        );
        assert!(
            matches!(r2, Err(StoreError::Conflict(_))),
            "{engine:?}: prior Busy must not mask Conflict, got {r2:?}"
        );
    }
}

#[test]
fn sync_dir_and_metadata_errors_not_ignored_or_treated_as_missing() {
    let temp = TempDir::new("fs-errors");
    let missing_dir = temp.sub("does-not-exist");
    assert!(
        matches!(sync_dir(&missing_dir), Err(StoreError::Io(_))),
        "sync_dir on missing dir must return Io error"
    );

    let not_a_dir = temp.sub("not-a-dir");
    fs::write(&not_a_dir, b"regular-file").expect("write file");
    assert!(
        matches!(read_bell_nonce(&not_a_dir, "bell"), Err(StoreError::Io(_))),
        "read_bell_nonce on NotADirectory must return Io error, not Ok(0)"
    );
    assert!(
        matches!(
            ensure_private_side_files(&not_a_dir, "handoff.sqlite3"),
            Err(StoreError::Io(_))
        ),
        "ensure_private_side_files on NotADirectory must return Io error"
    );
    assert!(
        matches!(
            refuse_existing_store_files(&not_a_dir, "format", "handoff.sqlite3"),
            Err(StoreError::Io(_))
        ),
        "refuse_existing_store_files on NotADirectory must return Io error"
    );
    assert!(
        matches!(
            ensure_private_dir(&not_a_dir.join("sub")),
            Err(StoreError::Io(_))
        ),
        "ensure_private_dir under NotADirectory must return Io error"
    );

    // Non-root PermissionDenied check (skip cleanly if running as root).
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        let locked_parent = temp.sub("locked-parent");
        fs::create_dir_all(&locked_parent).expect("mkdir locked");
        fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o000)).expect("chmod 000");
        let bell_res = read_bell_nonce(&locked_parent, "bell");
        let side_res = ensure_private_side_files(&locked_parent, "handoff.sqlite3");
        let refuse_res = refuse_existing_store_files(&locked_parent, "format", "handoff.sqlite3");
        fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o700))
            .expect("restore 700");
        assert!(
            matches!(bell_res, Err(StoreError::Io(_))),
            "PermissionDenied bell must not become Ok(0): {bell_res:?}"
        );
        assert!(
            matches!(side_res, Err(StoreError::Io(_))),
            "PermissionDenied side files must not become Ok(()): {side_res:?}"
        );
        assert!(
            matches!(refuse_res, Err(StoreError::Io(_))),
            "PermissionDenied refuse_existing must not become Ok(()): {refuse_res:?}"
        );
    }
}

#[test]
fn per_request_cancel_is_independent_on_shared_handle() {
    let temp = TempDir::new("per-req-cancel");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let spec = task_spec(dir.clone(), engine);
        let handle = Arc::new(
            StoreHandle::init_new(spec, clock.clone(), TASK_SCHEMA, init_task_meta, None)
                .expect("init"),
        );

        let held = StoreLock::acquire(&dir, "handoff.lock", &LockWait::default()).expect("lock");
        let cancel_a = CancelFlag::new();
        let cancel_a_trigger = cancel_a.clone();
        let cancel_b = CancelFlag::new();

        let ha = handle.clone();
        let ta = std::thread::spawn(move || {
            let wait = LockWait::with_timeout(Duration::from_secs(5)).with_cancel(cancel_a);
            ha.run_tx_reconcile_with_wait(
                &wait,
                verify_task_meta,
                |_, _| Ok(("a".to_owned(), false)),
                |_| Ok(None),
            )
        });

        let hb = handle.clone();
        let tb = std::thread::spawn(move || {
            let wait = LockWait::with_timeout(Duration::from_secs(5)).with_cancel(cancel_b);
            hb.run_tx_reconcile_with_wait(
                &wait,
                verify_task_meta,
                |_, _| Ok(("b".to_owned(), false)),
                |_| Ok(None),
            )
        });

        std::thread::sleep(Duration::from_millis(40));
        cancel_a_trigger.cancel();
        let ra = ta.join().expect("join a");
        drop(held);
        let rb = tb.join().expect("join b");

        assert!(
            matches!(ra, Err(StoreError::Cancelled(_))),
            "{engine:?}: cancelled request A must return Cancelled, got {ra:?}"
        );
        assert!(
            matches!(rb, Ok(ref out) if out.value == "b"),
            "{engine:?}: uncancelled request B must succeed, got {rb:?}"
        );

        let rc = handle.run_tx_reconcile_with_wait(
            &LockWait::with_timeout(Duration::from_secs(2)),
            verify_task_meta,
            |_, _| Ok(("c".to_owned(), false)),
            |_| Ok(None),
        );
        assert!(
            matches!(rc, Ok(ref out) if out.value == "c"),
            "{engine:?}: subsequent request C must succeed, got {rc:?}"
        );
    }
}

#[test]
fn busy_root_causes_open_tables_post_commit_perms_and_timeout_cancel() {
    let temp = TempDir::new("busy-roots");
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

        // 1. Transient DuringOpenBusy and DuringVerifyTablesBusy must retry and succeed.
        for target_pt in [
            FaultPoint::DuringOpenBusy,
            FaultPoint::DuringVerifyTablesBusy,
        ] {
            let left = Arc::new(AtomicU64::new(2));
            let left_c = left.clone();
            let h = StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
                .expect("open")
                .with_fault(Arc::new(move |pt| {
                    if pt == target_pt && left_c.load(Ordering::SeqCst) > 0 {
                        left_c.fetch_sub(1, Ordering::SeqCst);
                        Err(StoreError::Busy("transient injected busy".into()))
                    } else {
                        Ok(())
                    }
                }));
            let out = h.run_tx_reconcile_with_wait(
                &LockWait::with_timeout(Duration::from_secs(2)),
                verify_task_meta,
                |_, _| Ok(("retried".to_owned(), false)),
                |_| Ok(None),
            );
            assert!(
                matches!(out, Ok(ref v) if v.value == "retried"),
                "{engine:?} {target_pt:?}: expected retry success, got {out:?}"
            );
            assert_eq!(
                left.load(Ordering::SeqCst),
                0,
                "{engine:?} {target_pt:?}: fault must be reached and retried"
            );
        }

        // 2. Persistent PreCommitBusy respects short LockWait timeout.
        let h_to = StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
            .expect("open")
            .with_fault(Arc::new(|pt| {
                if pt == FaultPoint::PreCommitBusy {
                    Err(StoreError::Busy("persistent busy".into()))
                } else {
                    Ok(())
                }
            }));
        let t0 = Instant::now();
        let to_res = h_to.run_tx_reconcile_with_wait(
            &LockWait::with_timeout(Duration::from_millis(120)),
            verify_task_meta,
            |_, _| Ok(((), false)),
            |_| Ok(None),
        );
        assert!(
            matches!(to_res, Err(StoreError::Busy(_))),
            "{engine:?}: expected Busy on timeout, got {to_res:?}"
        );
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "{engine:?}: persistent busy ignored deadline ({:?})",
            t0.elapsed()
        );

        // 3. Persistent PreCommitBusy respects CancelFlag promptly.
        let cancel = CancelFlag::new();
        let cancel_t = cancel.clone();
        let t1 = Instant::now();
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            cancel_t.cancel();
        });
        let c_res = h_to.run_tx_reconcile_with_wait(
            &LockWait::with_timeout(Duration::from_secs(5)).with_cancel(cancel),
            verify_task_meta,
            |_, _| Ok(((), false)),
            |_| Ok(None),
        );
        trigger.join().expect("join trigger");
        assert!(
            matches!(c_res, Err(StoreError::Cancelled(_))),
            "{engine:?}: expected Cancelled during busy retry, got {c_res:?}"
        );
        assert!(
            t1.elapsed() < Duration::from_secs(1),
            "{engine:?}: persistent busy ignored cancel ({:?})",
            t1.elapsed()
        );

        // 4. Post-commit permission check error must surface without swallowing,
        // AND the real write must remain durably committed upon reopen.
        let h_perm = StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
            .expect("open")
            .with_fault(Arc::new(|pt| {
                if pt == FaultPoint::PostCommitPermissionCheck {
                    Err(StoreError::Forbidden("post-commit chmod failed".into()))
                } else {
                    Ok(())
                }
            }));
        let perm_res = h_perm.run_tx_reconcile_with_wait(
            &LockWait::with_timeout(Duration::from_secs(2)),
            verify_task_meta,
            |db, now_ms| {
                db.execute(
                    "INSERT INTO task_handoffs (task_id, state, updated_at_ms) VALUES ('t-post-commit-perm', 'submitted', ?1)",
                    &[SqlValue::Integer(now_ms)],
                )?;
                Ok(("t-post-commit-perm".to_owned(), false))
            },
            |_| Ok(None),
        );
        assert!(
            matches!(
                perm_res,
                Err(StoreError::PostCommit { ref cause })
                    if matches!(cause.as_ref(), StoreError::Forbidden(msg) if msg.contains("post-commit chmod failed"))
            ),
            "{engine:?}: post-commit permission error must preserve committed state and Forbidden cause, got {perm_res:?}"
        );

        let reopen = StoreHandle::open_existing(spec.clone(), clock.clone(), verify_task_meta)
            .expect("reopen after post-commit permission error");
        let persisted = reopen
            .with_engine_checked(verify_task_meta, |db| {
                let rows = db.query(
                    "SELECT state FROM task_handoffs WHERE task_id = 't-post-commit-perm'",
                    &[],
                )?;
                Ok(rows
                    .first()
                    .and_then(|r| r.first())
                    .and_then(SqlValue::as_text)
                    .map(str::to_owned))
            })
            .expect("query persisted row after reopen");
        assert_eq!(
            persisted.as_deref(),
            Some("submitted"),
            "{engine:?}: committed write must persist on disk even when post-commit permission check fails"
        );
    }
}
