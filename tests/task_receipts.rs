//! Isolated TDD tests for #503 task receipts and manual close-eligibility gate.
//! Uses isolated temporary Git repos, stub `gh`/`glab` executables, fake terminal
//! owners, and fake data only. Never touches real tabs, real agents, or user HOME.

#[path = "support/home.rs"]
mod home;

#[path = "../src/task_receipts/mod.rs"]
mod task_receipts;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use sha2::{Digest, Sha256};

use task_receipts::evaluator::{
    evaluate_candidates, execute_close_plan, AgentLiveState, CloseGateResult, FakeTerminalOwner,
    InputBoxState, LiveTabSnapshot, SelectionState, TerminalOwnerGate, UndoPoolEntry,
};
use task_receipts::git_verify::{
    verify_code_delivery, verify_non_code_artifact, CliPrVerifier, PrFailure, PrLookupOutcome,
    PrVerifier,
};
use task_receipts::model::{
    strict_ids_equal, validate_hex_digest, validate_id, validate_text, AgentKind, AssignRequest,
    CallerContext, CallerRole, CheckOutcome, CheckRecord, CheckedRevision, EvidenceRef,
    LiveAgentInstance, PrHint, PrProvider, ReceiptError, ReportKind, ResumeSupport,
    RetentionReason, ReviewRequest, ReviewVerdict, SubmitReportRequest, TabBinding, TaskState,
    WorkKind, UNDO_POOL_LIMIT,
};
use task_receipts::service::TaskReceiptService;
use task_receipts::store::MemoryStore;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let id = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = home::home().join(format!("receipts-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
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

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=Test User",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn init_repo_with_feature_branch(dir: &Path, branch: &str) -> (String, String) {
    fs::create_dir_all(dir).expect("repo dir");
    git(dir, &["init", "-b", "main"]);
    fs::write(dir.join("README.md"), "base\n").expect("write readme");
    git(dir, &["add", "README.md"]);
    git(dir, &["commit", "-m", "initial"]);
    let base_sha = git(dir, &["rev-parse", "HEAD"]);
    git(dir, &["checkout", "-b", branch]);
    fs::write(dir.join("feature.txt"), "feature work\n").expect("write feature");
    git(dir, &["add", "feature.txt"]);
    git(dir, &["commit", "-m", "feat commit"]);
    let feat_sha = git(dir, &["rev-parse", "HEAD"]);
    (base_sha, feat_sha)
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

fn write_stub_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let script = dir.join(name);
    fs::write(&script, format!("#!/bin/sh\n{body}\n")).expect("write stub script");
    let mut perms = fs::metadata(&script).expect("stat stub").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script, perms).expect("chmod stub");
    script
}

struct MapPrVerifier {
    outcomes: Mutex<BTreeMap<String, PrLookupOutcome>>,
}

impl MapPrVerifier {
    fn new(entries: Vec<(&str, PrLookupOutcome)>) -> Self {
        let map = entries
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect();
        Self {
            outcomes: Mutex::new(map),
        }
    }
}

impl PrVerifier for MapPrVerifier {
    fn check_branch(
        &self,
        _repo_root: &Path,
        branch: &str,
        _hint: Option<&PrHint>,
    ) -> PrLookupOutcome {
        self.outcomes
            .lock()
            .expect("pr map lock")
            .get(branch)
            .cloned()
            .unwrap_or(PrLookupOutcome::NotFound)
    }
}

fn instance(kind: AgentKind, seed: u32, conv: Option<&str>) -> LiveAgentInstance {
    LiveAgentInstance {
        shell_pid: 40_000 + seed,
        shell_started_us: 1_735_470_000_000_000 + u64::from(seed) * 1000,
        agent_pid: 50_000 + seed,
        agent_started_us: 1_735_470_001_000_000 + u64::from(seed) * 1000,
        agent_kind: kind,
        conversation_id: conv.map(str::to_owned),
    }
}

fn binding(
    tab_id: &str,
    kind: AgentKind,
    seed: u32,
    conv: Option<&str>,
    gen: u64,
    seq: u64,
) -> TabBinding {
    TabBinding {
        tab_id: tab_id.to_owned(),
        tab_reopen_epoch: 1,
        task_generation: gen,
        instance: instance(kind, seed, conv),
        input_seq: seq,
    }
}

fn console_caller(ws: &str, tab_id: &str) -> CallerContext {
    CallerContext {
        profile_id: "default".to_owned(),
        workspace_key: ws.to_owned(),
        tab_id: tab_id.to_owned(),
        role: CallerRole::Console,
        binding: None,
    }
}

fn worker_caller(ws: &str, tab_binding: TabBinding) -> CallerContext {
    CallerContext {
        profile_id: "default".to_owned(),
        workspace_key: ws.to_owned(),
        tab_id: tab_binding.tab_id.clone(),
        role: CallerRole::Worker,
        binding: Some(tab_binding),
    }
}

fn live_tab(ws: &str, console_id: &str, tab_binding: &TabBinding, name: &str) -> LiveTabSnapshot {
    LiveTabSnapshot {
        profile_id: "default".to_owned(),
        workspace_key: ws.to_owned(),
        workspace_console_tab_id: Some(console_id.to_owned()),
        tab_id: tab_binding.tab_id.clone(),
        numeric_session_id: Some(10),
        tab_name: name.to_owned(),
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
        live_instance: Some(tab_binding.instance.clone()),
        input_seq: tab_binding.input_seq,
        mailbox_read_only_signal: false,
        issue_closed_only_signal: false,
    }
}

fn code_rev(repo: &Path, branch: &str, sha: &str) -> CheckedRevision {
    CheckedRevision::Code {
        repo_root: repo.to_path_buf(),
        branch: branch.to_owned(),
        commit_sha: sha.to_owned(),
    }
}

