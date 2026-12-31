//! Standalone persistence acceptance fixture for #503 task receipts.
//!
//! Designed to be placed at `tests/task_receipts_persistence.rs` inside a
//! temporary combined checkout with #502's `rusterm::local_store` without
//! altering `Cargo.toml` or existing tests.
//! The three persistence/reopen/isolation tests exercise `PersistentReceiptStore`
//! directly; the fourth test retains explicit `MemoryStore::new()` fault controls
//! (`set_corrupt` / `set_unavailable`).

#[path = "support/home.rs"]
mod home;

use rusterm::local_store;

#[path = "../src/task_receipts/mod.rs"]
mod task_receipts;

#[path = "../src/task_receipts/persistent.rs"]
mod persistent;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use sha2::{Digest, Sha256};

use persistent::PersistentReceiptStore;
use task_receipts::evaluator::{
    evaluate_candidates, AgentLiveState, FakeTerminalOwner, InputBoxState, LiveTabSnapshot,
};
use task_receipts::git_verify::{PrLookupOutcome, PrVerifier};
use task_receipts::model::{
    AgentKind, AssignRequest, CallerContext, CallerRole, CheckOutcome, CheckRecord,
    CheckedRevision, EvidenceRef, LiveAgentInstance, LiveTargetResolver, PrHint, ReceiptError,
    ReportKind, ReviewRequest, ReviewVerdict, SubmitReportRequest, TabBinding, TaskState, WorkKind,
    WorkerTargetContext,
};
use task_receipts::service::TaskReceiptService;
use task_receipts::store::{MemoryStore, ReceiptStore};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let id = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = home::home().join(format!("rcpt-persist-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn ensure_private_db_dir(db_dir: &Path) {
    fs::create_dir_all(db_dir).expect("create db dir");
    fs::set_permissions(db_dir, fs::Permissions::from_mode(0o700)).expect("chmod db dir 0700");
}

/// Real persistent backend factory under test (#502 `local_store` + #503 adapter).
fn init_backend(db_dir: &Path) -> PersistentReceiptStore {
    ensure_private_db_dir(db_dir);
    let store = PersistentReceiptStore::init_new(db_dir.to_path_buf())
        .expect("init persistent receipt store");
    assert_eq!(
        store.handle().spec().engine,
        local_store::EngineKind::Rsqlite
    );
    assert_eq!(store.handle().spec().dir, db_dir);
    assert_eq!(store.handle().spec().db_file, persistent::DB_FILE);
    store
}

fn reopen_backend(db_dir: &Path) -> PersistentReceiptStore {
    PersistentReceiptStore::open_existing(db_dir.to_path_buf())
        .expect("reopen persistent receipt store")
}

fn open_second_handle(db_dir: &Path) -> PersistentReceiptStore {
    PersistentReceiptStore::open_existing(db_dir.to_path_buf())
        .expect("open second persistent receipt store handle")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn instance(kind: AgentKind, seed: u32, conv: &str) -> LiveAgentInstance {
    LiveAgentInstance {
        shell_pid: 70_000 + seed,
        shell_started_us: 1_735_470_000_000_000 + u64::from(seed) * 1000,
        agent_pid: 80_000 + seed,
        agent_started_us: 1_735_470_001_000_000 + u64::from(seed) * 1000,
        agent_kind: kind,
        conversation_id: Some(conv.to_owned()),
    }
}

fn binding(tab_id: &str, kind: AgentKind, seed: u32, conv: &str) -> TabBinding {
    TabBinding {
        tab_id: tab_id.to_owned(),
        tab_reopen_epoch: 1,
        task_generation: 1,
        instance: instance(kind, seed, conv),
        input_seq: 5,
    }
}

fn console_caller(profile: &str, ws: &str, tab_id: &str) -> CallerContext {
    CallerContext {
        profile_id: profile.to_owned(),
        workspace_key: ws.to_owned(),
        tab_id: tab_id.to_owned(),
        role: CallerRole::Console,
        binding: None,
        work_root: None,
    }
}

fn worker_target(
    profile: &str,
    ws: &str,
    tab_binding: &TabBinding,
    work_root: &Path,
) -> WorkerTargetContext {
    WorkerTargetContext {
        profile_id: profile.to_owned(),
        workspace_key: ws.to_owned(),
        tab_id: tab_binding.tab_id.clone(),
        binding: Some(tab_binding.clone()),
        work_root: Some(work_root.to_path_buf()),
    }
}

fn worker_caller(
    profile: &str,
    ws: &str,
    tab_binding: &TabBinding,
    work_root: &Path,
) -> CallerContext {
    CallerContext {
        profile_id: profile.to_owned(),
        workspace_key: ws.to_owned(),
        tab_id: tab_binding.tab_id.clone(),
        role: CallerRole::Worker,
        binding: Some(tab_binding.clone()),
        work_root: Some(work_root.to_path_buf()),
    }
}

fn live_tab(
    profile: &str,
    ws: &str,
    console_id: &str,
    tab_binding: &TabBinding,
    work_root: &Path,
) -> LiveTabSnapshot {
    LiveTabSnapshot {
        profile_id: profile.to_owned(),
        workspace_key: ws.to_owned(),
        workspace_console_tab_id: Some(console_id.to_owned()),
        tab_id: tab_binding.tab_id.clone(),
        work_root: work_root.to_path_buf(),
        numeric_session_id: Some(42),
        tab_name: "persist-tab".to_owned(),
        is_console: false,
        pinned: false,
        is_shell: false,
        is_private_tty: false,
        lazy_or_resuming_217: false,
        daemon_reachable: true,
        agent_kind: tab_binding.instance.agent_kind,
        agent_state: AgentLiveState::Done,
        subtasks: 0,
        has_stopped_job: false,
        asking_user: false,
        has_pending_loop_or_cron: false,
        has_background_or_detached_process: false,
        has_held_text: false,
        input_box: InputBoxState::EmptyReadable,
        tab_reopen_epoch: tab_binding.tab_reopen_epoch,
        active_task_generation: tab_binding.task_generation,
        live_instance: Some(tab_binding.instance.clone()),
        input_seq: tab_binding.input_seq,
        mailbox_read_only_signal: false,
        issue_closed_only_signal: false,
    }
}

struct NoopPrVerifier;
impl PrVerifier for NoopPrVerifier {
    fn check_branch(
        &self,
        _repo_root: &Path,
        _branch: &str,
        _hint: Option<&PrHint>,
    ) -> PrLookupOutcome {
        PrLookupOutcome::NotFound
    }
}

#[test]
fn persistence_survives_drop_and_reopen_with_idempotency_version_and_root() {
    let dir = TempDir::new("reopen");
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&db_dir).expect("db dir");
    fs::create_dir_all(&work_dir).expect("work dir");
    let artifact_bytes = b"passive synthetic receipt evidence\n";
    fs::write(work_dir.join("note.md"), artifact_bytes).expect("write note");
    let artifact_sha = sha256_hex(artifact_bytes);
    let canon_work = fs::canonicalize(&work_dir).expect("canon work");

    let profile = "default";
    let ws = "ws-persist";
    let console_id = "tab-console";
    let tb = binding("tab-p1", AgentKind::Claude, 1, "conv-p1");
    let owner = Arc::new(FakeTerminalOwner::new(
        vec![live_tab(profile, ws, console_id, &tb, &work_dir)],
        Vec::new(),
    ));

    let rev = CheckedRevision::Artifact {
        workspace_root: work_dir.clone(),
        relative_path: PathBuf::from("note.md"),
        sha256: artifact_sha,
    };
    let rev_key = rev.key();
    let assign_req = AssignRequest {
        idempotency_key: "p-assign-1".to_owned(),
        task_id: "t-p1".to_owned(),
        assignment_id: "a-p1".to_owned(),
        worker_tab_id: tb.tab_id.clone(),
        work_kind: WorkKind::NonCode,
        summary: "persist non-code task".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 1_000,
    };
    let submit_req = SubmitReportRequest {
        idempotency_key: "p-submit-1".to_owned(),
        task_id: "t-p1".to_owned(),
        assignment_id: "a-p1".to_owned(),
        delivery_id: "d-p1".to_owned(),
        report_kind: ReportKind::Delivery,
        checked_revision: rev,
        pr_hint: None,
        checks: vec![CheckRecord {
            name: "unit".to_owned(),
            kind: "test".to_owned(),
            outcome: CheckOutcome::Passed,
            exit_code: Some(0),
        }],
        evidence_refs: vec![EvidenceRef {
            kind: "artifact".to_owned(),
            value: "note.md".to_owned(),
        }],
        unverified_parts: vec!["synthetic fixture".to_owned()],
        summary: "delivery saved".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 2_000,
    };
    let review_req = ReviewRequest {
        idempotency_key: "p-review-1".to_owned(),
        decision_id: "dec-p1".to_owned(),
        task_id: "t-p1".to_owned(),
        assignment_id: "a-p1".to_owned(),
        delivery_id: "d-p1".to_owned(),
        reviewed_revision_key: rev_key,
        verdict: ReviewVerdict::Accept,
        reason_code: "verified".to_owned(),
        note: "approved".to_owned(),
        current_workspace_console_tab_id: Some(console_id.to_owned()),
        claimed_caller_tab_id: None,
        now_ms: 3_000,
    };

    let (assigned, delivered, decided, accepted_task) = {
        let store = init_backend(&db_dir);
        let svc = TaskReceiptService::new_with_live_resolver(
            store,
            Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
        );
        let console = console_caller(profile, ws, console_id);
        let assigned = svc
            .assign_task(
                &console,
                &worker_target(profile, ws, &tb, &work_dir),
                assign_req.clone(),
            )
            .expect("live assign");
        let delivered = svc
            .submit_report(
                &worker_caller(profile, ws, &tb, &work_dir),
                submit_req.clone(),
            )
            .expect("live submit");
        let decided = svc
            .review_delivery(&console, review_req.clone())
            .expect("live accept");
        let accepted_task = svc.get_task(profile, "t-p1").expect("live task");

        // Positive controls on the same open instance: idempotent replays succeed.
        assert_eq!(
            svc.assign_task(
                &console,
                &worker_target(profile, ws, &tb, &work_dir),
                assign_req.clone()
            )
            .expect("live assign replay"),
            assigned
        );
        assert_eq!(
            svc.submit_report(
                &worker_caller(profile, ws, &tb, &work_dir),
                submit_req.clone()
            )
            .expect("live submit replay"),
            delivered
        );
        assert_eq!(
            svc.review_delivery(&console, review_req.clone())
                .expect("live review replay"),
            decided
        );
        (assigned, delivered, decided, accepted_task)
    };

    // Reopen a completely fresh store/service handle without any manual JSON export.
    let reopened = TaskReceiptService::new_with_live_resolver(
        reopen_backend(&db_dir),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    );
    let loaded_task = reopened
        .get_task(profile, "t-p1")
        .expect("task must survive drop and reopen");
    assert_eq!(loaded_task, accepted_task);
    assert_eq!(loaded_task.state, TaskState::Accepted);
    assert_eq!(loaded_task.version, 3);
    assert_eq!(loaded_task.server_work_root, canon_work);
    assert_eq!(
        reopened
            .store()
            .get_delivery(profile, "d-p1")
            .expect("get delivery"),
        Some(delivered.clone())
    );
    assert_eq!(
        reopened
            .store()
            .get_decision(profile, "dec-p1")
            .expect("get decision"),
        Some(decided.clone())
    );

    let console = console_caller(profile, ws, console_id);
    assert_eq!(
        reopened
            .assign_task(
                &console,
                &worker_target(profile, ws, &tb, &work_dir),
                assign_req
            )
            .expect("reopened assign replay"),
        assigned
    );
    assert_eq!(
        reopened
            .submit_report(&worker_caller(profile, ws, &tb, &work_dir), submit_req)
            .expect("reopened submit replay"),
        delivered
    );
    assert_eq!(
        reopened
            .review_delivery(&console, review_req)
            .expect("reopened review replay"),
        decided
    );
}

#[test]
fn two_independent_handles_observe_same_committed_task() {
    let dir = TempDir::new("two-handles");
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&db_dir).expect("db dir");
    fs::create_dir_all(&work_dir).expect("work dir");

    let profile = "default";
    let ws = "ws-two";
    let console_id = "tab-console";
    let tb = binding("tab-h1", AgentKind::Agy, 2, "conv-h1");
    let owner = Arc::new(FakeTerminalOwner::new(
        vec![live_tab(profile, ws, console_id, &tb, &work_dir)],
        Vec::new(),
    ));

    let svc_a = TaskReceiptService::new_with_live_resolver(
        init_backend(&db_dir),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    );
    let assigned = svc_a
        .assign_task(
            &console_caller(profile, ws, console_id),
            &worker_target(profile, ws, &tb, &work_dir),
            AssignRequest {
                idempotency_key: "h-assign-1".to_owned(),
                task_id: "t-h1".to_owned(),
                assignment_id: "a-h1".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
                work_kind: WorkKind::NonCode,
                summary: "shared committed task".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("handle A assign");

    let svc_b = TaskReceiptService::new_with_live_resolver(
        open_second_handle(&db_dir),
        owner as Arc<dyn LiveTargetResolver>,
    );
    let seen_by_b = svc_b
        .get_task(profile, "t-h1")
        .expect("handle B must observe task committed by handle A");
    assert_eq!(seen_by_b, assigned);
}

#[test]
fn profile_isolation_and_workspace_routing_survive_reopen() {
    let dir = TempDir::new("profile-iso");
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&db_dir).expect("db dir");
    fs::create_dir_all(&work_dir).expect("work dir");

    let tb_def = binding("tab-iso-def", AgentKind::Claude, 3, "conv-iso-def");
    let tb_work = binding("tab-iso-work", AgentKind::Codex, 4, "conv-iso-work");
    let owner = Arc::new(FakeTerminalOwner::new(
        vec![
            live_tab("default", "ws-a", "tab-con-a", &tb_def, &work_dir),
            live_tab("work", "ws-b", "tab-con-b", &tb_work, &work_dir),
        ],
        Vec::new(),
    ));

    {
        let svc = TaskReceiptService::new_with_live_resolver(
            init_backend(&db_dir),
            Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
        );
        svc.assign_task(
            &console_caller("default", "ws-a", "tab-con-a"),
            &worker_target("default", "ws-a", &tb_def, &work_dir),
            AssignRequest {
                idempotency_key: "iso-a".to_owned(),
                task_id: "t-iso".to_owned(),
                assignment_id: "a-iso".to_owned(),
                worker_tab_id: tb_def.tab_id.clone(),
                work_kind: WorkKind::NonCode,
                summary: "default profile task".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign default");
        svc.assign_task(
            &console_caller("work", "ws-b", "tab-con-b"),
            &worker_target("work", "ws-b", &tb_work, &work_dir),
            AssignRequest {
                idempotency_key: "iso-b".to_owned(),
                task_id: "t-iso".to_owned(),
                assignment_id: "a-iso".to_owned(),
                worker_tab_id: tb_work.tab_id.clone(),
                work_kind: WorkKind::NonCode,
                summary: "work profile task".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_100,
            },
        )
        .expect("assign work");
    }

    let reopened = TaskReceiptService::new_with_live_resolver(
        reopen_backend(&db_dir),
        owner as Arc<dyn LiveTargetResolver>,
    );
    assert_eq!(
        reopened
            .get_task("default", "t-iso")
            .expect("default task after reopen")
            .summary,
        "default profile task"
    );
    assert_eq!(
        reopened
            .get_task("work", "t-iso")
            .expect("work task after reopen")
            .summary,
        "work profile task"
    );
    assert!(reopened
        .list_tasks_for_workspace("default", "ws-b")
        .expect("list default ws-b")
        .is_empty());
}

#[test]
fn corrupt_or_unavailable_backend_retains_entire_batch() {
    let dir = TempDir::new("fault-backend");
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&db_dir).expect("db dir");
    fs::create_dir_all(&work_dir).expect("work dir");

    let tb = binding("tab-f1", AgentKind::Claude, 5, "conv-f1");
    let tab = live_tab("default", "ws-f", "tab-console", &tb, &work_dir);
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab.clone()], Vec::new()));
    let store = MemoryStore::new();
    store.set_corrupt(true);
    let svc_corrupt = TaskReceiptService::new_with_live_resolver(
        store,
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    );
    let snap_corrupt =
        evaluate_candidates(&svc_corrupt, &NoopPrVerifier, std::slice::from_ref(&tab));
    assert_eq!(snap_corrupt.store_error, Some(ReceiptError::StoreCorrupt));
    assert!(snap_corrupt.eligible.is_empty());

    let unavail_store = MemoryStore::new();
    unavail_store.set_unavailable(true);
    let svc_unavail = TaskReceiptService::new_with_live_resolver(
        unavail_store,
        owner as Arc<dyn LiveTargetResolver>,
    );
    let snap_unavail = evaluate_candidates(&svc_unavail, &NoopPrVerifier, &[tab]);
    assert_eq!(
        snap_unavail.store_error,
        Some(ReceiptError::StoreUnavailable)
    );
    assert!(snap_unavail.eligible.is_empty());
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StoreProbe {
    snapshot_digest: String,
    store_revision: String,
    mutation_count: i64,
    bell_bytes: Option<Vec<u8>>,
}

