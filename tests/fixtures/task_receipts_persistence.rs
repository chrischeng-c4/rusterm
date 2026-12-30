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