#[allow(clippy::too_many_arguments)]
fn assign_submit_accept(
    service: &TaskReceiptService<MemoryStore>,
    console_id: &str,
    ws: &str,
    task_id: &str,
    assignment_id: &str,
    delivery_id: &str,
    tab_binding: &TabBinding,
    rev: CheckedRevision,
) {
    let console = console_caller(ws, console_id);
    service
        .assign_task(
            &console,
            AssignRequest {
                idempotency_key: format!("assign-{assignment_id}"),
                task_id: task_id.to_owned(),
                assignment_id: assignment_id.to_owned(),
                worker_tab_id: tab_binding.tab_id.clone(),
                worker_binding: tab_binding.clone(),
                work_kind: match rev {
                    CheckedRevision::Code { .. } => WorkKind::CodeChange,
                    CheckedRevision::Artifact { .. } => WorkKind::NonCode,
                },
                summary: "完成指定工作項目".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign");

    let worker = worker_caller(ws, tab_binding.clone());
    let rev_key = rev.key();
    service
        .submit_report(
            &worker,
            SubmitReportRequest {
                idempotency_key: format!("submit-{delivery_id}"),
                task_id: task_id.to_owned(),
                assignment_id: assignment_id.to_owned(),
                delivery_id: delivery_id.to_owned(),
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
                    kind: "commit".to_owned(),
                    value: rev_key.clone(),
                }],
                unverified_parts: vec!["fake fixture only".to_owned()],
                summary: "已補齊測試並提交".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2_000,
            },
        )
        .expect("submit");

    service
        .review_delivery(
            &console,
            ReviewRequest {
                idempotency_key: format!("review-{delivery_id}"),
                decision_id: format!("dec-{delivery_id}"),
                task_id: task_id.to_owned(),
                assignment_id: assignment_id.to_owned(),
                delivery_id: delivery_id.to_owned(),
                reviewed_revision_key: rev_key,
                verdict: ReviewVerdict::Accept,
                reason_code: "verified_delivery".to_owned(),
                note: "核對無誤".to_owned(),
                current_workspace_console_tab_id: Some(console_id.to_owned()),
                claimed_caller_tab_id: None,
                now_ms: 3_000,
            },
        )
        .expect("review accept");
}

#[test]
fn strict_identity_and_validation_helpers_reject_unknown_and_bad_input() {
    assert!(!strict_ids_equal(None, None));
    assert!(!strict_ids_equal(Some(""), Some("")));
    assert!(!strict_ids_equal(Some("   "), Some("   ")));
    assert!(!strict_ids_equal(Some("abc"), None));
    assert!(strict_ids_equal(Some("abc"), Some("abc")));
    assert!(!strict_ids_equal(Some("abc"), Some("def")));

    assert!(validate_id("task-001").is_ok());
    assert!(validate_id("").is_err());
    assert!(validate_id("bad\nid").is_err());
    assert!(validate_id("bidi\u{202e}id").is_err());

    assert!(validate_text("乾淨摘要", false).is_ok());
    assert!(validate_text("", false).is_err());
    assert!(validate_text("", true).is_ok());
    assert!(validate_text("bad\u{0007}text", false).is_err());

    assert!(validate_hex_digest("a1b2c3d", None).is_ok());
    assert!(validate_hex_digest("zzzzzzz", None).is_err());
    assert!(validate_hex_digest("a".repeat(64).as_str(), Some(64)).is_ok());
    assert!(validate_hex_digest("a".repeat(63).as_str(), Some(64)).is_err());
}