fn probe_store(store: &PersistentReceiptStore, db_dir: &Path) -> Result<StoreProbe, String> {
    use local_store::{LockWait, SqlValue};
    use std::time::Duration;

    let wait = LockWait::with_timeout(Duration::from_secs(5));
    let mut snapshot_digest = String::new();
    let mut store_revision = String::new();
    let mut mutation_count = -1_i64;
    store
        .handle()
        .with_lock_and_deadline(&wait, |locked| {
            locked.inspect(
                |_engine, _marker| Ok(()),
                |engine| {
                    let digest_rows = engine.query(
                        "SELECT meta_value FROM receipt_meta WHERE meta_key = 'snapshot_digest'",
                        &[],
                    )?;
                    snapshot_digest = digest_rows
                        .first()
                        .and_then(|r| r.first())
                        .and_then(SqlValue::as_text)
                        .unwrap_or("")
                        .to_owned();
                    let rev_rows = engine.query(
                        "SELECT meta_value FROM receipt_meta WHERE meta_key = 'store_revision'",
                        &[],
                    )?;
                    store_revision = rev_rows
                        .first()
                        .and_then(|r| r.first())
                        .and_then(SqlValue::as_text)
                        .unwrap_or("")
                        .to_owned();
                    let count_rows = engine.query("SELECT COUNT(*) FROM receipt_mutations", &[])?;
                    mutation_count = count_rows
                        .first()
                        .and_then(|r| r.first())
                        .and_then(SqlValue::as_i64)
                        .unwrap_or(-1);
                    Ok(())
                },
            )
        })
        .map_err(|err| format!("{err:?}"))?;
    let bell_bytes = fs::read(db_dir.join(persistent::BELL_FILE)).ok();
    Ok(StoreProbe {
        snapshot_digest,
        store_revision,
        mutation_count,
        bell_bytes,
    })
}

fn run_oversized_delivery_case(label: &str, unit_part: &str, expect_chars_under_1mib: bool) {
    const ONE_MIB: usize = 1_048_576;
    const TWO_MIB: usize = 2 * ONE_MIB;
    // Each part is 480 UTF-8 bytes (<= MAX_TEXT_LEN 512, no control chars).
    // 2500 parts serialize to ~1.20 MiB (~1.15 MiB payload), strictly between 1 MiB and 2 MiB.
    assert_eq!(unit_part.len(), 480, "unit part must be 480 UTF-8 bytes");
    let oversized_parts: Vec<String> = (0..2500).map(|_| unit_part.to_owned()).collect();
    let payload_json = serde_json::to_string(&oversized_parts).expect("serialize oversized parts");
    let payload_bytes = payload_json.len();
    let payload_chars = payload_json.chars().count();
    drop(payload_json);
    assert!(
        payload_bytes > ONE_MIB && payload_bytes < TWO_MIB,
        "unexpected payload_bytes={payload_bytes} for {label}"
    );
    if expect_chars_under_1mib {
        assert!(
            payload_chars < ONE_MIB,
            "CJK test requires payload_chars < 1 MiB, got {payload_chars}"
        );
    }

    let dir = TempDir::new(label);
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir).expect("work dir");
    let artifact_bytes = b"capacity synthetic evidence\n";
    fs::write(work_dir.join("note.md"), artifact_bytes).expect("write note");
    let artifact_sha = sha256_hex(artifact_bytes);

    let profile = "default";
    let ws = "ws-cap";
    let console_id = "tab-console";
    let tb_small = binding("tab-small", AgentKind::Claude, 11, "conv-small");
    let tb_over = binding("tab-over", AgentKind::Claude, 12, "conv-over");
    let owner = Arc::new(FakeTerminalOwner::new(
        vec![
            live_tab(profile, ws, console_id, &tb_small, &work_dir),
            live_tab(profile, ws, console_id, &tb_over, &work_dir),
        ],
        Vec::new(),
    ));
    let console = console_caller(profile, ws, console_id);

    let rev = CheckedRevision::Artifact {
        workspace_root: work_dir.clone(),
        relative_path: PathBuf::from("note.md"),
        sha256: artifact_sha,
    };

    // Positive control: small payload of the exact same shape commits and survives reopen.
    {
        let svc = TaskReceiptService::new_with_live_resolver(
            init_backend(&db_dir),
            Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
        );
        svc.assign_task(
            &console,
            &worker_target(profile, ws, &tb_small, &work_dir),
            AssignRequest {
                idempotency_key: "cap-assign-small".to_owned(),
                task_id: "t-small".to_owned(),
                assignment_id: "a-small".to_owned(),
                worker_tab_id: tb_small.tab_id.clone(),
                work_kind: WorkKind::NonCode,
                summary: "small positive control".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign small");
        svc.submit_report(
            &worker_caller(profile, ws, &tb_small, &work_dir),
            SubmitReportRequest {
                idempotency_key: "cap-submit-small".to_owned(),
                task_id: "t-small".to_owned(),
                assignment_id: "a-small".to_owned(),
                delivery_id: "d-small".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: rev.clone(),
                pr_hint: None,
                checks: vec![CheckRecord {
                    name: "unit".to_owned(),
                    kind: "test".to_owned(),
                    outcome: CheckOutcome::Passed,
                    exit_code: Some(0),
                }],
                evidence_refs: vec![EvidenceRef {
                    kind: "artifact".to_owned(),
                    value: "note.md".to_owned(),
                }],
                unverified_parts: vec![unit_part.to_owned()],
                summary: "small delivery".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_100,
            },
        )
        .expect("submit small");
    }

    let reopened = TaskReceiptService::new_with_live_resolver(
        reopen_backend(&db_dir),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    );
    assert_eq!(
        reopened
            .get_task(profile, "t-small")
            .expect("small task after reopen")
            .state,
        TaskState::Submitted
    );
    assert!(reopened
        .store()
        .get_delivery(profile, "d-small")
        .expect("small delivery after reopen")
        .is_some());

    // Assign a separate task to receive the oversized submit, then capture exact before-state.
    let assigned_over = reopened
        .assign_task(
            &console,
            &worker_target(profile, ws, &tb_over, &work_dir),
            AssignRequest {
                idempotency_key: "cap-assign-over".to_owned(),
                task_id: "t-over".to_owned(),
                assignment_id: "a-over".to_owned(),
                worker_tab_id: tb_over.tab_id.clone(),
                work_kind: WorkKind::NonCode,
                summary: "oversized target task".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2_000,
            },
        )
        .expect("assign over");
    let before = probe_store(reopened.store(), &db_dir).expect("probe before oversized submit");

    let submit_res = reopened.submit_report(
        &worker_caller(profile, ws, &tb_over, &work_dir),
        SubmitReportRequest {
            idempotency_key: "cap-submit-over".to_owned(),
            task_id: "t-over".to_owned(),
            assignment_id: "a-over".to_owned(),
            delivery_id: "d-over".to_owned(),
            report_kind: ReportKind::Delivery,
            checked_revision: rev,
            pr_hint: None,
            checks: vec![CheckRecord {
                name: "unit".to_owned(),
                kind: "test".to_owned(),
                outcome: CheckOutcome::Passed,
                exit_code: Some(0),
            }],
            evidence_refs: vec![EvidenceRef {
                kind: "artifact".to_owned(),
                value: "note.md".to_owned(),
            }],
            unverified_parts: oversized_parts,
            summary: "oversized delivery".to_owned(),
            claimed_caller_tab_id: None,
            now_ms: 2_100,
        },
    );

    let after = probe_store(reopened.store(), &db_dir);
    let over_task_after = reopened.get_task(profile, "t-over");
    let over_delivery_after = reopened.store().get_delivery(profile, "d-over");
    drop(reopened);

    // Collect reopen outcomes BEFORE asserting so early panic cannot hide DB damage.
    let reopen_store = PersistentReceiptStore::open_existing(db_dir.clone());
    let (reopen_health, reopen_small_ok, reopen_over_task, reopen_over_delivery) =
        match reopen_store {
            Ok(store) => {
                let svc = TaskReceiptService::new_with_live_resolver(
                    store,
                    owner as Arc<dyn LiveTargetResolver>,
                );
                let health = svc.store().health_check();
                let small_ok = svc
                    .get_task(profile, "t-small")
                    .is_ok_and(|t| t.state == TaskState::Submitted)
                    && svc
                        .store()
                        .get_delivery(profile, "d-small")
                        .is_ok_and(|d| d.is_some());
                let over_t = svc.get_task(profile, "t-over");
                let over_d = svc.store().get_delivery(profile, "d-over");
                (Ok(health), small_ok, Some(over_t), Some(over_d))
            }
            Err(err) => (Err(err), false, None, None),
        };

    let submit_rejected = submit_res.is_err();
    let probe_unchanged = after.as_ref() == Ok(&before);
    let over_task_unchanged = over_task_after.as_ref() == Ok(&assigned_over);
    let over_delivery_absent = matches!(over_delivery_after, Ok(None));
    let reopen_ok = matches!(reopen_health, Ok(Ok(())))
        && reopen_small_ok
        && matches!(reopen_over_task, Some(Ok(ref t)) if t == &assigned_over)
        && matches!(reopen_over_delivery, Some(Ok(None)));

    assert!(
        submit_rejected
            && probe_unchanged
            && over_task_unchanged
            && over_delivery_absent
            && reopen_ok,
        "oversized {label} failed: payload_bytes={payload_bytes}, payload_chars={payload_chars}, \
         submit_rejected={submit_rejected} (err={:?}), probe_unchanged={probe_unchanged} \
         (before_rev={}, before_mut={}, after={:?}), \
         over_task_unchanged={over_task_unchanged}, over_delivery_absent={over_delivery_absent}, \
         reopen_ok={reopen_ok} (reopen_health={reopen_health:?}, reopen_small_ok={reopen_small_ok})",
        submit_res.err(),
        before.store_revision,
        before.mutation_count,
        after.as_ref().map(|p| (
            &p.store_revision,
            p.mutation_count,
            p.snapshot_digest == before.snapshot_digest,
            p.bell_bytes == before.bell_bytes,
        )),
    );
}

#[test]
fn oversized_ascii_delivery_rejected_before_commit_and_db_stays_usable() {
    let unit = "a".repeat(480);
    run_oversized_delivery_case("cap-ascii", &unit, false);
}

#[test]
fn oversized_cjk_delivery_rejected_before_commit_and_db_stays_usable() {
    // 160 CJK chars × 3 UTF-8 bytes = 480 bytes (<= 512), total chars < 1 MiB, total bytes > 1 MiB.
    let unit = "測".repeat(160);
    run_oversized_delivery_case("cap-cjk", &unit, true);
}

#[test]
fn keyed_retries_do_not_write_mutations_or_change_bell() {
    let dir = TempDir::new("retry-no-write");
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir).expect("work dir");
    let artifact_bytes = b"retry idempotency evidence\n";
    fs::write(work_dir.join("note.md"), artifact_bytes).expect("write note");
    let artifact_sha = sha256_hex(artifact_bytes);

    let profile = "default";
    let ws = "ws-retry";
    let console_id = "tab-console";
    let tb = binding("tab-r1", AgentKind::Codex, 13, "conv-r1");
    let owner = Arc::new(FakeTerminalOwner::new(
        vec![live_tab(profile, ws, console_id, &tb, &work_dir)],
        Vec::new(),
    ));
    let console = console_caller(profile, ws, console_id);
    let worker = worker_caller(profile, ws, &tb, &work_dir);
    let rev = CheckedRevision::Artifact {
        workspace_root: work_dir.clone(),
        relative_path: PathBuf::from("note.md"),
        sha256: artifact_sha,
    };
    let rev_key = rev.key();
    let assign_req = AssignRequest {
        idempotency_key: "r-assign-1".to_owned(),
        task_id: "t-r1".to_owned(),
        assignment_id: "a-r1".to_owned(),
        worker_tab_id: tb.tab_id.clone(),
        work_kind: WorkKind::NonCode,
        summary: "retry no write task".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 1_000,
    };
    let submit_req = SubmitReportRequest {
        idempotency_key: "r-submit-1".to_owned(),
        task_id: "t-r1".to_owned(),
        assignment_id: "a-r1".to_owned(),
        delivery_id: "d-r1".to_owned(),
        report_kind: ReportKind::Delivery,
        checked_revision: rev,
        pr_hint: None,
        checks: vec![CheckRecord {
            name: "unit".to_owned(),
            kind: "test".to_owned(),
            outcome: CheckOutcome::Passed,
            exit_code: Some(0),
        }],
        evidence_refs: vec![EvidenceRef {
            kind: "artifact".to_owned(),
            value: "note.md".to_owned(),
        }],
        unverified_parts: vec!["synthetic".to_owned()],
        summary: "retry delivery".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 2_000,
    };
    let review_req = ReviewRequest {
        idempotency_key: "r-review-1".to_owned(),
        decision_id: "dec-r1".to_owned(),
        task_id: "t-r1".to_owned(),
        assignment_id: "a-r1".to_owned(),
        delivery_id: "d-r1".to_owned(),
        reviewed_revision_key: rev_key,
        verdict: ReviewVerdict::Accept,
        reason_code: "verified".to_owned(),
        note: "approved".to_owned(),
        current_workspace_console_tab_id: Some(console_id.to_owned()),
        claimed_caller_tab_id: None,
        now_ms: 3_000,
    };

    let svc = TaskReceiptService::new_with_live_resolver(
        init_backend(&db_dir),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    );
    let assigned = svc
        .assign_task(
            &console,
            &worker_target(profile, ws, &tb, &work_dir),
            assign_req.clone(),
        )
        .expect("initial assign");
    let delivered = svc
        .submit_report(&worker, submit_req.clone())
        .expect("initial submit");
    let decided = svc
        .review_delivery(&console, review_req.clone())
        .expect("initial accept");

    let before = probe_store(svc.store(), &db_dir).expect("probe before retries");

    for _ in 0..5 {
        assert_eq!(
            svc.assign_task(
                &console,
                &worker_target(profile, ws, &tb, &work_dir),
                assign_req.clone(),
            )
            .expect("assign retry"),
            assigned
        );
        assert_eq!(
            svc.submit_report(&worker, submit_req.clone())
                .expect("submit retry"),
            delivered
        );
        assert_eq!(
            svc.review_delivery(&console, review_req.clone())
                .expect("review retry"),
            decided
        );
    }

    let after = probe_store(svc.store(), &db_dir).expect("probe after retries");
    assert_eq!(
        after, before,
        "keyed retries must not write new receipt_mutations rows or change bell/digest/revision"
    );
}