#[test]
fn all_three_agents_share_full_flow_and_never_infer_codex_resume() {
    let ws = "ws-demo";
    let console_id = "tab-console-001";
    let store = MemoryStore::new();
    let service = TaskReceiptService::new(store);
    let mut tabs = Vec::new();
    let mut pr_entries = Vec::new();
    let mut repos = Vec::new();

    for (idx, (kind, branch, expected_resume)) in [
        (
            AgentKind::Claude,
            "feat/claude-item",
            ResumeSupport::SupportedWithCaveat,
        ),
        (AgentKind::Agy, "feat/agy-item", ResumeSupport::LocalOnly),
        (
            AgentKind::Codex,
            "feat/codex-item",
            ResumeSupport::NotSupported,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = TempDir::new(&format!("agent-{idx}"));
        let (_, sha) = init_repo_with_feature_branch(dir.path(), branch);
        let tab_binding = binding(
            &format!("tab-worker-{idx}"),
            kind,
            idx as u32 + 1,
            Some(&format!("conv-{idx}")),
            1,
            10 + idx as u64,
        );
        assign_submit_accept(
            &service,
            console_id,
            ws,
            &format!("task-{idx}"),
            &format!("asgn-{idx}"),
            &format!("deliv-{idx}"),
            &tab_binding,
            code_rev(dir.path(), branch, &sha),
        );
        pr_entries.push((
            branch,
            PrLookupOutcome::Merged {
                pr_number: 100 + idx as u64,
                head_oid: sha,
            },
        ));
        let tab = live_tab(ws, console_id, &tab_binding, branch);
        assert_eq!(kind.resume_support(), expected_resume);
        tabs.push(tab);
        repos.push(dir);
    }

    let verifier = MapPrVerifier::new(pr_entries);
    let snap = evaluate_candidates(&service, &verifier, &tabs);
    assert!(snap.store_error.is_none());
    assert_eq!(snap.eligible.len(), 3);
    assert!(snap.retained.is_empty());

    let codex = snap
        .eligible
        .iter()
        .find(|e| e.agent_kind == AgentKind::Codex)
        .expect("codex eligible");
    assert_eq!(codex.resume_support, ResumeSupport::NotSupported);

    // Default selection MUST be zero checked; empty confirm closes nothing.
    let mut sel = SelectionState::empty();
    assert!(sel.selected_ids().is_empty());
    let owner = FakeTerminalOwner::new(tabs.clone(), Vec::new());
    let noop = execute_close_plan(&service, &verifier, &tabs, &sel, &owner);
    assert!(noop.closed.is_empty());
    assert!(owner.closed_tabs().is_empty());

    sel.select_all_eligible(&snap);
    assert_eq!(sel.selected_ids().len(), 3);
    let report = execute_close_plan(&service, &verifier, &tabs, &sel, &owner);
    assert_eq!(report.closed.len(), 3);
    assert!(report.skipped.is_empty());
    assert_eq!(owner.closed_tabs().len(), 3);
    // Keep repos alive until verification ends.
    drop(repos);
}

#[test]
fn server_derives_identity_and_rejects_spoofed_ids_or_wrong_console() {
    let ws = "ws-auth";
    let console_a = "tab-console-a";
    let console_b = "tab-console-b";
    let service = TaskReceiptService::new(MemoryStore::new());
    let repo = TempDir::new("auth-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/auth");
    let tb = binding("tab-w1", AgentKind::Claude, 10, Some("conv-a"), 1, 5);

    // Worker cannot assign tasks.
    let err = service
        .assign_task(
            &worker_caller(ws, tb.clone()),
            AssignRequest {
                idempotency_key: "bad-assign".to_owned(),
                task_id: "t1".to_owned(),
                assignment_id: "a1".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
                worker_binding: tb.clone(),
                work_kind: WorkKind::CodeChange,
                summary: "x".to_owned(),
                claimed_caller_tab_id: Some(console_a.to_owned()),
                now_ms: 1,
            },
        )
        .unwrap_err();
    assert!(matches!(
        err,
        ReceiptError::CallerIdentityMismatch | ReceiptError::UnauthorizedReviewer
    ));

    // Spoofed claimed_caller_tab_id by console is rejected.
    let err = service
        .assign_task(
            &console_caller(ws, console_a),
            AssignRequest {
                idempotency_key: "spoof-assign".to_owned(),
                task_id: "t1".to_owned(),
                assignment_id: "a1".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
                worker_binding: tb.clone(),
                work_kind: WorkKind::CodeChange,
                summary: "x".to_owned(),
                claimed_caller_tab_id: Some(console_b.to_owned()),
                now_ms: 1,
            },
        )
        .unwrap_err();
    assert_eq!(err, ReceiptError::CallerIdentityMismatch);

    // Proper assign + submit.
    service
        .assign_task(
            &console_caller(ws, console_a),
            AssignRequest {
                idempotency_key: "a1".to_owned(),
                task_id: "t1".to_owned(),
                assignment_id: "a1".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
                worker_binding: tb.clone(),
                work_kind: WorkKind::CodeChange,
                summary: "task".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1,
            },
        )
        .expect("assign");

    let rev = code_rev(repo.path(), "feat/auth", &sha);
    let rev_key = rev.key();
    service
        .submit_report(
            &worker_caller(ws, tb.clone()),
            SubmitReportRequest {
                idempotency_key: "d1".to_owned(),
                task_id: "t1".to_owned(),
                assignment_id: "a1".to_owned(),
                delivery_id: "d1".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: rev.clone(),
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "done".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2,
            },
        )
        .expect("submit");

    // Worker self-review rejected.
    assert_eq!(
        service
            .review_delivery(
                &worker_caller(ws, tb.clone()),
                ReviewRequest {
                    idempotency_key: "r-self".to_owned(),
                    decision_id: "dec-self".to_owned(),
                    task_id: "t1".to_owned(),
                    assignment_id: "a1".to_owned(),
                    delivery_id: "d1".to_owned(),
                    reviewed_revision_key: rev_key.clone(),
                    verdict: ReviewVerdict::Accept,
                    reason_code: "self".to_owned(),
                    note: "no".to_owned(),
                    current_workspace_console_tab_id: Some(console_a.to_owned()),
                    claimed_caller_tab_id: None,
                    now_ms: 3,
                },
            )
            .unwrap_err(),
        ReceiptError::UnauthorizedReviewer
    );

    // Wrong console rejected.
    assert_eq!(
        service
            .review_delivery(
                &console_caller(ws, console_b),
                ReviewRequest {
                    idempotency_key: "r-other".to_owned(),
                    decision_id: "dec-other".to_owned(),
                    task_id: "t1".to_owned(),
                    assignment_id: "a1".to_owned(),
                    delivery_id: "d1".to_owned(),
                    reviewed_revision_key: rev_key.clone(),
                    verdict: ReviewVerdict::Accept,
                    reason_code: "ok".to_owned(),
                    note: "no".to_owned(),
                    current_workspace_console_tab_id: Some(console_a.to_owned()),
                    claimed_caller_tab_id: None,
                    now_ms: 3,
                },
            )
            .unwrap_err(),
        ReceiptError::UnauthorizedReviewer
    );

    // Workspace console changed since assignment -> ConsoleChanged.
    assert_eq!(
        service
            .review_delivery(
                &console_caller(ws, console_a),
                ReviewRequest {
                    idempotency_key: "r-changed".to_owned(),
                    decision_id: "dec-changed".to_owned(),
                    task_id: "t1".to_owned(),
                    assignment_id: "a1".to_owned(),
                    delivery_id: "d1".to_owned(),
                    reviewed_revision_key: rev_key,
                    verdict: ReviewVerdict::Accept,
                    reason_code: "ok".to_owned(),
                    note: "changed".to_owned(),
                    current_workspace_console_tab_id: Some(console_b.to_owned()),
                    claimed_caller_tab_id: None,
                    now_ms: 3,
                },
            )
            .unwrap_err(),
        ReceiptError::ConsoleChanged
    );
}

#[test]
fn blocked_and_returned_deliveries_cannot_be_accepted_or_reused() {
    let ws = "ws-flow";
    let console_id = "tab-console";
    let service = TaskReceiptService::new(MemoryStore::new());
    let repo = TempDir::new("flow-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/flow");
    let tb = binding("tab-w", AgentKind::Agy, 20, Some("conv-flow"), 1, 8);
    let console = console_caller(ws, console_id);
    let worker = worker_caller(ws, tb.clone());
    let rev = code_rev(repo.path(), "feat/flow", &sha);
    let rev_key = rev.key();

    service
        .assign_task(
            &console,
            AssignRequest {
                idempotency_key: "asgn-flow".to_owned(),
                task_id: "t-flow".to_owned(),
                assignment_id: "a-flow".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
                worker_binding: tb.clone(),
                work_kind: WorkKind::CodeChange,
                summary: "flow".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1,
            },
        )
        .expect("assign");

    // Blocked report cannot be accepted.
    service
        .submit_report(
            &worker,
            SubmitReportRequest {
                idempotency_key: "blk-1".to_owned(),
                task_id: "t-flow".to_owned(),
                assignment_id: "a-flow".to_owned(),
                delivery_id: "blk-1".to_owned(),
                report_kind: ReportKind::Blocked,
                checked_revision: rev.clone(),
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "等待規格確認".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2,
            },
        )
        .expect("blocked report");
    assert_eq!(
        service
            .review_delivery(
                &console,
                ReviewRequest {
                    idempotency_key: "r-blk".to_owned(),
                    decision_id: "dec-blk".to_owned(),
                    task_id: "t-flow".to_owned(),
                    assignment_id: "a-flow".to_owned(),
                    delivery_id: "blk-1".to_owned(),
                    reviewed_revision_key: rev_key.clone(),
                    verdict: ReviewVerdict::Accept,
                    reason_code: "ok".to_owned(),
                    note: "no".to_owned(),
                    current_workspace_console_tab_id: Some(console_id.to_owned()),
                    claimed_caller_tab_id: None,
                    now_ms: 3,
                },
            )
            .unwrap_err(),
        ReceiptError::BlockedReportNotReviewable
    );

    // Submit delivery, then return it.
    service
        .submit_report(
            &worker,
            SubmitReportRequest {
                idempotency_key: "d-old".to_owned(),
                task_id: "t-flow".to_owned(),
                assignment_id: "a-flow".to_owned(),
                delivery_id: "d-old".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: rev.clone(),
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "初版交件".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 4,
            },
        )
        .expect("submit old");

    // Revision mismatch rejected.
    assert_eq!(
        service
            .review_delivery(
                &console,
                ReviewRequest {
                    idempotency_key: "r-mismatch".to_owned(),
                    decision_id: "dec-mismatch".to_owned(),
                    task_id: "t-flow".to_owned(),
                    assignment_id: "a-flow".to_owned(),
                    delivery_id: "d-old".to_owned(),
                    reviewed_revision_key: "wrong-rev".to_owned(),
                    verdict: ReviewVerdict::Accept,
                    reason_code: "ok".to_owned(),
                    note: "no".to_owned(),
                    current_workspace_console_tab_id: Some(console_id.to_owned()),
                    claimed_caller_tab_id: None,
                    now_ms: 5,
                },
            )
            .unwrap_err(),
        ReceiptError::RevisionMismatch
    );

    service
        .review_delivery(
            &console,
            ReviewRequest {
                idempotency_key: "r-ret".to_owned(),
                decision_id: "dec-ret".to_owned(),
                task_id: "t-flow".to_owned(),
                assignment_id: "a-flow".to_owned(),
                delivery_id: "d-old".to_owned(),
                reviewed_revision_key: rev_key.clone(),
                verdict: ReviewVerdict::Return,
                reason_code: "missing_tests".to_owned(),
                note: "缺測試".to_owned(),
                current_workspace_console_tab_id: Some(console_id.to_owned()),
                claimed_caller_tab_id: None,
                now_ms: 6,
            },
        )
        .expect("return old");

    // Returned delivery is permanently non-reusable.
    assert_eq!(
        service
            .review_delivery(
                &console,
                ReviewRequest {
                    idempotency_key: "r-reuse".to_owned(),
                    decision_id: "dec-reuse".to_owned(),
                    task_id: "t-flow".to_owned(),
                    assignment_id: "a-flow".to_owned(),
                    delivery_id: "d-old".to_owned(),
                    reviewed_revision_key: rev_key.clone(),
                    verdict: ReviewVerdict::Accept,
                    reason_code: "retry".to_owned(),
                    note: "should fail".to_owned(),
                    current_workspace_console_tab_id: Some(console_id.to_owned()),
                    claimed_caller_tab_id: None,
                    now_ms: 7,
                },
            )
            .unwrap_err(),
        ReceiptError::DeliveryAlreadyReturned
    );

    // Resubmitting a new delivery and accepting succeeds.
    service
        .submit_report(
            &worker,
            SubmitReportRequest {
                idempotency_key: "d-new".to_owned(),
                task_id: "t-flow".to_owned(),
                assignment_id: "a-flow".to_owned(),
                delivery_id: "d-new".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: rev,
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "補齊測試後重交".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 8,
            },
        )
        .expect("submit new");

    let dec = service
        .review_delivery(
            &console,
            ReviewRequest {
                idempotency_key: "r-new".to_owned(),
                decision_id: "dec-new".to_owned(),
                task_id: "t-flow".to_owned(),
                assignment_id: "a-flow".to_owned(),
                delivery_id: "d-new".to_owned(),
                reviewed_revision_key: rev_key,
                verdict: ReviewVerdict::Accept,
                reason_code: "verified_delivery".to_owned(),
                note: "ok".to_owned(),
                current_workspace_console_tab_id: Some(console_id.to_owned()),
                claimed_caller_tab_id: None,
                now_ms: 9,
            },
        )
        .expect("accept new");
    assert_eq!(dec.delivery_id, "d-new");
    let task = service.get_task("default", "t-flow").expect("get task");
    assert_eq!(task.state, TaskState::Accepted);
}

#[test]
fn idempotency_deduplicates_retries_and_rejects_conflicting_payloads() {
    let service = TaskReceiptService::new(MemoryStore::new());
    let console = console_caller("ws-idem", "tab-console");
    let tb = binding("tab-w", AgentKind::Claude, 3, Some("conv-idem"), 1, 1);

    let req = AssignRequest {
        idempotency_key: "same-key".to_owned(),
        task_id: "t-idem".to_owned(),
        assignment_id: "a-idem".to_owned(),
        worker_tab_id: tb.tab_id.clone(),
        worker_binding: tb.clone(),
        work_kind: WorkKind::CodeChange,
        summary: "first".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 100,
    };

    let first = service.assign_task(&console, req.clone()).expect("first");
    let retry = service.assign_task(&console, req.clone()).expect("retry");
    assert_eq!(first, retry);
    assert_eq!(
        service
            .list_tasks_for_workspace("default", "ws-idem")
            .expect("list")
            .len(),
        1
    );

    let mut mutated = req;
    mutated.summary = "different".to_owned();
    assert_eq!(
        service.assign_task(&console, mutated).unwrap_err(),
        ReceiptError::IdempotencyConflict
    );
}

#[test]
fn restart_snapshot_preserves_decisions_and_store_errors_fail_closed() {
    let ws = "ws-restart";
    let console_id = "tab-console";
    let store = MemoryStore::new();
    let service = TaskReceiptService::new(store);
    let repo = TempDir::new("restart-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/restart");
    let tb = binding("tab-r", AgentKind::Claude, 9, Some("conv-r"), 1, 2);

    assign_submit_accept(
        &service,
        console_id,
        ws,
        "t-restart",
        "a-restart",
        "d-restart",
        &tb,
        code_rev(repo.path(), "feat/restart", &sha),
    );

    let snapshot = service.store().snapshot_json().expect("snapshot json");
    let restored_store = MemoryStore::restore_from_json(&snapshot).expect("restore");
    let restored_service = TaskReceiptService::new(restored_store);
    let task = restored_service
        .get_task("default", "t-restart")
        .expect("task survives restart");
    assert_eq!(task.state, TaskState::Accepted);

    let verifier = MapPrVerifier::new(vec![(
        "feat/restart",
        PrLookupOutcome::Merged {
            pr_number: 55,
            head_oid: sha,
        },
    )]);
    let tab = live_tab(ws, console_id, &tb, "feat/restart");

    // Corrupt store fails closed (0 eligible).
    restored_service.store().set_corrupt(true);
    let snap = evaluate_candidates(&restored_service, &verifier, std::slice::from_ref(&tab));
    assert_eq!(snap.store_error, Some(ReceiptError::StoreCorrupt));
    assert!(snap.eligible.is_empty());
    assert_eq!(snap.retained.len(), 1);
    assert!(snap.retained[0]
        .reasons
        .contains(&RetentionReason::StoreError));

    // Unavailable store fails closed (0 eligible).
    restored_service.store().set_corrupt(false);
    restored_service.store().set_unavailable(true);
    let snap2 = evaluate_candidates(&restored_service, &verifier, &[tab]);
    assert_eq!(snap2.store_error, Some(ReceiptError::StoreUnavailable));
    assert!(snap2.eligible.is_empty());
}

#[test]
fn git_verification_supports_squash_merge_and_rejects_dirty_new_commit_or_bad_branch() {
    let dir = TempDir::new("squash");
    let (_, feat_sha) = init_repo_with_feature_branch(dir.path(), "feat/squash");
    // Simulate a further commit on the PR branch before squash merge.
    fs::write(dir.path().join("extra.txt"), "update branch\n").expect("extra");
    git(dir.path(), &["add", "extra.txt"]);
    git(dir.path(), &["commit", "-m", "pr head commit"]);
    let pr_head_sha = git(dir.path(), &["rev-parse", "HEAD"]);
    // Reset local branch back to submitted feat_sha (behind PR head after Update Branch).
    git(dir.path(), &["reset", "--hard", &feat_sha]);

    let merged_verifier = MapPrVerifier::new(vec![(
        "feat/squash",
        PrLookupOutcome::Merged {
            pr_number: 200,
            head_oid: pr_head_sha.clone(),
        },
    )]);
    assert!(
        verify_code_delivery(dir.path(), "feat/squash", &feat_sha, None, &merged_verifier)
            .is_empty()
    );

    // Open/draft PR blocked.
    let open_verifier = MapPrVerifier::new(vec![(
        "feat/squash",
        PrLookupOutcome::OpenOrDraft { pr_number: 201 },
    )]);
    assert!(
        verify_code_delivery(dir.path(), "feat/squash", &feat_sha, None, &open_verifier)
            .contains(&RetentionReason::PrNotMerged)
    );

    // Pending review blocked.
    let pending_verifier = MapPrVerifier::new(vec![(
        "feat/squash",
        PrLookupOutcome::PendingReview { pr_number: 202 },
    )]);
    assert!(verify_code_delivery(
        dir.path(),
        "feat/squash",
        &feat_sha,
        None,
        &pending_verifier
    )
    .contains(&RetentionReason::PrNotMerged));

    // PR lookup failure blocked.
    let offline_verifier = MapPrVerifier::new(vec![(
        "feat/squash",
        PrLookupOutcome::Failed(PrFailure::Offline),
    )]);
    assert!(verify_code_delivery(
        dir.path(),
        "feat/squash",
        &feat_sha,
        None,
        &offline_verifier
    )
    .contains(&RetentionReason::PrLookupFailed));

    // Revision not contained in merged PR blocked.
    let wrong_pr_verifier = MapPrVerifier::new(vec![(
        "feat/squash",
        PrLookupOutcome::Merged {
            pr_number: 203,
            head_oid: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        },
    )]);
    assert!(verify_code_delivery(
        dir.path(),
        "feat/squash",
        &feat_sha,
        None,
        &wrong_pr_verifier
    )
    .contains(&RetentionReason::RevisionNotInMergedPr));

    // Dirty untracked file blocked.
    fs::write(dir.path().join("untracked.tmp"), "wip\n").expect("untracked");
    assert!(
        verify_code_delivery(dir.path(), "feat/squash", &feat_sha, None, &merged_verifier)
            .contains(&RetentionReason::DirtyWorktree)
    );
    fs::remove_file(dir.path().join("untracked.tmp")).expect("rm untracked");

    // New local commit after review blocked.
    fs::write(dir.path().join("more.txt"), "new commit\n").expect("more");
    git(dir.path(), &["add", "more.txt"]);
    git(dir.path(), &["commit", "-m", "after review"]);
    assert!(
        verify_code_delivery(dir.path(), "feat/squash", &feat_sha, None, &merged_verifier)
            .contains(&RetentionReason::NewCommitAfterReview)
    );

    // Detached HEAD blocked.
    git(dir.path(), &["checkout", "--detach", &feat_sha]);
    assert!(
        verify_code_delivery(dir.path(), "feat/squash", &feat_sha, None, &merged_verifier)
            .contains(&RetentionReason::DetachedHead)
    );

    // Default branch blocked.
    git(dir.path(), &["checkout", "main"]);
    let main_sha = git(dir.path(), &["rev-parse", "HEAD"]);
    assert!(
        verify_code_delivery(dir.path(), "main", &main_sha, None, &merged_verifier)
            .contains(&RetentionReason::DefaultBranch)
    );
}

#[test]
fn cli_pr_verifier_works_with_stub_gh_and_glab_scripts() {
    let dir = TempDir::new("stubs");
    let repo = dir.path().join("repo");
    let (_, sha) = init_repo_with_feature_branch(&repo, "feat/stub");

    let gh_ok = write_stub_script(
        dir.path(),
        "gh-ok",
        &format!(
            r#"echo '[{{"number":321,"state":"MERGED","isDraft":false,"headRefOid":"{sha}","reviewDecision":"APPROVED"}}]'"#
        ),
    );
    let glab_ok = write_stub_script(
        dir.path(),
        "glab-ok",
        &format!(r#"echo '[{{"iid":77,"state":"merged","draft":false,"sha":"{sha}"}}]'"#),
    );
    let verifier = CliPrVerifier {
        gh_path: gh_ok,
        glab_path: glab_ok,
        search_path: vec![dir.path().to_path_buf()],
    };

    assert_eq!(
        verifier.check_branch(
            &repo,
            "feat/stub",
            Some(&PrHint {
                provider: PrProvider::GitHub,
                number: 321,
            }),
        ),
        PrLookupOutcome::Merged {
            pr_number: 321,
            head_oid: sha.clone(),
        }
    );
    assert_eq!(
        verifier.check_branch(
            &repo,
            "feat/stub",
            Some(&PrHint {
                provider: PrProvider::GitLab,
                number: 77,
            }),
        ),
        PrLookupOutcome::Merged {
            pr_number: 77,
            head_oid: sha,
        }
    );

    // Missing binary fails cleanly.
    let missing = CliPrVerifier {
        gh_path: dir.path().join("does-not-exist-gh"),
        glab_path: dir.path().join("does-not-exist-glab"),
        search_path: vec![],
    };
    assert_eq!(
        missing.check_branch(
            &repo,
            "feat/stub",
            Some(&PrHint {
                provider: PrProvider::GitHub,
                number: 1,
            }),
        ),
        PrLookupOutcome::Failed(PrFailure::ToolMissing)
    );
}

#[test]
fn non_code_artifact_requires_saved_file_matching_sha256_and_blocks_escape() {
    let ws = TempDir::new("artifact-ws");
    let outside = TempDir::new("outside");
    let docs_dir = ws.path().join("docs");
    fs::create_dir_all(&docs_dir).expect("docs dir");
    let content = b"approved specification artifact\n";
    let digest = sha256_hex(content);
    fs::write(docs_dir.join("spec.md"), content).expect("write spec");

    assert!(verify_non_code_artifact(ws.path(), Path::new("docs/spec.md"), &digest).is_empty());

    // Missing file retained.
    assert!(
        verify_non_code_artifact(ws.path(), Path::new("docs/missing.md"), &digest)
            .contains(&RetentionReason::ArtifactMissingOrUnverifiable)
    );

    // Hash mismatch retained.
    let wrong_digest = "0".repeat(64);
    assert!(
        verify_non_code_artifact(ws.path(), Path::new("docs/spec.md"), &wrong_digest)
            .contains(&RetentionReason::ArtifactHashMismatch)
    );

    // Symlink escape retained.
    let secret = outside.path().join("secret.md");
    fs::write(&secret, content).expect("write outside");
    std::os::unix::fs::symlink(&secret, docs_dir.join("escape.md")).expect("symlink");
    assert!(
        verify_non_code_artifact(ws.path(), Path::new("docs/escape.md"), &digest)
            .contains(&RetentionReason::ArtifactMissingOrUnverifiable)
    );
}

#[test]
fn anti_stale_non_signals_and_live_safety_protections_retain_tabs() {
    let ws = "ws-safety";
    let console_id = "tab-console";
    let service = TaskReceiptService::new(MemoryStore::new());
    let repo = TempDir::new("safety-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/safe");
    let tb = binding("tab-safe", AgentKind::Claude, 40, Some("conv-safe"), 1, 12);

    assign_submit_accept(
        &service,
        console_id,
        ws,
        "t-safe",
        "a-safe",
        "d-safe",
        &tb,
        code_rev(repo.path(), "feat/safe", &sha),
    );
    let verifier = MapPrVerifier::new(vec![(
        "feat/safe",
        PrLookupOutcome::Merged {
            pr_number: 88,
            head_oid: sha.clone(),
        },
    )]);

    // Tab with no receipt but Done + mailbox read + closed issue MUST stay retained.
    let no_receipt_tb = binding("tab-no-rcpt", AgentKind::Claude, 41, Some("conv-nr"), 1, 0);
    let mut no_receipt_tab = live_tab(ws, console_id, &no_receipt_tb, "no-rcpt");
    no_receipt_tab.agent_state = AgentLiveState::Done;
    no_receipt_tab.mailbox_read_only_signal = true;
    no_receipt_tab.issue_closed_only_signal = true;
    let nr_snap = evaluate_candidates(&service, &verifier, &[no_receipt_tab]);
    assert!(nr_snap.eligible.is_empty());
    assert!(nr_snap.retained[0]
        .reasons
        .contains(&RetentionReason::NoReceipt));

    // Reopened tab, conversation replaced, unknown instance, input_seq changed, console changed.
    type LiveMutation = (Box<dyn Fn(&mut LiveTabSnapshot)>, RetentionReason);
    let cases: Vec<LiveMutation> = vec![
        (
            Box::new(|t| t.is_console = true),
            RetentionReason::IsConsole,
        ),
        (Box::new(|t| t.pinned = true), RetentionReason::IsPinned),
        (Box::new(|t| t.is_shell = true), RetentionReason::IsShell),
        (
            Box::new(|t| t.is_private_tty = true),
            RetentionReason::IsPrivateTty,
        ),
        (
            Box::new(|t| t.lazy_or_resuming_217 = true),
            RetentionReason::LazyOrResumingTab,
        ),
        (
            Box::new(|t| t.daemon_reachable = false),
            RetentionReason::DaemonUnreachable,
        ),
        (
            Box::new(|t| t.tab_reopen_epoch = 2),
            RetentionReason::TabReopened,
        ),
        (
            Box::new(|t| {
                if let Some(inst) = &mut t.live_instance {
                    inst.conversation_id = Some("conv-replaced".to_owned());
                }
            }),
            RetentionReason::ConversationReplaced,
        ),
        (
            Box::new(|t| t.live_instance = None),
            RetentionReason::UnknownIdentity,
        ),
        (
            Box::new(|t| {
                if let Some(inst) = &mut t.live_instance {
                    inst.conversation_id = None;
                }
            }),
            RetentionReason::UnknownIdentity,
        ),
        (
            Box::new(|t| t.workspace_console_tab_id = Some("tab-new-console".to_owned())),
            RetentionReason::ConsoleChanged,
        ),
        (
            Box::new(|t| t.input_seq += 1),
            RetentionReason::InputSeqChanged,
        ),
        (
            Box::new(|t| t.agent_state = AgentLiveState::Working),
            RetentionReason::AgentActive,
        ),
        (
            Box::new(|t| t.agent_state = AgentLiveState::Unknown),
            RetentionReason::AgentActive,
        ),
        (Box::new(|t| t.subtasks = 1), RetentionReason::AgentActive),
        (
            Box::new(|t| t.has_stopped_job = true),
            RetentionReason::AgentActive,
        ),
        (
            Box::new(|t| t.asking_user = true),
            RetentionReason::PendingAskUser,
        ),
        (
            Box::new(|t| t.has_pending_loop_or_cron = true),
            RetentionReason::PendingLoopOrCron,
        ),
        (
            Box::new(|t| t.has_background_or_detached_process = true),
            RetentionReason::BackgroundProcessActive,
        ),
        (
            Box::new(|t| t.has_held_text = true),
            RetentionReason::HeldTextPending,
        ),
        (
            Box::new(|t| t.input_box = InputBoxState::HasDraft),
            RetentionReason::UnsentDraftOrInput,
        ),
        (
            Box::new(|t| t.input_box = InputBoxState::HasStashedDraft),
            RetentionReason::UnsentDraftOrInput,
        ),
        (
            Box::new(|t| t.input_box = InputBoxState::ShellMode),
            RetentionReason::UnsentDraftOrInput,
        ),
        (
            Box::new(|t| t.input_box = InputBoxState::MenuOpen),
            RetentionReason::UnsentDraftOrInput,
        ),
        (
            Box::new(|t| t.input_box = InputBoxState::Unreadable),
            RetentionReason::InputBoxUnreadable,
        ),
    ];

    for (mutate, expected_reason) in cases {
        let mut tab = live_tab(ws, console_id, &tb, "feat/safe");
        mutate(&mut tab);
        let snap = evaluate_candidates(&service, &verifier, &[tab]);
        assert!(
            snap.eligible.is_empty(),
            "expected retained for {expected_reason:?}"
        );
        assert!(
            snap.retained[0].reasons.contains(&expected_reason),
            "expected {expected_reason:?}, got {:?}",
            snap.retained[0].reasons
        );
    }

    // Tab rename MUST NOT break binding; numeric_session_id reuse MUST NOT inherit acceptance.
    let mut renamed = live_tab(ws, console_id, &tb, "renamed-tab-title");
    renamed.numeric_session_id = Some(999);
    let snap_renamed = evaluate_candidates(&service, &verifier, &[renamed]);
    assert_eq!(snap_renamed.eligible.len(), 1);

    let other_tb = binding(
        "tab-different-uuid",
        AgentKind::Claude,
        40,
        Some("conv-safe"),
        1,
        12,
    );
    let mut reused_num = live_tab(ws, console_id, &other_tb, "feat/safe");
    reused_num.numeric_session_id = Some(10);
    let snap_reused = evaluate_candidates(&service, &verifier, &[reused_num]);
    assert!(snap_reused.eligible.is_empty());
    assert!(snap_reused.retained[0]
        .reasons
        .contains(&RetentionReason::NoReceipt));

    // Multi-task on same tab: newer unaccepted task retains entire tab.
    let tb_gen2 = binding("tab-safe", AgentKind::Claude, 40, Some("conv-safe"), 2, 12);
    service
        .assign_task(
            &console_caller(ws, console_id),
            AssignRequest {
                idempotency_key: "a-safe-2".to_owned(),
                task_id: "t-safe-2".to_owned(),
                assignment_id: "a-safe-2".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
                worker_binding: tb_gen2,
                work_kind: WorkKind::CodeChange,
                summary: "follow-up".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 9_000,
            },
        )
        .expect("assign gen2");
    let snap_multi = evaluate_candidates(
        &service,
        &verifier,
        &[live_tab(ws, console_id, &tb, "feat/safe")],
    );
    assert!(snap_multi.eligible.is_empty());
    assert!(snap_multi.retained[0]
        .reasons
        .contains(&RetentionReason::MultiTaskOpen));
}

#[test]
fn tab_switch_return_recomputes_and_phase_b_rejects_race_and_pool_overflow() {
    let ws = "ws-gate";
    let console_id = "tab-console";
    let service = TaskReceiptService::new(MemoryStore::new());
    let mut tabs = Vec::new();
    let mut pr_entries = Vec::new();
    let mut repos = Vec::new();

    for (idx, (kind, branch)) in [
        (AgentKind::Claude, "feat/g1"),
        (AgentKind::Agy, "feat/g2"),
        (AgentKind::Codex, "feat/g3"),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = TempDir::new(&format!("gate-{idx}"));
        let (_, sha) = init_repo_with_feature_branch(dir.path(), branch);
        let tb = binding(
            &format!("tab-g{idx}"),
            kind,
            70 + idx as u32,
            Some(&format!("conv-g{idx}")),
            1,
            20,
        );
        assign_submit_accept(
            &service,
            console_id,
            ws,
            &format!("tg-{idx}"),
            &format!("ag-{idx}"),
            &format!("dg-{idx}"),
            &tb,
            code_rev(dir.path(), branch, &sha),
        );
        pr_entries.push((
            branch,
            PrLookupOutcome::Merged {
                pr_number: 400 + idx as u64,
                head_oid: sha,
            },
        ));
        tabs.push(live_tab(ws, console_id, &tb, branch));
        repos.push(dir);
    }

    let verifier = MapPrVerifier::new(pr_entries);
    let initial = evaluate_candidates(&service, &verifier, &tabs);
    assert_eq!(initial.eligible.len(), 3);

    // Switch to tab and return: tab-g0 gets a draft while away.
    let mut sel = SelectionState::empty();
    sel.toggle("tab-g0", &initial);
    sel.toggle("tab-g1", &initial);
    let mut returned_tabs = tabs.clone();
    returned_tabs[0].input_box = InputBoxState::HasDraft;
    let fresh = evaluate_candidates(&service, &verifier, &returned_tabs);
    let recomputed = sel.recompute_on_return(&fresh);
    assert_eq!(recomputed.kept, vec!["tab-g1".to_owned()]);
    assert_eq!(recomputed.dropped.len(), 1);
    assert_eq!(recomputed.dropped[0].0, "tab-g0");
    assert_eq!(sel.selected_ids(), vec!["tab-g1".to_owned()]);

    // Phase B race: input_seq increments on Codex and Agy starts Working right before close.
    let mut full_sel = SelectionState::empty();
    full_sel.select_all_eligible(&initial);
    let owner = FakeTerminalOwner::new(tabs.clone(), Vec::new());
    owner.mutate_tab("tab-g2", |t| t.input_seq += 1);
    owner.mutate_tab("tab-g1", |t| t.agent_state = AgentLiveState::Working);
    let race_report = execute_close_plan(&service, &verifier, &tabs, &full_sel, &owner);
    assert_eq!(race_report.closed, vec!["tab-g0".to_owned()]);
    assert_eq!(race_report.skipped.len(), 2);
    assert!(race_report
        .skipped
        .iter()
        .any(|(id, rs)| id == "tab-g2" && rs.contains(&RetentionReason::InputSeqChanged)));
    assert!(race_report
        .skipped
        .iter()
        .any(|(id, rs)| id == "tab-g1" && rs.contains(&RetentionReason::AgentActive)));

    // 20-slot soft-close pool with 19 live-parked terminals: close 1, skip 2 without evicting live.
    let live_pool: Vec<UndoPoolEntry> = (0..UNDO_POOL_LIMIT - 1)
        .map(|i| UndoPoolEntry {
            tab_id: format!("parked-live-{i}"),
            has_live_terminal: true,
        })
        .collect();
    let tight_owner = FakeTerminalOwner::new(tabs.clone(), live_pool);
    let tight_report = execute_close_plan(&service, &verifier, &tabs, &full_sel, &tight_owner);
    assert_eq!(tight_report.closed.len(), 1);
    assert_eq!(tight_report.skipped.len(), 2);
    assert!(tight_report
        .skipped
        .iter()
        .all(|(_, rs)| rs.contains(&RetentionReason::UndoPoolLiveFull)));
    assert_eq!(tight_owner.undo_pool().len(), UNDO_POOL_LIMIT);
    assert!(tight_owner.undo_pool().iter().all(|e| e.has_live_terminal));

    // Cold tombstones in the 20-slot pool do NOT block closing when oldest is already cold.
    let mut mixed_pool: Vec<UndoPoolEntry> = (0..UNDO_POOL_LIMIT)
        .map(|i| UndoPoolEntry {
            tab_id: format!("parked-cold-{i}"),
            has_live_terminal: i >= 3,
        })
        .collect();
    let mixed_owner = FakeTerminalOwner::new(tabs.clone(), mixed_pool.clone());
    let mixed_report = execute_close_plan(&service, &verifier, &tabs, &full_sel, &mixed_owner);
    assert_eq!(mixed_report.closed.len(), 3);
    assert!(mixed_report.skipped.is_empty());
    mixed_pool.clear();

    // Direct Phase B unit check: gate returns Skipped rather than forcing close.
    let direct_gate = FakeTerminalOwner::new(
        tabs.clone(),
        (0..UNDO_POOL_LIMIT)
            .map(|i| UndoPoolEntry {
                tab_id: format!("full-{i}"),
                has_live_terminal: true,
            })
            .collect(),
    );
    match direct_gate.check_and_soft_close(&initial.eligible[0]) {
        CloseGateResult::Skipped { reasons, .. } => {
            assert!(reasons.contains(&RetentionReason::UndoPoolLiveFull));
        }
        other => panic!("expected Skipped, got {other:?}"),
    }
    drop(repos);
}

#[test]
fn retention_labels_are_plain_chinese_and_never_leak_canary_secrets() {
    let canary_draft = "CANARY_SECRET_DRAFT_9911";
    let canary_question = "CANARY_SECRET_QUESTION_8822";
    let all_reasons = [
        RetentionReason::IsConsole,
        RetentionReason::IsPinned,
        RetentionReason::IsShell,
        RetentionReason::IsPrivateTty,
        RetentionReason::LazyOrResumingTab,
        RetentionReason::DefaultBranch,
        RetentionReason::DetachedHead,
        RetentionReason::NoReceipt,
        RetentionReason::NotLatestAssignment,
        RetentionReason::PendingReview,
        RetentionReason::ReturnedDelivery,
        RetentionReason::BlockedReport,
        RetentionReason::MultiTaskOpen,
        RetentionReason::UnknownIdentity,
        RetentionReason::StaleInstance,
        RetentionReason::TabReopened,
        RetentionReason::ConversationReplaced,
        RetentionReason::ConsoleChanged,
        RetentionReason::InputSeqChanged,
        RetentionReason::DirtyWorktree,
        RetentionReason::WorktreeCheckFailed,
        RetentionReason::NewCommitAfterReview,
        RetentionReason::PrNotMerged,
        RetentionReason::RevisionNotInMergedPr,
        RetentionReason::PrLookupFailed,
        RetentionReason::ArtifactMissingOrUnverifiable,
        RetentionReason::ArtifactHashMismatch,
        RetentionReason::AgentActive,
        RetentionReason::PendingAskUser,
        RetentionReason::PendingLoopOrCron,
        RetentionReason::BackgroundProcessActive,
        RetentionReason::HeldTextPending,
        RetentionReason::UnsentDraftOrInput,
        RetentionReason::InputBoxUnreadable,
        RetentionReason::DaemonUnreachable,
        RetentionReason::StoreError,
        RetentionReason::UndoPoolLiveFull,
    ];
    for reason in all_reasons {
        let label = reason.plain_label();
        assert!(!label.is_empty());
        assert!(!label.contains(canary_draft));
        assert!(!label.contains(canary_question));
        assert!(!label.contains("input_seq"));
        assert!(!label.contains("SQLite"));
        assert!(!label.contains("階段"));
    }
}