struct NonClone(u64);

fn make_sample_task(
    profile: &str,
    ws: &str,
    task_id: &str,
    asgn_id: &str,
    tb: &TabBinding,
    work_root: &Path,
) -> task_receipts::model::TaskRecord {
    task_receipts::model::TaskRecord {
        profile_id: profile.to_owned(),
        workspace_key: ws.to_owned(),
        task_id: task_id.to_owned(),
        assignment_id: asgn_id.to_owned(),
        worker_tab_id: tb.tab_id.clone(),
        intended_console_tab_id: "tab-console".to_owned(),
        server_work_root: fs::canonicalize(work_root).expect("canon work root"),
        binding: tb.clone(),
        work_kind: WorkKind::NonCode,
        summary: format!("fault test task {task_id}"),
        state: TaskState::Assigned,
        version: 1,
        latest_delivery_id: None,
        latest_decision_id: None,
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    }
}

fn new_fault_store(db_dir: &Path, fault: Option<local_store::FaultHook>) -> PersistentReceiptStore {
    ensure_private_db_dir(db_dir);
    PersistentReceiptStore::init_new_with_options(
        db_dir.to_path_buf(),
        Arc::new(local_store::SystemClock),
        local_store::LockWait::with_timeout(std::time::Duration::from_secs(5)),
        fault,
    )
    .expect("init persistent store with fault hook")
}

#[test]
fn fault_pre_commit_busy_exhausted_runs_stage_zero_times() {
    use local_store::{FaultPoint, StoreError};
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    let dir = TempDir::new("fault-pre-busy");
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir).expect("work dir");

    let armed = Arc::new(AtomicBool::new(false));
    let hits = Arc::new(AtomicUsize::new(0));
    let armed_c = Arc::clone(&armed);
    let hits_c = Arc::clone(&hits);
    let hook: local_store::FaultHook = Arc::new(move |point| {
        if armed_c.load(Ordering::SeqCst) && matches!(point, FaultPoint::PreCommitBusy) {
            hits_c.fetch_add(1, Ordering::SeqCst);
            return Err(StoreError::Busy("injected pre-commit busy".to_owned()));
        }
        Ok(())
    });

    let store = new_fault_store(&db_dir, Some(hook));
    let before = probe_store(&store, &db_dir).expect("probe before");
    let tb = binding("tab-fb1", AgentKind::Claude, 21, "conv-fb1");
    let task = make_sample_task("default", "ws-fb", "t-fb1", "a-fb1", &tb, &work_dir);

    let stage_calls = AtomicUsize::new(0);
    let recheck_calls = AtomicUsize::new(0);
    armed.store(true, Ordering::SeqCst);
    let res = store.with_write_tx_checked(
        |snap| {
            stage_calls.fetch_add(1, Ordering::SeqCst);
            snap.insert_assignment(task.clone())?;
            Ok((NonClone(1), ()))
        },
        |()| {
            recheck_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    );
    armed.store(false, Ordering::SeqCst);

    assert!(hits.load(Ordering::SeqCst) > 0, "PreCommitBusy must fire");
    assert_eq!(stage_calls.load(Ordering::SeqCst), 0);
    assert_eq!(recheck_calls.load(Ordering::SeqCst), 0);
    assert_eq!(res.err(), Some(ReceiptError::StoreUnavailable));
    assert_eq!(probe_store(&store, &db_dir).expect("probe after"), before);
    drop(store);
    let reopened = reopen_backend(&db_dir);
    assert_eq!(reopened.get_task("default", "t-fb1").expect("get"), None);
}

#[test]
fn fault_mid_tx_before_commit_busy_once_runs_stage_and_recheck_once() {
    use local_store::{FaultPoint, StoreError};
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    let dir = TempDir::new("fault-mid-busy");
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir).expect("work dir");

    let armed = Arc::new(AtomicBool::new(false));
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let injected_faults = Arc::new(AtomicUsize::new(0));
    let armed_c = Arc::clone(&armed);
    let hook_c = Arc::clone(&hook_calls);
    let injected_c = Arc::clone(&injected_faults);
    let hook: local_store::FaultHook = Arc::new(move |point| {
        if armed_c.load(Ordering::SeqCst)
            && matches!(point, FaultPoint::MidTransactionBeforeCommit)
            && hook_c.fetch_add(1, Ordering::SeqCst) == 0
        {
            injected_c.fetch_add(1, Ordering::SeqCst);
            return Err(StoreError::Busy("injected mid-tx busy".to_owned()));
        }
        Ok(())
    });

    let store = new_fault_store(&db_dir, Some(hook));
    let tb = binding("tab-fb2", AgentKind::Claude, 22, "conv-fb2");
    let task = make_sample_task("default", "ws-fb", "t-fb2", "a-fb2", &tb, &work_dir);

    let stage_calls = AtomicUsize::new(0);
    let recheck_calls = AtomicUsize::new(0);
    armed.store(true, Ordering::SeqCst);
    let val = store
        .with_write_tx_checked(
            |snap| {
                stage_calls.fetch_add(1, Ordering::SeqCst);
                snap.insert_assignment(task.clone())?;
                Ok((NonClone(7), ()))
            },
            |()| {
                recheck_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .expect("busy once retry must succeed");
    armed.store(false, Ordering::SeqCst);

    assert_eq!(val.0, 7);
    assert_eq!(hook_calls.load(Ordering::SeqCst), 2);
    assert_eq!(injected_faults.load(Ordering::SeqCst), 1);
    assert_eq!(stage_calls.load(Ordering::SeqCst), 1);
    assert_eq!(recheck_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        store.get_task("default", "t-fb2").expect("get"),
        Some(task.clone())
    );
    drop(store);
    let reopened = reopen_backend(&db_dir);
    assert_eq!(
        reopened.get_task("default", "t-fb2").expect("reopen get"),
        Some(task)
    );
}

#[test]
fn fault_domain_err_and_recheck_err_write_zero_rows_and_preserve_error() {
    use std::sync::atomic::AtomicUsize;

    let dir = TempDir::new("fault-domain-recheck");
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir).expect("work dir");

    let store = new_fault_store(&db_dir, None);
    let before = probe_store(&store, &db_dir).expect("probe before");
    let tb = binding("tab-fb3", AgentKind::Codex, 23, "conv-fb3");
    let task = make_sample_task("default", "ws-fb", "t-fb3", "a-fb3", &tb, &work_dir);

    let stage_calls = AtomicUsize::new(0);
    let recheck_calls = AtomicUsize::new(0);
    let domain_res: Result<NonClone, ReceiptError> = store.with_write_tx_checked(
        |snap| {
            stage_calls.fetch_add(1, Ordering::SeqCst);
            snap.insert_assignment(task.clone())?;
            Err(ReceiptError::InvalidInput("domain rejected"))
        },
        |()| {
            recheck_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    );
    assert_eq!(
        domain_res.err(),
        Some(ReceiptError::InvalidInput("domain rejected"))
    );
    assert_eq!(stage_calls.load(Ordering::SeqCst), 1);
    assert_eq!(recheck_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        probe_store(&store, &db_dir).expect("probe after domain err"),
        before
    );

    let stage_calls_2 = AtomicUsize::new(0);
    let recheck_calls_2 = AtomicUsize::new(0);
    let recheck_res = store.with_write_tx_checked(
        |snap| {
            stage_calls_2.fetch_add(1, Ordering::SeqCst);
            snap.insert_assignment(task.clone())?;
            Ok((NonClone(9), ()))
        },
        |()| -> Result<(), ReceiptError> {
            recheck_calls_2.fetch_add(1, Ordering::SeqCst);
            Err(ReceiptError::ConsoleChanged)
        },
    );
    assert_eq!(recheck_res.err(), Some(ReceiptError::ConsoleChanged));
    assert_eq!(stage_calls_2.load(Ordering::SeqCst), 1);
    assert_eq!(recheck_calls_2.load(Ordering::SeqCst), 1);
    assert_eq!(
        probe_store(&store, &db_dir).expect("probe after recheck err"),
        before
    );
    assert_eq!(store.get_task("default", "t-fb3").expect("get"), None);
}

#[test]
fn fault_during_commit_unknown_outcome_without_marker_returns_unknown() {
    use local_store::{FaultPoint, StoreError};
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    let dir = TempDir::new("fault-during-commit");
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir).expect("work dir");

    let armed = Arc::new(AtomicBool::new(false));
    let hits = Arc::new(AtomicUsize::new(0));
    let armed_c = Arc::clone(&armed);
    let hits_c = Arc::clone(&hits);
    let hook: local_store::FaultHook = Arc::new(move |point| {
        if armed_c.load(Ordering::SeqCst)
            && matches!(point, FaultPoint::DuringCommitUnknownOutcome)
            && hits_c.fetch_add(1, Ordering::SeqCst) == 0
        {
            return Err(StoreError::Storage("injected commit unknown".to_owned()));
        }
        Ok(())
    });

    let store = new_fault_store(&db_dir, Some(hook));
    let before = probe_store(&store, &db_dir).expect("probe before");
    let tb = binding("tab-fb4", AgentKind::Agy, 24, "conv-fb4");
    let task = make_sample_task("default", "ws-fb", "t-fb4", "a-fb4", &tb, &work_dir);

    armed.store(true, Ordering::SeqCst);
    let res = store.with_write_tx_checked(
        |snap| {
            snap.insert_assignment(task.clone())?;
            Ok((NonClone(11), ()))
        },
        |()| Ok(()),
    );
    armed.store(false, Ordering::SeqCst);

    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(res.err(), Some(ReceiptError::StoreOutcomeUnknown));
    assert_eq!(probe_store(&store, &db_dir).expect("probe after"), before);
    drop(store);
    let reopened = reopen_backend(&db_dir);
    assert_eq!(reopened.get_task("default", "t-fb4").expect("get"), None);
}

#[test]
fn fault_after_commit_before_reply_reconciles_with_marker_once() {
    use local_store::{FaultPoint, StoreError};
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    let dir = TempDir::new("fault-after-commit");
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir).expect("work dir");

    let armed = Arc::new(AtomicBool::new(false));
    let hits = Arc::new(AtomicUsize::new(0));
    let armed_c = Arc::clone(&armed);
    let hits_c = Arc::clone(&hits);
    let hook: local_store::FaultHook = Arc::new(move |point| {
        if armed_c.load(Ordering::SeqCst)
            && matches!(point, FaultPoint::AfterCommitBeforeReplyUnknownOutcome)
            && hits_c.fetch_add(1, Ordering::SeqCst) == 0
        {
            return Err(StoreError::Storage("injected after commit".to_owned()));
        }
        Ok(())
    });

    let store = new_fault_store(&db_dir, Some(hook));
    let tb = binding("tab-fb5", AgentKind::Claude, 25, "conv-fb5");
    let task = make_sample_task("default", "ws-fb", "t-fb5", "a-fb5", &tb, &work_dir);

    let stage_calls = AtomicUsize::new(0);
    let recheck_calls = AtomicUsize::new(0);
    armed.store(true, Ordering::SeqCst);
    let val = store
        .with_write_tx_checked(
            |snap| {
                stage_calls.fetch_add(1, Ordering::SeqCst);
                snap.insert_assignment(task.clone())?;
                Ok((NonClone(19), ()))
            },
            |()| {
                recheck_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .expect("reconcile via marker must succeed");
    armed.store(false, Ordering::SeqCst);

    assert_eq!(val.0, 19);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(stage_calls.load(Ordering::SeqCst), 1);
    assert_eq!(recheck_calls.load(Ordering::SeqCst), 1);
    let probe = probe_store(&store, &db_dir).expect("probe after");
    assert_eq!(probe.mutation_count, 1);
    drop(store);
    let reopened = reopen_backend(&db_dir);
    assert_eq!(
        reopened.get_task("default", "t-fb5").expect("reopen get"),
        Some(task)
    );
}

#[test]
fn fault_after_commit_plus_reconcile_reopen_error_returns_unknown_but_data_persisted() {
    use local_store::{FaultPoint, StoreError};
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    let dir = TempDir::new("fault-reconcile-reopen");
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir).expect("work dir");

    let armed = Arc::new(AtomicBool::new(false));
    let after_hits = Arc::new(AtomicUsize::new(0));
    let reopen_hits = Arc::new(AtomicUsize::new(0));
    let armed_c = Arc::clone(&armed);
    let after_c = Arc::clone(&after_hits);
    let reopen_c = Arc::clone(&reopen_hits);
    let hook: local_store::FaultHook = Arc::new(move |point| {
        if !armed_c.load(Ordering::SeqCst) {
            return Ok(());
        }
        match point {
            FaultPoint::AfterCommitBeforeReplyUnknownOutcome
                if after_c.fetch_add(1, Ordering::SeqCst) == 0 =>
            {
                Err(StoreError::Storage("injected after commit".to_owned()))
            }
            FaultPoint::DuringReconcileReopen if reopen_c.fetch_add(1, Ordering::SeqCst) == 0 => {
                Err(StoreError::Storage("injected reconcile reopen".to_owned()))
            }
            _ => Ok(()),
        }
    });

    let store = new_fault_store(&db_dir, Some(hook));
    let tb = binding("tab-fb6", AgentKind::Codex, 26, "conv-fb6");
    let task = make_sample_task("default", "ws-fb", "t-fb6", "a-fb6", &tb, &work_dir);

    armed.store(true, Ordering::SeqCst);
    let res = store.with_write_tx_checked(
        |snap| {
            snap.insert_assignment(task.clone())?;
            Ok((NonClone(23), ()))
        },
        |()| Ok(()),
    );
    armed.store(false, Ordering::SeqCst);

    assert_eq!(after_hits.load(Ordering::SeqCst), 1);
    assert_eq!(reopen_hits.load(Ordering::SeqCst), 1);
    assert_eq!(res.err(), Some(ReceiptError::StoreOutcomeUnknown));
    drop(store);
    let reopened = reopen_backend(&db_dir);
    assert_eq!(
        reopened.get_task("default", "t-fb6").expect("reopen get"),
        Some(task)
    );
    assert_eq!(
        probe_store(&reopened, &db_dir)
            .expect("probe reopened")
            .mutation_count,
        1
    );
}

#[test]
fn fault_post_commit_permission_and_before_bell_return_post_commit_failure() {
    use local_store::{FaultPoint, StoreError};
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    for (label, target_point) in [
        ("perm", FaultPoint::PostCommitPermissionCheck),
        ("bell", FaultPoint::PostCommitBeforeBell),
    ] {
        let dir = TempDir::new(&format!("fault-post-{label}"));
        let db_dir = dir.path().join("db");
        let work_dir = dir.path().join("work");
        fs::create_dir_all(&work_dir).expect("work dir");

        let armed = Arc::new(AtomicBool::new(false));
        let hits = Arc::new(AtomicUsize::new(0));
        let armed_c = Arc::clone(&armed);
        let hits_c = Arc::clone(&hits);
        let hook: local_store::FaultHook = Arc::new(move |point| {
            if armed_c.load(Ordering::SeqCst)
                && point == target_point
                && hits_c.fetch_add(1, Ordering::SeqCst) == 0
            {
                return Err(StoreError::Storage(format!(
                    "injected post-commit fault {label}"
                )));
            }
            Ok(())
        });

        let store = new_fault_store(&db_dir, Some(hook));
        let tb = binding("tab-fb7", AgentKind::Agy, 27, "conv-fb7");
        let task = make_sample_task("default", "ws-fb", "t-fb7", "a-fb7", &tb, &work_dir);

        armed.store(true, Ordering::SeqCst);
        let res = store.with_write_tx_checked(
            |snap| {
                snap.insert_assignment(task.clone())?;
                Ok((NonClone(29), ()))
            },
            |()| Ok(()),
        );
        armed.store(false, Ordering::SeqCst);

        assert_eq!(hits.load(Ordering::SeqCst), 1, "{label} fault must hit");
        assert_eq!(
            res.err(),
            Some(ReceiptError::StorePostCommitFailure),
            "{label} must report StorePostCommitFailure"
        );
        assert_eq!(
            store.get_task("default", "t-fb7").expect("get"),
            Some(task.clone())
        );
        drop(store);
        let reopened = reopen_backend(&db_dir);
        assert_eq!(
            reopened.get_task("default", "t-fb7").expect("reopen get"),
            Some(task)
        );
    }
}

#[test]
fn cancelled_lock_wait_rejects_before_stage_and_recheck_callbacks() {
    use std::sync::atomic::AtomicUsize;

    let dir = TempDir::new("fault-cancel");
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir).expect("work dir");

    let init = init_backend(&db_dir);
    drop(init);

    // First verify opening with an already-cancelled flag is rejected.
    let pre_cancelled = local_store::CancelFlag::new();
    pre_cancelled.cancel();
    let pre_wait = local_store::LockWait::with_timeout(std::time::Duration::from_secs(5))
        .with_cancel(pre_cancelled);
    assert!(
        PersistentReceiptStore::open_existing_with_options(
            db_dir.clone(),
            Arc::new(local_store::SystemClock),
            pre_wait,
        )
        .is_err(),
        "opening with pre-cancelled wait must be rejected"
    );

    // Open with an uncancelled shared flag, confirm open succeeded, then cancel before callbacks.
    let flag = local_store::CancelFlag::new();
    let wait = local_store::LockWait::with_timeout(std::time::Duration::from_secs(5))
        .with_cancel(flag.clone());
    let store = PersistentReceiptStore::open_existing_with_options(
        db_dir.clone(),
        Arc::new(local_store::SystemClock),
        wait,
    )
    .expect("open existing with uncancelled wait");
    flag.cancel();

    let stage_calls = AtomicUsize::new(0);
    let recheck_calls = AtomicUsize::new(0);
    let write_res = store.with_write_tx_checked(
        |_snap| {
            stage_calls.fetch_add(1, Ordering::SeqCst);
            Ok((NonClone(31), ()))
        },
        |()| {
            recheck_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    );
    let read_calls = AtomicUsize::new(0);
    let read_res = store.with_serialized_read(|_snap| {
        read_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });

    assert!(write_res.is_err());
    assert!(read_res.is_err());
    assert_eq!(stage_calls.load(Ordering::SeqCst), 0);
    assert_eq!(recheck_calls.load(Ordering::SeqCst), 0);
    assert_eq!(read_calls.load(Ordering::SeqCst), 0);
    drop(store);
    let reopened = reopen_backend(&db_dir);
    assert_eq!(reopened.health_check(), Ok(()));
}

#[test]
fn fault_after_commit_tampered_record_does_not_reconcile_as_success() {
    use local_store::{EngineKind, FaultPoint, SqlValue, StoreError};
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    let dir = TempDir::new("fault-tamper-reconcile");
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir).expect("work dir");
    let db_file = db_dir.join(persistent::DB_FILE);

    let armed = Arc::new(AtomicBool::new(false));
    let after_hits = Arc::new(AtomicUsize::new(0));
    let tamper_verified = Arc::new(AtomicBool::new(false));
    let armed_c = Arc::clone(&armed);
    let hits_c = Arc::clone(&after_hits);
    let tamper_c = Arc::clone(&tamper_verified);
    let db_file_c = db_file.clone();

    let hook: local_store::FaultHook = Arc::new(move |point| {
        if armed_c.load(Ordering::SeqCst)
            && matches!(point, FaultPoint::AfterCommitBeforeReplyUnknownOutcome)
            && hits_c.fetch_add(1, Ordering::SeqCst) == 0
        {
            // Modify only the synthetic task row in this test's DB after COMMIT;
            // leave receipt_mutations marker and receipt_meta digest untouched.
            let mut raw = local_store::open_engine(EngineKind::Rsqlite, &db_file_c, true)?;
            raw.execute(
                "UPDATE receipt_records SET payload_json = '{}' \
                 WHERE profile_id = 'default' AND record_kind = 'task' AND record_id = 't-tamper'",
                &[],
            )?;
            let check = raw.query(
                "SELECT payload_json FROM receipt_records \
                 WHERE profile_id = 'default' AND record_kind = 'task' AND record_id = 't-tamper'",
                &[],
            )?;
            let actual = check
                .first()
                .and_then(|r| r.first())
                .and_then(SqlValue::as_text);
            if actual == Some("{}") {
                tamper_c.store(true, Ordering::SeqCst);
            }
            drop(raw);
            return Err(StoreError::Storage("tampered after commit".to_owned()));
        }
        Ok(())
    });

    let store = new_fault_store(&db_dir, Some(hook));
    let tb = binding("tab-tamper", AgentKind::Claude, 28, "conv-tamper");
    let task = make_sample_task(
        "default",
        "ws-tamper",
        "t-tamper",
        "a-tamper",
        &tb,
        &work_dir,
    );

    armed.store(true, Ordering::SeqCst);
    let tx_res = store.with_write_tx_checked(
        |snap| {
            snap.insert_assignment(task.clone())?;
            Ok((NonClone(37), ()))
        },
        |()| Ok(()),
    );
    armed.store(false, Ordering::SeqCst);

    let read_res = store.read_consistent_snapshot();
    let health_res = store.health_check();
    drop(store);

    let hit_once = after_hits.load(Ordering::SeqCst) == 1;
    let tampered = tamper_verified.load(Ordering::SeqCst);
    let tx_unknown = matches!(tx_res, Err(ReceiptError::StoreOutcomeUnknown));
    let read_corrupt = matches!(read_res, Err(ReceiptError::StoreCorrupt));
    let health_corrupt = matches!(health_res, Err(ReceiptError::StoreCorrupt));

    assert!(
        hit_once && tampered && tx_unknown && read_corrupt && health_corrupt,
        "tampered reconcile failed: hit_once={hit_once}, tampered={tampered}, \
         tx_res={:?}, read_res={:?}, health_res={health_res:?}",
        tx_res.err(),
        read_res.err(),
    );
}

#[test]
fn fault_op_load_query_busy_once_retries_and_runs_stage_once() {
    use std::sync::atomic::AtomicUsize;

    let dir = TempDir::new("fault-op-load-busy");
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir).expect("work dir");

    let store = new_fault_store(&db_dir, None);
    let tb = binding("tab-op-load", AgentKind::Claude, 31, "conv-op-load");
    let task = make_sample_task("default", "ws-op", "t-op-load", "a-op-load", &tb, &work_dir);

    let stage_calls = AtomicUsize::new(0);
    let recheck_calls = AtomicUsize::new(0);
    let busy_guard = persistent::arm_op_busy_fault_for_test(persistent::OpBusyTarget::LoadQuery);
    let tx_res = store.with_write_tx_checked(
        |snap| {
            stage_calls.fetch_add(1, Ordering::SeqCst);
            snap.insert_assignment(task.clone())?;
            Ok((NonClone(41), ()))
        },
        |()| {
            recheck_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    );
    let hits = busy_guard.hits();
    drop(busy_guard);
    let stages = stage_calls.load(Ordering::SeqCst);
    let rechecks = recheck_calls.load(Ordering::SeqCst);

    assert_eq!(
        hits,
        1,
        "load query busy fault must hit once (tx_err={:?}, stage={stages}, recheck={rechecks})",
        tx_res.as_ref().err()
    );
    assert!(
        tx_res.is_ok() && stages == 1 && rechecks == 1,
        "load query busy retry failed: tx_err={:?}, hits={hits}, stage={stages}, recheck={rechecks}",
        tx_res.as_ref().err()
    );
    let val = tx_res.expect("already asserted ok");
    assert_eq!(val.0, 41);
    assert_eq!(
        store.get_task("default", "t-op-load").expect("get"),
        Some(task.clone())
    );
    drop(store);
    let reopened = reopen_backend(&db_dir);
    assert_eq!(
        reopened.get_task("default", "t-op-load").expect("reopen"),
        Some(task)
    );
}

#[test]
fn fault_op_apply_staged_write_busy_once_retries_without_rerunning_stage() {
    use std::sync::atomic::AtomicUsize;

    let dir = TempDir::new("fault-op-apply-busy");
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir).expect("work dir");

    let store = new_fault_store(&db_dir, None);
    let tb = binding("tab-op-apply", AgentKind::Codex, 32, "conv-op-apply");
    let task = make_sample_task(
        "default",
        "ws-op",
        "t-op-apply",
        "a-op-apply",
        &tb,
        &work_dir,
    );

    let stage_calls = AtomicUsize::new(0);
    let recheck_calls = AtomicUsize::new(0);
    let busy_guard = persistent::arm_op_busy_fault_for_test(persistent::OpBusyTarget::ApplyWrite);
    let tx_res = store.with_write_tx_checked(
        |snap| {
            stage_calls.fetch_add(1, Ordering::SeqCst);
            snap.insert_assignment(task.clone())?;
            Ok((NonClone(43), ()))
        },
        |()| {
            recheck_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    );
    let hits = busy_guard.hits();
    drop(busy_guard);
    let stages = stage_calls.load(Ordering::SeqCst);
    let rechecks = recheck_calls.load(Ordering::SeqCst);

    assert_eq!(
        hits,
        1,
        "apply write busy fault must hit once (tx_err={:?}, stage={stages}, recheck={rechecks})",
        tx_res.as_ref().err()
    );
    assert!(
        tx_res.is_ok() && stages == 1 && rechecks == 1,
        "apply write busy retry failed: tx_err={:?}, hits={hits}, stage={stages}, recheck={rechecks}",
        tx_res.as_ref().err()
    );
    let val = tx_res.expect("already asserted ok");
    assert_eq!(val.0, 43);
    assert_eq!(
        probe_store(&store, &db_dir)
            .expect("probe after apply busy retry")
            .mutation_count,
        1
    );
    assert_eq!(
        store.get_task("default", "t-op-apply").expect("get"),
        Some(task.clone())
    );
    drop(store);
    let reopened = reopen_backend(&db_dir);
    assert_eq!(
        reopened.get_task("default", "t-op-apply").expect("reopen"),
        Some(task)
    );
}

#[test]
fn empty_profile_map_entry_does_not_corrupt_reopen() {
    let dir = TempDir::new("empty-profile-map");
    let db_dir = dir.path().join("db");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir).expect("work dir");

    let store = new_fault_store(&db_dir, None);
    let before = probe_store(&store, &db_dir).expect("probe before");
    let tx_res = store.with_write_tx(|snap| {
        snap.tasks.entry("ghost-profile".to_owned()).or_default();
        Ok(())
    });
    let after = probe_store(&store, &db_dir);
    let health_same_handle = store.health_check();
    let validate_same_handle = store.validate_consistency();
    drop(store);

    let reopen_res = PersistentReceiptStore::open_existing(db_dir.clone());
    let (reopen_err, health_reopened, validate_reopened) = match &reopen_res {
        Ok(reopened) => (
            None,
            Some(reopened.health_check()),
            Some(reopened.validate_consistency()),
        ),
        Err(err) => (Some(err.clone()), None, None),
    };

    let same_handle_ok =
        matches!(health_same_handle, Ok(())) && matches!(validate_same_handle, Ok(()));
    let reopened_ok = reopen_err.is_none()
        && matches!(health_reopened, Some(Ok(())))
        && matches!(validate_reopened, Some(Ok(())));
    let clean_pre_commit_reject = matches!(
        &tx_res,
        Err(err)
            if !matches!(
                err,
                ReceiptError::StorePostCommitFailure | ReceiptError::StoreOutcomeUnknown
            )
    ) && after.as_ref() == Ok(&before);
    let outcome_valid = tx_res.is_ok() || clean_pre_commit_reject;

    assert!(
        same_handle_ok && reopened_ok && outcome_valid,
        "empty profile map check failed: tx_res={tx_res:?}, probe_unchanged={}, \
         health_same_handle={health_same_handle:?}, validate_same_handle={validate_same_handle:?}, \
         reopen_err={reopen_err:?}, health_reopened={health_reopened:?}, \
         validate_reopened={validate_reopened:?}",
        after.as_ref() == Ok(&before),
    );
}
