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
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use task_receipts::commands::{
    execute_command, parse_cli_verb, parse_command_json, CommandContext, CommandError,
    TaskReceiptCommandOutput,
};
use task_receipts::evaluator::{
    evaluate_candidates, execute_close_plan, AgentLiveState, CloseGateResult, FakeTerminalOwner,
    InputBoxState, LiveTabSnapshot, SelectionState, TerminalOwnerGate, UndoPoolEntry,
};
use task_receipts::git_verify::{
    verify_code_delivery, verify_non_code_artifact, CliPrVerifier, PrFailure, PrLookupOutcome,
    PrVerifier, MAX_API_PAGES, MAX_API_PAGE_SIZE,
};
use task_receipts::model::{
    strict_ids_equal, validate_hex_digest, validate_id, validate_text, work_roots_match, AgentKind,
    AssignRequest, CallerContext, CallerRole, CheckOutcome, CheckRecord, CheckedRevision,
    DecisionRecord, DeliveryRecord, EvidenceRef, LiveAgentInstance, LiveTargetGuard,
    LiveTargetResolver, LiveTargetState, PrHint, PrProvider, ReceiptError, ReportKind,
    ResumeSupport, RetentionReason, ReviewRequest, ReviewVerdict, SubmitReportRequest, TabBinding,
    TaskRecord, TaskState, WorkKind, WorkerTargetContext, UNDO_POOL_LIMIT,
};
use task_receipts::service::TaskReceiptService;
use task_receipts::store::{MemoryStore, ReceiptStore, StoreSnapshot};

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
    git(dir, &["update-ref", "refs/remotes/origin/main", &base_sha]);
    git(
        dir,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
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
        work_root: None,
    }
}

fn worker_target(
    ws: &str,
    tab_id: &str,
    tab_binding: Option<TabBinding>,
    work_root: Option<&Path>,
) -> WorkerTargetContext {
    WorkerTargetContext {
        profile_id: "default".to_owned(),
        workspace_key: ws.to_owned(),
        tab_id: tab_id.to_owned(),
        binding: tab_binding,
        work_root: work_root.map(Path::to_path_buf),
    }
}

fn worker_caller(ws: &str, tab_binding: TabBinding, work_root: Option<&Path>) -> CallerContext {
    CallerContext {
        profile_id: "default".to_owned(),
        workspace_key: ws.to_owned(),
        tab_id: tab_binding.tab_id.clone(),
        role: CallerRole::Worker,
        binding: Some(tab_binding),
        work_root: work_root.map(Path::to_path_buf),
    }
}

fn live_tab(
    ws: &str,
    console_id: &str,
    tab_binding: &TabBinding,
    work_root: &Path,
    name: &str,
) -> LiveTabSnapshot {
    LiveTabSnapshot {
        profile_id: "default".to_owned(),
        workspace_key: ws.to_owned(),
        workspace_console_tab_id: Some(console_id.to_owned()),
        tab_id: tab_binding.tab_id.clone(),
        work_root: work_root.to_path_buf(),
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
        active_task_generation: tab_binding.task_generation,
        live_instance: Some(tab_binding.instance.clone()),
        input_seq: tab_binding.input_seq,
        mailbox_read_only_signal: false,
        issue_closed_only_signal: false,
    }
}

fn live_owner(tabs: Vec<LiveTabSnapshot>) -> Arc<FakeTerminalOwner> {
    Arc::new(FakeTerminalOwner::new(tabs, Vec::new()))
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
    let rev_root = match &rev {
        CheckedRevision::Code { repo_root, .. } => repo_root.as_path(),
        CheckedRevision::Artifact { workspace_root, .. } => workspace_root.as_path(),
    };
    let target = worker_target(
        ws,
        &tab_binding.tab_id,
        Some(tab_binding.clone()),
        Some(rev_root),
    );
    service
        .assign_task(
            &console,
            &target,
            AssignRequest {
                idempotency_key: format!("assign-{assignment_id}"),
                task_id: task_id.to_owned(),
                assignment_id: assignment_id.to_owned(),
                worker_tab_id: tab_binding.tab_id.clone(),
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

    let worker = worker_caller(ws, tab_binding.clone(), Some(rev_root));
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
    let mut tabs = Vec::new();
    let mut pr_entries = Vec::new();
    let mut repos = Vec::new();
    let mut fixtures = Vec::new();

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
        let tab = live_tab(ws, console_id, &tab_binding, dir.path(), branch);
        assert_eq!(kind.resume_support(), expected_resume);
        tabs.push(tab);
        pr_entries.push((
            branch,
            PrLookupOutcome::Merged {
                pr_number: 100 + idx as u64,
                head_oid: sha.clone(),
            },
        ));
        fixtures.push((idx, tab_binding, branch, sha));
        repos.push(dir);
    }

    let service =
        TaskReceiptService::new_with_live_resolver(MemoryStore::new(), live_owner(tabs.clone()));
    for (idx, tab_binding, branch, sha) in fixtures {
        assign_submit_accept(
            &service,
            console_id,
            ws,
            &format!("task-{idx}"),
            &format!("asgn-{idx}"),
            &format!("deliv-{idx}"),
            &tab_binding,
            code_rev(repos[idx].path(), branch, &sha),
        );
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
    let repo = TempDir::new("auth-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/auth");
    let tb = binding("tab-w1", AgentKind::Claude, 10, Some("conv-a"), 1, 5);
    let service = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![live_tab(ws, console_a, &tb, repo.path(), "feat/auth")]),
    );

    // Worker cannot assign tasks.
    let err = service
        .assign_task(
            &worker_caller(ws, tb.clone(), Some(repo.path())),
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "bad-assign".to_owned(),
                task_id: "t1".to_owned(),
                assignment_id: "a1".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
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
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "spoof-assign".to_owned(),
                task_id: "t1".to_owned(),
                assignment_id: "a1".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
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
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "a1".to_owned(),
                task_id: "t1".to_owned(),
                assignment_id: "a1".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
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
            &worker_caller(ws, tb.clone(), Some(repo.path())),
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
                &worker_caller(ws, tb.clone(), Some(repo.path())),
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
    let repo = TempDir::new("flow-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/flow");
    let tb = binding("tab-w", AgentKind::Agy, 20, Some("conv-flow"), 1, 8);
    let service = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![live_tab(
            ws,
            console_id,
            &tb,
            repo.path(),
            "feat/flow",
        )]),
    );
    let console = console_caller(ws, console_id);
    let worker = worker_caller(ws, tb.clone(), Some(repo.path()));
    let rev = code_rev(repo.path(), "feat/flow", &sha);
    let rev_key = rev.key();

    service
        .assign_task(
            &console,
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "asgn-flow".to_owned(),
                task_id: "t-flow".to_owned(),
                assignment_id: "a-flow".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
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
    let console = console_caller("ws-idem", "tab-console");
    let worker_dir = TempDir::new("idem-worker");
    let tb = binding("tab-w", AgentKind::Claude, 3, Some("conv-idem"), 1, 1);
    let service = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![live_tab(
            "ws-idem",
            "tab-console",
            &tb,
            worker_dir.path(),
            "idem",
        )]),
    );
    let target = worker_target(
        "ws-idem",
        &tb.tab_id,
        Some(tb.clone()),
        Some(worker_dir.path()),
    );

    let req = AssignRequest {
        idempotency_key: "same-key".to_owned(),
        task_id: "t-idem".to_owned(),
        assignment_id: "a-idem".to_owned(),
        worker_tab_id: tb.tab_id.clone(),
        work_kind: WorkKind::CodeChange,
        summary: "first".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 100,
    };

    let first = service
        .assign_task(&console, &target, req.clone())
        .expect("first");
    let retry = service
        .assign_task(&console, &target, req.clone())
        .expect("retry");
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
        service.assign_task(&console, &target, mutated).unwrap_err(),
        ReceiptError::IdempotencyConflict
    );
}

#[test]
fn restart_snapshot_preserves_decisions_and_store_errors_fail_closed() {
    let ws = "ws-restart";
    let console_id = "tab-console";
    let store = MemoryStore::new();
    let repo = TempDir::new("restart-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/restart");
    let tb = binding("tab-r", AgentKind::Claude, 9, Some("conv-r"), 1, 2);
    let service = TaskReceiptService::new_with_live_resolver(
        store,
        live_owner(vec![live_tab(
            ws,
            console_id,
            &tb,
            repo.path(),
            "feat/restart",
        )]),
    );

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
    let tab = live_tab(ws, console_id, &tb, repo.path(), "feat/restart");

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
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example-org/demo-repo.git",
        ],
    );

    let gh_ok = write_stub_script(
        dir.path(),
        "gh-ok",
        &format!(
            r#"echo '[{{"number":321,"state":"merged","draft":false,"merged_at":"2026-12-29T10:00:00Z","head":{{"ref":"feat/stub","sha":"{sha}","repo":{{"full_name":"example-org/demo-repo"}}}},"base":{{"repo":{{"full_name":"example-org/demo-repo"}}}}}}]'"#
        ),
    );
    let glab_ok = write_stub_script(
        dir.path(),
        "glab-ok",
        &format!(
            r#"case "$*" in
  *merge_requests*)
    echo '[{{"iid":77,"state":"merged","draft":false,"source_branch":"feat/stub","source_project_id":42,"target_project_id":42,"sha":"{sha}"}}]'
    ;;
  *projects/example-group%2Fdemo-repo*)
    echo '{{"id":42,"path_with_namespace":"example-group/demo-repo"}}'
    ;;
  *)
    echo '[]'
    ;;
esac"#
        ),
    );
    let verifier = CliPrVerifier {
        gh_path: gh_ok,
        glab_path: glab_ok,
        search_path: vec![dir.path().to_path_buf()],
        page_size: 20,
        max_pages: 5,
        timeout: std::time::Duration::from_secs(2),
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

    git(
        &repo,
        &[
            "remote",
            "set-url",
            "origin",
            "https://gitlab.com/example-group/demo-repo.git",
        ],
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

    // Missing binary fails cleanly when hint provider matches remote; mismatched hint fails with InvalidRemote.
    let missing = CliPrVerifier {
        gh_path: dir.path().join("does-not-exist-gh"),
        glab_path: dir.path().join("does-not-exist-glab"),
        search_path: vec![],
        page_size: 20,
        max_pages: 5,
        timeout: std::time::Duration::from_secs(2),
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
        PrLookupOutcome::Failed(PrFailure::InvalidRemote)
    );
    assert_eq!(
        missing.check_branch(
            &repo,
            "feat/stub",
            Some(&PrHint {
                provider: PrProvider::GitLab,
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
    let repo = TempDir::new("safety-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/safe");
    let tb = binding("tab-safe", AgentKind::Claude, 40, Some("conv-safe"), 1, 12);
    let service = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![live_tab(
            ws,
            console_id,
            &tb,
            repo.path(),
            "feat/safe",
        )]),
    );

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
    let mut no_receipt_tab = live_tab(ws, console_id, &no_receipt_tb, repo.path(), "no-rcpt");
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
        let mut tab = live_tab(ws, console_id, &tb, repo.path(), "feat/safe");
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
    let mut renamed = live_tab(ws, console_id, &tb, repo.path(), "renamed-tab-title");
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
    let mut reused_num = live_tab(ws, console_id, &other_tb, repo.path(), "feat/safe");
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
            &worker_target(ws, &tb.tab_id, Some(tb_gen2), Some(repo.path())),
            AssignRequest {
                idempotency_key: "a-safe-2".to_owned(),
                task_id: "t-safe-2".to_owned(),
                assignment_id: "a-safe-2".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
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
        &[live_tab(ws, console_id, &tb, repo.path(), "feat/safe")],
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
    let mut tabs = Vec::new();
    let mut pr_entries = Vec::new();
    let mut repos = Vec::new();
    let mut fixtures = Vec::new();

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
        tabs.push(live_tab(ws, console_id, &tb, dir.path(), branch));
        pr_entries.push((
            branch,
            PrLookupOutcome::Merged {
                pr_number: 400 + idx as u64,
                head_oid: sha.clone(),
            },
        ));
        fixtures.push((idx, tb, branch, sha));
        repos.push(dir);
    }

    let service =
        TaskReceiptService::new_with_live_resolver(MemoryStore::new(), live_owner(tabs.clone()));
    for (idx, tb, branch, sha) in fixtures {
        assign_submit_accept(
            &service,
            console_id,
            ws,
            &format!("tg-{idx}"),
            &format!("ag-{idx}"),
            &format!("dg-{idx}"),
            &tb,
            code_rev(repos[idx].path(), branch, &sha),
        );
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
    match direct_gate.check_and_soft_close(&initial.eligible[0], Ok(())) {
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
        RetentionReason::SelectionStale,
        RetentionReason::UntrustedWorkRoot,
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

#[test]
fn gap1_selection_token_drops_on_new_or_switched_accepted_task_without_keystrokes() {
    let ws = "ws-bind";
    let console_id = "tab-console";
    let repo = TempDir::new("bind-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/bind");
    let store = MemoryStore::new();
    let tb1 = binding("tab-b1", AgentKind::Claude, 100, Some("conv-b1"), 1, 10);
    let service = TaskReceiptService::new_with_live_resolver(
        store,
        live_owner(vec![live_tab(
            ws,
            console_id,
            &tb1,
            repo.path(),
            "feat/bind",
        )]),
    );
    let mut console = console_caller(ws, console_id);
    console.work_root = Some(repo.path().to_path_buf());

    // Assign, submit, accept task-1.
    assign_submit_accept(
        &service,
        console_id,
        ws,
        "task-b1-1",
        "asgn-b1-1",
        "deliv-b1-1",
        &tb1,
        code_rev(repo.path(), "feat/bind", &sha),
    );
    let verifier = MapPrVerifier::new(vec![(
        "feat/bind",
        PrLookupOutcome::Merged {
            pr_number: 501,
            head_oid: sha.clone(),
        },
    )]);
    let mut tab = live_tab(ws, console_id, &tb1, repo.path(), "feat/bind");
    tab.work_root = repo.path().to_path_buf();

    let snap1 = evaluate_candidates(&service, &verifier, std::slice::from_ref(&tab));
    assert_eq!(snap1.eligible.len(), 1);
    let mut sel = SelectionState::empty();
    sel.toggle("tab-b1", &snap1);
    assert_eq!(sel.selected_ids(), vec!["tab-b1".to_owned()]);

    // Switch to a SECOND accepted task on the same tab with ZERO new keystrokes (input_seq unchanged = 10)!
    let tb2 = binding("tab-b1", AgentKind::Claude, 100, Some("conv-b1"), 2, 10);
    assign_submit_accept(
        &service,
        console_id,
        ws,
        "task-b1-2",
        "asgn-b1-2",
        "deliv-b1-2",
        &tb2,
        code_rev(repo.path(), "feat/bind", &sha),
    );
    tab.active_task_generation = 2;
    let snap2 = evaluate_candidates(&service, &verifier, std::slice::from_ref(&tab));
    assert_eq!(snap2.eligible.len(), 1);
    let recomputed = sel.recompute_on_return(&snap2);
    assert!(
        recomputed.kept.is_empty() && recomputed.dropped.len() == 1,
        "old selection MUST be dropped when switched to another accepted task with zero keystrokes"
    );
    assert!(recomputed.dropped[0]
        .1
        .contains(&RetentionReason::SelectionStale));

    // Even if caller bypasses recompute_on_return and passes old selection into execute_close_plan:
    let mut stale_sel = SelectionState::empty();
    stale_sel.toggle("tab-b1", &snap1);
    let owner = FakeTerminalOwner::new(std::slice::from_ref(&tab).to_vec(), Vec::new());
    let exec = execute_close_plan(
        &service,
        &verifier,
        std::slice::from_ref(&tab),
        &stale_sel,
        &owner,
    );
    assert!(
        exec.closed.is_empty(),
        "stale selection token MUST NOT close tab"
    );
    assert!(exec.skipped[0].1.contains(&RetentionReason::SelectionStale));
}

#[test]
fn gap1_untrusted_work_root_and_phase_b_context_mismatch_block_close() {
    let ws = "ws-root";
    let console_id = "tab-console";
    let trusted_repo = TempDir::new("trusted-repo");
    let spoofed_repo = TempDir::new("spoofed-repo");
    let (_, trusted_sha) = init_repo_with_feature_branch(trusted_repo.path(), "feat/root");
    let (_, spoofed_sha) = init_repo_with_feature_branch(spoofed_repo.path(), "feat/root");

    let tb = binding("tab-r1", AgentKind::Codex, 101, Some("conv-r1"), 1, 5);
    let service = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![live_tab(
            ws,
            console_id,
            &tb,
            trusted_repo.path(),
            "feat/root",
        )]),
    );
    let mut console = console_caller(ws, console_id);
    console.work_root = Some(trusted_repo.path().to_path_buf());
    service
        .assign_task(
            &console,
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(trusted_repo.path())),
            AssignRequest {
                idempotency_key: "asgn-r1".to_owned(),
                task_id: "task-r1".to_owned(),
                assignment_id: "asgn-r1".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
                work_kind: WorkKind::CodeChange,
                summary: "trusted root check".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1,
            },
        )
        .expect("assign");

    // Worker tries submitting a commit from a DIFFERENT repo outside server work_root.
    let worker = worker_caller(ws, tb.clone(), Some(trusted_repo.path()));
    let spoof_err = service
        .submit_report(
            &worker,
            SubmitReportRequest {
                idempotency_key: "sub-spoof-root".to_owned(),
                task_id: "task-r1".to_owned(),
                assignment_id: "asgn-r1".to_owned(),
                delivery_id: "deliv-spoof-root".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: code_rev(spoofed_repo.path(), "feat/root", &spoofed_sha),
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "spoofed repo".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2,
            },
        )
        .unwrap_err();
    assert_eq!(spoof_err, ReceiptError::UntrustedWorkRoot);

    // Valid submit from trusted root, then Phase B mutates console/workspace/work_root.
    let rev = code_rev(trusted_repo.path(), "feat/root", &trusted_sha);
    let rev_key = rev.key();
    service
        .submit_report(
            &worker,
            SubmitReportRequest {
                idempotency_key: "sub-ok-root".to_owned(),
                task_id: "task-r1".to_owned(),
                assignment_id: "asgn-r1".to_owned(),
                delivery_id: "deliv-ok-root".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: rev,
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "ok repo".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 3,
            },
        )
        .expect("submit ok");
    service
        .review_delivery(
            &console,
            ReviewRequest {
                idempotency_key: "rev-ok-root".to_owned(),
                decision_id: "dec-ok-root".to_owned(),
                task_id: "task-r1".to_owned(),
                assignment_id: "asgn-r1".to_owned(),
                delivery_id: "deliv-ok-root".to_owned(),
                reviewed_revision_key: rev_key,
                verdict: ReviewVerdict::Accept,
                reason_code: "verified_delivery".to_owned(),
                note: "ok".to_owned(),
                current_workspace_console_tab_id: Some(console_id.to_owned()),
                claimed_caller_tab_id: None,
                now_ms: 4,
            },
        )
        .expect("accept");

    let verifier = MapPrVerifier::new(vec![(
        "feat/root",
        PrLookupOutcome::Merged {
            pr_number: 502,
            head_oid: trusted_sha,
        },
    )]);
    let tab = live_tab(ws, console_id, &tb, trusted_repo.path(), "feat/root");
    let snap = evaluate_candidates(&service, &verifier, std::slice::from_ref(&tab));
    assert_eq!(snap.eligible.len(), 1);
    let mut sel = SelectionState::empty();
    sel.toggle("tab-r1", &snap);

    for mutate in [
        Box::new(|t: &mut LiveTabSnapshot| {
            t.workspace_console_tab_id = Some("tab-other-console".to_owned())
        }) as Box<dyn Fn(&mut LiveTabSnapshot)>,
        Box::new(|t: &mut LiveTabSnapshot| t.work_root = spoofed_repo.path().to_path_buf()),
        Box::new(|t: &mut LiveTabSnapshot| t.workspace_key = "ws-other".to_owned()),
        Box::new(|t: &mut LiveTabSnapshot| t.profile_id = "other-profile".to_owned()),
        Box::new(|t: &mut LiveTabSnapshot| t.active_task_generation = 99),
    ] {
        let owner = FakeTerminalOwner::new(std::slice::from_ref(&tab).to_vec(), Vec::new());
        owner.mutate_tab("tab-r1", mutate);
        let rep = execute_close_plan(
            &service,
            &verifier,
            std::slice::from_ref(&tab),
            &sel,
            &owner,
        );
        assert!(rep.closed.is_empty(), "Phase B must reject mutated binding");
        assert!(owner.closed_tabs().is_empty());
    }
}

#[test]
fn gap2_auth_before_idempotency_profile_partition_duplicate_ids_and_atomic_concurrency() {
    use std::sync::{Arc, Barrier};

    let ws = "ws-p";
    let console_a = "tab-console-a";
    let console_b = "tab-console-b";
    let repo = TempDir::new("conc-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/conc");
    let tb = binding("tab-p1", AgentKind::Claude, 110, Some("conv-p1"), 1, 3);
    struct ProfileScopedLiveResolver(Vec<LiveTargetState>);
    impl LiveTargetGuard for &ProfileScopedLiveResolver {
        fn lookup_live_target(
            &self,
            profile_id: &str,
            workspace_key: &str,
            tab_id: &str,
        ) -> Option<LiveTargetState> {
            self.0
                .iter()
                .find(|t| {
                    t.profile_id == profile_id
                        && t.workspace_key == workspace_key
                        && t.tab_id == tab_id
                })
                .cloned()
        }
    }
    impl LiveTargetResolver for ProfileScopedLiveResolver {
        fn lookup_live_target(
            &self,
            profile_id: &str,
            workspace_key: &str,
            tab_id: &str,
        ) -> Option<LiveTargetState> {
            LiveTargetGuard::lookup_live_target(&self, profile_id, workspace_key, tab_id)
        }

        fn lock_live_target(&self) -> Result<Box<dyn LiveTargetGuard + '_>, ReceiptError> {
            Ok(Box::new(self))
        }
    }
    let resolver = Arc::new(ProfileScopedLiveResolver(vec![
        LiveTargetState {
            profile_id: "default".to_owned(),
            workspace_key: ws.to_owned(),
            tab_id: tb.tab_id.clone(),
            work_root: repo.path().to_path_buf(),
            daemon_reachable: true,
            workspace_console_tab_id: Some(console_a.to_owned()),
            tab_reopen_epoch: tb.tab_reopen_epoch,
            active_task_generation: tb.task_generation,
            input_seq: tb.input_seq,
            live_instance: Some(tb.instance.clone()),
        },
        LiveTargetState {
            profile_id: "work".to_owned(),
            workspace_key: ws.to_owned(),
            tab_id: tb.tab_id.clone(),
            work_root: repo.path().to_path_buf(),
            daemon_reachable: true,
            workspace_console_tab_id: Some(console_b.to_owned()),
            tab_reopen_epoch: tb.tab_reopen_epoch,
            active_task_generation: tb.task_generation,
            input_seq: tb.input_seq,
            live_instance: Some(tb.instance.clone()),
        },
    ]));
    let service = Arc::new(TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        resolver,
    ));
    let target = worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path()));

    let req = AssignRequest {
        idempotency_key: "shared-idem-key".to_owned(),
        task_id: "same-task-id".to_owned(),
        assignment_id: "same-asgn-id".to_owned(),
        worker_tab_id: tb.tab_id.clone(),
        work_kind: WorkKind::CodeChange,
        summary: "profile default".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 10,
    };

    service
        .assign_task(&console_caller(ws, console_a), &target, req.clone())
        .expect("assign default");

    // Unauthorized worker replaying console's idempotency_key MUST be rejected BEFORE lookup!
    let err = service
        .assign_task(
            &worker_caller(ws, tb.clone(), Some(repo.path())),
            &target,
            req.clone(),
        )
        .unwrap_err();
    assert_eq!(err, ReceiptError::UnauthorizedReviewer);

    // Same profile reusing task_id under a NEW idempotency key MUST fail with DuplicateId.
    let mut dup_req = req.clone();
    dup_req.idempotency_key = "different-key".to_owned();
    dup_req.summary = "overwrite attempt".to_owned();
    assert_eq!(
        service
            .assign_task(&console_caller(ws, console_a), &target, dup_req)
            .unwrap_err(),
        ReceiptError::DuplicateId
    );
    assert_eq!(
        service.get_task("default", "same-task-id").unwrap().summary,
        "profile default"
    );

    // Different profile using the EXACT same task_id/assignment_id stays isolated!
    let mut other_profile = console_caller(ws, console_b);
    other_profile.profile_id = "work".to_owned();
    let mut other_target = target.clone();
    other_target.profile_id = "work".to_owned();
    let mut work_req = req.clone();
    work_req.summary = "profile work".to_owned();
    service
        .assign_task(&other_profile, &other_target, work_req)
        .expect("assign work profile");
    assert_eq!(
        service.get_task("default", "same-task-id").unwrap().summary,
        "profile default"
    );
    assert_eq!(
        service.get_task("work", "same-task-id").unwrap().summary,
        "profile work"
    );

    // Concurrent conflicting reviews (Accept vs Return): exactly ONE wins inside atomic tx.
    let rev = code_rev(repo.path(), "feat/conc", &sha);
    let rev_key = rev.key();
    service
        .submit_report(
            &worker_caller(ws, tb.clone(), Some(repo.path())),
            SubmitReportRequest {
                idempotency_key: "sub-conc".to_owned(),
                task_id: "same-task-id".to_owned(),
                assignment_id: "same-asgn-id".to_owned(),
                delivery_id: "deliv-conc".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: rev,
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "conc delivery".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 20,
            },
        )
        .expect("submit conc");

    let barrier = Arc::new(Barrier::new(2));
    let mut results = Vec::new();
    std::thread::scope(|s| {
        let s1 = Arc::clone(&service);
        let b1 = Arc::clone(&barrier);
        let k1 = rev_key.clone();
        let h1 = s.spawn(move || {
            b1.wait();
            s1.review_delivery(
                &console_caller(ws, console_a),
                ReviewRequest {
                    idempotency_key: "rev-accept".to_owned(),
                    decision_id: "dec-accept".to_owned(),
                    task_id: "same-task-id".to_owned(),
                    assignment_id: "same-asgn-id".to_owned(),
                    delivery_id: "deliv-conc".to_owned(),
                    reviewed_revision_key: k1,
                    verdict: ReviewVerdict::Accept,
                    reason_code: "ok".to_owned(),
                    note: "accept".to_owned(),
                    current_workspace_console_tab_id: Some(console_a.to_owned()),
                    claimed_caller_tab_id: None,
                    now_ms: 30,
                },
            )
        });

        let s2 = Arc::clone(&service);
        let b2 = Arc::clone(&barrier);
        let k2 = rev_key.clone();
        let h2 = s.spawn(move || {
            b2.wait();
            s2.review_delivery(
                &console_caller(ws, console_a),
                ReviewRequest {
                    idempotency_key: "rev-return".to_owned(),
                    decision_id: "dec-return".to_owned(),
                    task_id: "same-task-id".to_owned(),
                    assignment_id: "same-asgn-id".to_owned(),
                    delivery_id: "deliv-conc".to_owned(),
                    reviewed_revision_key: k2,
                    verdict: ReviewVerdict::Return,
                    reason_code: "fix".to_owned(),
                    note: "return".to_owned(),
                    current_workspace_console_tab_id: Some(console_a.to_owned()),
                    claimed_caller_tab_id: None,
                    now_ms: 30,
                },
            )
        });
        results.push(h1.join().unwrap());
        results.push(h2.join().unwrap());
    });
    let oks = results.iter().filter(|r| r.is_ok()).count();
    let errs = results.iter().filter(|r| r.is_err()).count();
    assert_eq!(
        (oks, errs),
        (1, 1),
        "exactly one conflicting review may win"
    );
}

#[test]
fn gap2_inconsistent_snapshot_retains_entire_batch() {
    let ws = "ws-cons";
    let console_id = "tab-console";
    let repo1 = TempDir::new("cons-repo1");
    let repo2 = TempDir::new("cons-repo2");
    let (_, sha1) = init_repo_with_feature_branch(repo1.path(), "feat/c1");
    let (_, sha2) = init_repo_with_feature_branch(repo2.path(), "feat/c2");
    let tb1 = binding("tab-c1", AgentKind::Claude, 120, Some("conv-c1"), 1, 1);
    let tb2 = binding("tab-c2", AgentKind::Agy, 121, Some("conv-c2"), 1, 1);
    let service = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![
            live_tab(ws, console_id, &tb1, repo1.path(), "feat/c1"),
            live_tab(ws, console_id, &tb2, repo2.path(), "feat/c2"),
        ]),
    );
    assign_submit_accept(
        &service,
        console_id,
        ws,
        "task-c1",
        "asgn-c1",
        "deliv-c1",
        &tb1,
        code_rev(repo1.path(), "feat/c1", &sha1),
    );
    assign_submit_accept(
        &service,
        console_id,
        ws,
        "task-c2",
        "asgn-c2",
        "deliv-c2",
        &tb2,
        code_rev(repo2.path(), "feat/c2", &sha2),
    );

    // Corrupt snapshot consistency: mark task-c1's latest decision as Return while state says Accepted.
    service.store().mutate_snapshot_for_test(|snap| {
        if let Some(dec) = snap
            .decisions
            .values_mut()
            .flat_map(|m| m.values_mut())
            .find(|d| d.task_id == "task-c1")
        {
            dec.verdict = ReviewVerdict::Return;
        }
    });

    let verifier = MapPrVerifier::new(vec![
        (
            "feat/c1",
            PrLookupOutcome::Merged {
                pr_number: 601,
                head_oid: sha1,
            },
        ),
        (
            "feat/c2",
            PrLookupOutcome::Merged {
                pr_number: 602,
                head_oid: sha2,
            },
        ),
    ]);
    let tabs = vec![
        live_tab(ws, console_id, &tb1, repo1.path(), "feat/c1"),
        live_tab(ws, console_id, &tb2, repo2.path(), "feat/c2"),
    ];
    let snap = evaluate_candidates(&service, &verifier, &tabs);
    assert_eq!(snap.store_error, Some(ReceiptError::StoreCorrupt));
    assert!(
        snap.eligible.is_empty(),
        "entire batch must be retained on inconsistent store"
    );
    assert_eq!(snap.retained.len(), 2);
}

#[test]
fn gap3_multi_task_independent_deliveries_and_strict_state_transitions() {
    let ws = "ws-multi";
    let console_id = "tab-console";
    let repo = TempDir::new("multi-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/multi");
    let console = console_caller(ws, console_id);
    let tb1 = binding("tab-m", AgentKind::Claude, 130, Some("conv-m"), 1, 7);
    let tb2 = binding("tab-m", AgentKind::Claude, 130, Some("conv-m"), 2, 7);
    let service = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![live_tab(
            ws,
            console_id,
            &tb1,
            repo.path(),
            "feat/multi",
        )]),
    );
    let rev = code_rev(repo.path(), "feat/multi", &sha);
    let rev_key = rev.key();

    // Assign TWO tasks on the same tab.
    for (tid, aid, tb) in [("t-m1", "a-m1", &tb1), ("t-m2", "a-m2", &tb2)] {
        service
            .assign_task(
                &console,
                &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
                AssignRequest {
                    idempotency_key: format!("assign-{tid}"),
                    task_id: tid.to_owned(),
                    assignment_id: aid.to_owned(),
                    worker_tab_id: tb.tab_id.clone(),
                    work_kind: WorkKind::CodeChange,
                    summary: format!("work {tid}"),
                    claimed_caller_tab_id: None,
                    now_ms: 1,
                },
            )
            .expect("assign");
    }

    // Strict transition: Assigned -> review MUST fail with InvalidStateTransition.
    assert_eq!(
        service
            .review_delivery(
                &console,
                ReviewRequest {
                    idempotency_key: "bad-early-rev".to_owned(),
                    decision_id: "dec-early".to_owned(),
                    task_id: "t-m1".to_owned(),
                    assignment_id: "a-m1".to_owned(),
                    delivery_id: "missing-d".to_owned(),
                    reviewed_revision_key: rev_key.clone(),
                    verdict: ReviewVerdict::Accept,
                    reason_code: "ok".to_owned(),
                    note: "no".to_owned(),
                    current_workspace_console_tab_id: Some(console_id.to_owned()),
                    claimed_caller_tab_id: None,
                    now_ms: 2,
                },
            )
            .unwrap_err(),
        ReceiptError::InvalidStateTransition
    );

    // BOTH tasks on the same tab can independently submit deliveries!
    for (tid, aid, did, tb) in [
        ("t-m1", "a-m1", "d-m1", &tb1),
        ("t-m2", "a-m2", "d-m2", &tb2),
    ] {
        service
            .submit_report(
                &worker_caller(ws, tb.clone(), Some(repo.path())),
                SubmitReportRequest {
                    idempotency_key: format!("sub-{did}"),
                    task_id: tid.to_owned(),
                    assignment_id: aid.to_owned(),
                    delivery_id: did.to_owned(),
                    report_kind: ReportKind::Delivery,
                    checked_revision: rev.clone(),
                    pr_hint: None,
                    checks: vec![],
                    evidence_refs: vec![],
                    unverified_parts: vec![],
                    summary: format!("delivery {did}"),
                    claimed_caller_tab_id: None,
                    now_ms: 3,
                },
            )
            .expect("independent multi-task submit must succeed");
    }

    // Accept t-m1 while t-m2 is still Submitted -> tab MUST stay retained!
    service
        .review_delivery(
            &console,
            ReviewRequest {
                idempotency_key: "rev-m1".to_owned(),
                decision_id: "dec-m1".to_owned(),
                task_id: "t-m1".to_owned(),
                assignment_id: "a-m1".to_owned(),
                delivery_id: "d-m1".to_owned(),
                reviewed_revision_key: rev_key.clone(),
                verdict: ReviewVerdict::Accept,
                reason_code: "ok".to_owned(),
                note: "ok".to_owned(),
                current_workspace_console_tab_id: Some(console_id.to_owned()),
                claimed_caller_tab_id: None,
                now_ms: 4,
            },
        )
        .expect("accept t-m1");

    // Strict transition: Accepted -> submit MUST fail.
    assert_eq!(
        service
            .submit_report(
                &worker_caller(ws, tb1.clone(), Some(repo.path())),
                SubmitReportRequest {
                    idempotency_key: "sub-after-acc".to_owned(),
                    task_id: "t-m1".to_owned(),
                    assignment_id: "a-m1".to_owned(),
                    delivery_id: "d-m1-extra".to_owned(),
                    report_kind: ReportKind::Delivery,
                    checked_revision: rev.clone(),
                    pr_hint: None,
                    checks: vec![],
                    evidence_refs: vec![],
                    unverified_parts: vec![],
                    summary: "extra".to_owned(),
                    claimed_caller_tab_id: None,
                    now_ms: 5,
                },
            )
            .unwrap_err(),
        ReceiptError::InvalidStateTransition
    );

    let verifier = MapPrVerifier::new(vec![(
        "feat/multi",
        PrLookupOutcome::Merged {
            pr_number: 700,
            head_oid: sha,
        },
    )]);
    let tab = live_tab(ws, console_id, &tb2, repo.path(), "feat/multi");
    let snap_partial = evaluate_candidates(&service, &verifier, std::slice::from_ref(&tab));
    assert!(snap_partial.eligible.is_empty());
    assert!(snap_partial.retained[0]
        .reasons
        .contains(&RetentionReason::MultiTaskOpen));

    // Accept t-m2 as well -> now ALL tasks accepted, tab becomes eligible!
    service
        .review_delivery(
            &console,
            ReviewRequest {
                idempotency_key: "rev-m2".to_owned(),
                decision_id: "dec-m2".to_owned(),
                task_id: "t-m2".to_owned(),
                assignment_id: "a-m2".to_owned(),
                delivery_id: "d-m2".to_owned(),
                reviewed_revision_key: rev_key,
                verdict: ReviewVerdict::Accept,
                reason_code: "ok".to_owned(),
                note: "ok".to_owned(),
                current_workspace_console_tab_id: Some(console_id.to_owned()),
                claimed_caller_tab_id: None,
                now_ms: 6,
            },
        )
        .expect("accept t-m2");

    let snap_all = evaluate_candidates(&service, &verifier, std::slice::from_ref(&tab));
    assert_eq!(snap_all.eligible.len(), 1);
}

#[test]
fn gap4_untracked_all_broken_git_never_clean_pr_pagination_fork_and_timeout() {
    let dir = TempDir::new("gap4");
    let repo = dir.path().join("repo");
    let (_, sha) = init_repo_with_feature_branch(&repo, "feat/g4");
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example-org/demo-repo.git",
        ],
    );

    // 1. Nested untracked file inside an untracked directory MUST be detected (--untracked-files=all).
    fs::create_dir_all(repo.join("untracked_dir/deep")).expect("mkdir");
    fs::write(repo.join("untracked_dir/deep/wip.txt"), "wip\n").expect("write wip");
    let ok_verifier = MapPrVerifier::new(vec![(
        "feat/g4",
        PrLookupOutcome::Merged {
            pr_number: 800,
            head_oid: sha.clone(),
        },
    )]);
    assert!(
        verify_code_delivery(&repo, "feat/g4", &sha, None, &ok_verifier)
            .contains(&RetentionReason::DirtyWorktree)
    );
    fs::remove_dir_all(repo.join("untracked_dir")).expect("clean untracked_dir");

    // 2. Non-code artifact inside a broken git directory MUST fail closed (WorktreeCheckFailed).
    let broken_ws = dir.path().join("broken-ws");
    fs::create_dir_all(&broken_ws).expect("broken ws");
    let artifact_bytes = b"saved doc artifact\n";
    let artifact_sha = sha256_hex(artifact_bytes);
    fs::write(broken_ws.join("doc.md"), artifact_bytes).expect("write doc");
    fs::write(
        broken_ws.join(".git"),
        "gitdir: /nonexistent/broken/gitdir\n",
    )
    .expect("broken .git");
    assert!(
        verify_non_code_artifact(&broken_ws, Path::new("doc.md"), &artifact_sha)
            .contains(&RetentionReason::WorktreeCheckFailed)
    );

    // 3. Fork PR MUST be ignored / rejected even when branch matches.
    let gh_fork = write_stub_script(
        dir.path(),
        "gh-fork",
        &format!(
            r#"echo '[{{"number":801,"state":"closed","draft":false,"merged_at":"2026-12-29T10:00:00Z","head":{{"ref":"feat/g4","sha":"{sha}","repo":{{"full_name":"fork-user/demo-repo"}}}},"base":{{"repo":{{"full_name":"example-org/demo-repo"}}}}}}]'"#
        ),
    );
    let fork_verifier = CliPrVerifier {
        gh_path: gh_fork,
        glab_path: dir.path().join("no-glab"),
        search_path: vec![dir.path().to_path_buf()],
        page_size: 2,
        max_pages: 3,
        timeout: std::time::Duration::from_secs(2),
    };
    assert_eq!(
        fork_verifier.check_branch(
            &repo,
            "feat/g4",
            Some(&PrHint {
                provider: PrProvider::GitHub,
                number: 801,
            }),
        ),
        PrLookupOutcome::NotFound
    );

    // 4. Multi-page pagination: page 1 has unrelated closed PRs, page 2 has matching merged PR.
    let gh_paged = write_stub_script(
        dir.path(),
        "gh-paged",
        &format!(
            r#"case "$*" in
  *page=2*)
    echo '[{{"number":802,"state":"closed","draft":false,"merged_at":"2026-12-29T10:00:00Z","head":{{"ref":"feat/g4","sha":"{sha}","repo":{{"full_name":"example-org/demo-repo"}}}},"base":{{"repo":{{"full_name":"example-org/demo-repo"}}}}}}]'
    ;;
  *)
    echo '[{{"number":1,"state":"closed","draft":false,"merged_at":null,"head":{{"ref":"other-a","sha":"{sha}","repo":{{"full_name":"example-org/demo-repo"}}}},"base":{{"repo":{{"full_name":"example-org/demo-repo"}}}}}},{{"number":2,"state":"closed","draft":false,"merged_at":null,"head":{{"ref":"other-b","sha":"{sha}","repo":{{"full_name":"example-org/demo-repo"}}}},"base":{{"repo":{{"full_name":"example-org/demo-repo"}}}}}}]'
    ;;
esac"#
        ),
    );
    let paged_verifier = CliPrVerifier {
        gh_path: gh_paged,
        glab_path: dir.path().join("no-glab"),
        search_path: vec![dir.path().to_path_buf()],
        page_size: 2,
        max_pages: 3,
        timeout: std::time::Duration::from_secs(2),
    };
    assert_eq!(
        paged_verifier.check_branch(
            &repo,
            "feat/g4",
            Some(&PrHint {
                provider: PrProvider::GitHub,
                number: 802,
            }),
        ),
        PrLookupOutcome::Merged {
            pr_number: 802,
            head_oid: sha.clone(),
        }
    );

    // 5. Real timeout: hanging stub gh MUST abort and return PrFailure::Timeout quickly.
    let gh_hang = write_stub_script(dir.path(), "gh-hang", "exec /bin/sleep 5");
    let hang_verifier = CliPrVerifier {
        gh_path: gh_hang,
        glab_path: dir.path().join("no-glab"),
        search_path: vec![dir.path().to_path_buf()],
        page_size: 2,
        max_pages: 2,
        timeout: std::time::Duration::from_millis(150),
    };
    let start = std::time::Instant::now();
    assert_eq!(
        hang_verifier.check_branch(
            &repo,
            "feat/g4",
            Some(&PrHint {
                provider: PrProvider::GitHub,
                number: 999,
            }),
        ),
        PrLookupOutcome::Failed(PrFailure::Timeout)
    );
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "timeout took too long: {:?}",
        start.elapsed()
    );
}

#[test]
fn recheck1_empty_work_root_rejected_and_worker_target_used_not_console() {
    let ws = "ws-recheck1";
    let console_id = "tab-console";
    let console_dir = TempDir::new("console-dir");
    let worker_repo = TempDir::new("worker-repo");
    let (_, console_sha) = init_repo_with_feature_branch(console_dir.path(), "feat/rc1");
    let (_, worker_sha) = init_repo_with_feature_branch(worker_repo.path(), "feat/rc1");

    // Empty / unknown work roots MUST NEVER compare equal.
    assert!(!work_roots_match(Path::new(""), Path::new("")));
    assert!(!work_roots_match(Path::new(""), worker_repo.path()));
    assert!(!work_roots_match(worker_repo.path(), Path::new("")));

    let tb = binding("tab-rc1", AgentKind::Claude, 201, Some("conv-rc1"), 1, 5);
    let service = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![live_tab(
            ws,
            console_id,
            &tb,
            worker_repo.path(),
            "feat/rc1",
        )]),
    );
    let mut console = console_caller(ws, console_id);
    console.work_root = Some(console_dir.path().to_path_buf());

    // assign_task with None or empty target_worker.work_root MUST fail even if console has a root.
    let assign_req = |key: &str| AssignRequest {
        idempotency_key: key.to_owned(),
        task_id: "task-rc1".to_owned(),
        assignment_id: "asgn-rc1".to_owned(),
        worker_tab_id: tb.tab_id.clone(),
        work_kind: WorkKind::CodeChange,
        summary: "worker root check".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 1,
    };
    assert_eq!(
        service
            .assign_task(
                &console,
                &worker_target(ws, &tb.tab_id, Some(tb.clone()), None),
                assign_req("asgn-none"),
            )
            .unwrap_err(),
        ReceiptError::UntrustedWorkRoot
    );
    assert_eq!(
        service
            .assign_task(
                &console,
                &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(Path::new(""))),
                assign_req("asgn-empty"),
            )
            .unwrap_err(),
        ReceiptError::UntrustedWorkRoot
    );

    // Assigning with console_dir on console caller and worker_repo on target_worker stores worker_repo.
    let assigned = service
        .assign_task(
            &console,
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(worker_repo.path())),
            assign_req("asgn-ok"),
        )
        .expect("assign with valid target worker root");
    assert_eq!(
        fs::canonicalize(&assigned.server_work_root).unwrap(),
        fs::canonicalize(worker_repo.path()).unwrap()
    );

    // Submitting from console_dir MUST fail with UntrustedWorkRoot.
    assert_eq!(
        service
            .submit_report(
                &worker_caller(ws, tb.clone(), Some(worker_repo.path())),
                SubmitReportRequest {
                    idempotency_key: "sub-console-dir".to_owned(),
                    task_id: "task-rc1".to_owned(),
                    assignment_id: "asgn-rc1".to_owned(),
                    delivery_id: "deliv-console-dir".to_owned(),
                    report_kind: ReportKind::Delivery,
                    checked_revision: code_rev(console_dir.path(), "feat/rc1", &console_sha),
                    pr_hint: None,
                    checks: vec![],
                    evidence_refs: vec![],
                    unverified_parts: vec![],
                    summary: "wrong repo".to_owned(),
                    claimed_caller_tab_id: None,
                    now_ms: 2,
                },
            )
            .unwrap_err(),
        ReceiptError::UntrustedWorkRoot
    );

    // Submitting with worker.work_root = None or empty MUST fail with UntrustedWorkRoot.
    for (idx, bad_root) in [None, Some(Path::new(""))].into_iter().enumerate() {
        assert_eq!(
            service
                .submit_report(
                    &worker_caller(ws, tb.clone(), bad_root),
                    SubmitReportRequest {
                        idempotency_key: format!("sub-bad-root-{idx}"),
                        task_id: "task-rc1".to_owned(),
                        assignment_id: "asgn-rc1".to_owned(),
                        delivery_id: format!("deliv-bad-root-{idx}"),
                        report_kind: ReportKind::Delivery,
                        checked_revision: code_rev(worker_repo.path(), "feat/rc1", &worker_sha),
                        pr_hint: None,
                        checks: vec![],
                        evidence_refs: vec![],
                        unverified_parts: vec![],
                        summary: "missing caller root".to_owned(),
                        claimed_caller_tab_id: None,
                        now_ms: 3,
                    },
                )
                .unwrap_err(),
            ReceiptError::UntrustedWorkRoot
        );
    }

    // Valid submit from worker_repo + Accept.
    let rev = code_rev(worker_repo.path(), "feat/rc1", &worker_sha);
    let rev_key = rev.key();
    service
        .submit_report(
            &worker_caller(ws, tb.clone(), Some(worker_repo.path())),
            SubmitReportRequest {
                idempotency_key: "sub-ok".to_owned(),
                task_id: "task-rc1".to_owned(),
                assignment_id: "asgn-rc1".to_owned(),
                delivery_id: "deliv-ok".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: rev,
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "valid worker delivery".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 4,
            },
        )
        .expect("submit ok");
    service
        .review_delivery(
            &console,
            ReviewRequest {
                idempotency_key: "rev-ok".to_owned(),
                decision_id: "dec-ok".to_owned(),
                task_id: "task-rc1".to_owned(),
                assignment_id: "asgn-rc1".to_owned(),
                delivery_id: "deliv-ok".to_owned(),
                reviewed_revision_key: rev_key,
                verdict: ReviewVerdict::Accept,
                reason_code: "ok".to_owned(),
                note: "accepted".to_owned(),
                current_workspace_console_tab_id: Some(console_id.to_owned()),
                claimed_caller_tab_id: None,
                now_ms: 5,
            },
        )
        .expect("accept");

    let verifier = MapPrVerifier::new(vec![(
        "feat/rc1",
        PrLookupOutcome::Merged {
            pr_number: 901,
            head_oid: worker_sha,
        },
    )]);

    // Phase A with empty tab.work_root MUST retain with UntrustedWorkRoot.
    let mut empty_tab = live_tab(ws, console_id, &tb, Path::new(""), "feat/rc1");
    empty_tab.work_root = PathBuf::new();
    let empty_snap = evaluate_candidates(&service, &verifier, &[empty_tab]);
    assert!(empty_snap.eligible.is_empty());
    assert!(empty_snap.retained[0]
        .reasons
        .contains(&RetentionReason::UntrustedWorkRoot));

    // Phase B with live_tab.work_root mutated to empty MUST skip with UntrustedWorkRoot.
    let valid_tab = live_tab(ws, console_id, &tb, worker_repo.path(), "feat/rc1");
    let valid_snap = evaluate_candidates(&service, &verifier, std::slice::from_ref(&valid_tab));
    assert_eq!(valid_snap.eligible.len(), 1);
    let mut sel = SelectionState::empty();
    sel.toggle("tab-rc1", &valid_snap);
    let owner = FakeTerminalOwner::new(std::slice::from_ref(&valid_tab).to_vec(), Vec::new());
    owner.mutate_tab("tab-rc1", |t| t.work_root = PathBuf::new());
    let rep = execute_close_plan(
        &service,
        &verifier,
        std::slice::from_ref(&valid_tab),
        &sel,
        &owner,
    );
    assert!(rep.closed.is_empty());
    assert!(rep.skipped[0]
        .1
        .contains(&RetentionReason::UntrustedWorkRoot));
}

#[test]
fn recheck2_list_phase_checks_workspace_and_generation_and_single_snapshot_stops_batch() {
    use std::sync::Arc;

    struct CountingFaultStore {
        inner: MemoryStore,
        snapshot_calls: AtomicUsize,
        per_item_calls: AtomicUsize,
        fail_snapshot: Mutex<Option<ReceiptError>>,
    }

    impl CountingFaultStore {
        fn new() -> Self {
            Self {
                inner: MemoryStore::new(),
                snapshot_calls: AtomicUsize::new(0),
                per_item_calls: AtomicUsize::new(0),
                fail_snapshot: Mutex::new(None),
            }
        }
    }

    impl ReceiptStore for CountingFaultStore {
        fn health_check(&self) -> Result<(), ReceiptError> {
            self.inner.health_check()
        }
        fn validate_consistency(&self) -> Result<(), ReceiptError> {
            self.inner.validate_consistency()
        }
        fn read_consistent_snapshot(&self) -> Result<StoreSnapshot, ReceiptError> {
            self.snapshot_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(err) = self.fail_snapshot.lock().unwrap().clone() {
                return Err(err);
            }
            self.inner.read_consistent_snapshot()
        }
        fn with_serialized_read<T, F>(&self, f: F) -> Result<T, ReceiptError>
        where
            F: FnOnce(&StoreSnapshot) -> Result<T, ReceiptError>,
        {
            self.inner.with_serialized_read(f)
        }
        fn with_write_tx<T, F>(&self, f: F) -> Result<T, ReceiptError>
        where
            F: FnOnce(&mut StoreSnapshot) -> Result<T, ReceiptError>,
        {
            self.inner.with_write_tx(f)
        }
        fn get_task(
            &self,
            profile_id: &str,
            task_id: &str,
        ) -> Result<Option<TaskRecord>, ReceiptError> {
            self.per_item_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.get_task(profile_id, task_id)
        }
        fn get_delivery(
            &self,
            profile_id: &str,
            delivery_id: &str,
        ) -> Result<Option<DeliveryRecord>, ReceiptError> {
            self.per_item_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.get_delivery(profile_id, delivery_id)
        }
        fn get_decision(
            &self,
            profile_id: &str,
            decision_id: &str,
        ) -> Result<Option<DecisionRecord>, ReceiptError> {
            self.per_item_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.get_decision(profile_id, decision_id)
        }
        fn latest_task_for_tab(
            &self,
            profile_id: &str,
            tab_id: &str,
        ) -> Result<Option<TaskRecord>, ReceiptError> {
            self.per_item_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.latest_task_for_tab(profile_id, tab_id)
        }
        fn tasks_for_tab(
            &self,
            profile_id: &str,
            tab_id: &str,
        ) -> Result<Vec<TaskRecord>, ReceiptError> {
            self.per_item_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.tasks_for_tab(profile_id, tab_id)
        }
        fn list_tasks_for_workspace(
            &self,
            profile_id: &str,
            workspace_key: &str,
        ) -> Result<Vec<TaskRecord>, ReceiptError> {
            self.per_item_calls.fetch_add(1, Ordering::SeqCst);
            self.inner
                .list_tasks_for_workspace(profile_id, workspace_key)
        }
    }

    let ws = "ws-rc2";
    let console_id = "tab-console";
    let repo1 = TempDir::new("rc2-repo1");
    let repo2 = TempDir::new("rc2-repo2");
    let (_, sha1) = init_repo_with_feature_branch(repo1.path(), "feat/rc2-a");
    let (_, sha2) = init_repo_with_feature_branch(repo2.path(), "feat/rc2-b");

    let counted = Arc::new(CountingFaultStore::new());
    let console = console_caller(ws, console_id);
    let tb1 = binding(
        "tab-rc2-a",
        AgentKind::Claude,
        210,
        Some("conv-rc2-a"),
        1,
        2,
    );
    let tb2 = binding("tab-rc2-b", AgentKind::Agy, 211, Some("conv-rc2-b"), 1, 2);

    // Seed tasks via a temporary service wrapper over inner MemoryStore.
    let seed = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![
            live_tab(ws, console_id, &tb1, repo1.path(), "feat/rc2-a"),
            live_tab(ws, console_id, &tb2, repo2.path(), "feat/rc2-b"),
        ]),
    );
    assign_submit_accept(
        &seed,
        console_id,
        ws,
        "t-rc2-a",
        "a-rc2-a",
        "d-rc2-a",
        &tb1,
        code_rev(repo1.path(), "feat/rc2-a", &sha1),
    );
    assign_submit_accept(
        &seed,
        console_id,
        ws,
        "t-rc2-b",
        "a-rc2-b",
        "d-rc2-b",
        &tb2,
        code_rev(repo2.path(), "feat/rc2-b", &sha2),
    );
    let json = seed.store().snapshot_json().expect("seed json");
    let loaded = MemoryStore::restore_from_json(&json).expect("restore");
    let counting = CountingFaultStore {
        inner: loaded,
        snapshot_calls: AtomicUsize::new(0),
        per_item_calls: AtomicUsize::new(0),
        fail_snapshot: Mutex::new(None),
    };
    let service = TaskReceiptService::new(counting);
    let verifier = MapPrVerifier::new(vec![
        (
            "feat/rc2-a",
            PrLookupOutcome::Merged {
                pr_number: 910,
                head_oid: sha1,
            },
        ),
        (
            "feat/rc2-b",
            PrLookupOutcome::Merged {
                pr_number: 911,
                head_oid: sha2,
            },
        ),
    ]);
    let tab1 = live_tab(ws, console_id, &tb1, repo1.path(), "feat/rc2-a");
    let tab2 = live_tab(ws, console_id, &tb2, repo2.path(), "feat/rc2-b");

    // 1. Phase A must read ONE consistent snapshot and zero per-item store calls.
    let ok_snap = evaluate_candidates(&service, &verifier, &[tab1.clone(), tab2.clone()]);
    assert_eq!(ok_snap.eligible.len(), 2);
    assert_eq!(service.store().snapshot_calls.load(Ordering::SeqCst), 1);
    assert_eq!(service.store().per_item_calls.load(Ordering::SeqCst), 0);

    // 2. Phase A rejects mismatched workspace_key.
    let mut bad_ws = tab1.clone();
    bad_ws.workspace_key = "ws-other".to_owned();
    let ws_snap = evaluate_candidates(&service, &verifier, &[bad_ws]);
    assert!(ws_snap.eligible.is_empty());
    assert!(ws_snap.retained[0]
        .reasons
        .contains(&RetentionReason::StaleInstance));

    // 3. Phase A rejects mismatched active_task_generation (both 99 and 0).
    let mut bad_gen = tab1.clone();
    bad_gen.active_task_generation = 99;
    let gen_snap = evaluate_candidates(&service, &verifier, &[bad_gen]);
    assert!(gen_snap.eligible.is_empty());
    assert!(gen_snap.retained[0]
        .reasons
        .contains(&RetentionReason::NotLatestAssignment));

    let mut zero_gen = tab1.clone();
    zero_gen.active_task_generation = 0;
    let zero_snap = evaluate_candidates(&service, &verifier, &[zero_gen]);
    assert!(zero_snap.eligible.is_empty());
    assert!(zero_snap.retained[0]
        .reasons
        .contains(&RetentionReason::UnknownIdentity));

    // 4. Any store read error stops the ENTIRE batch with 0 eligible and all retained with StoreError.
    *service.store().fail_snapshot.lock().unwrap() = Some(ReceiptError::StoreUnavailable);
    let err_snap = evaluate_candidates(&service, &verifier, &[tab1, tab2]);
    assert_eq!(err_snap.store_error, Some(ReceiptError::StoreUnavailable));
    assert!(err_snap.eligible.is_empty());
    assert_eq!(err_snap.retained.len(), 2);
    assert!(err_snap
        .retained
        .iter()
        .all(|r| r.reasons == vec![RetentionReason::StoreError]));

    drop(counted);
    drop(console);
}

#[test]
fn recheck3_review_binding_bidirectional_index_and_midflight_store_revision_gate() {
    use std::sync::Arc;

    let ws = "ws-rc3";
    let console_id = "tab-console";
    let console = console_caller(ws, console_id);

    // 1. review_delivery must validate delivery binding & worker_tab_id.
    let repo_b = TempDir::new("rc3-bind");
    let (_, sha_b) = init_repo_with_feature_branch(repo_b.path(), "feat/rc3-bind");
    let tb_b = binding(
        "tab-rc3-b",
        AgentKind::Claude,
        220,
        Some("conv-rc3-b"),
        1,
        3,
    );
    let bind_svc = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![live_tab(
            ws,
            console_id,
            &tb_b,
            repo_b.path(),
            "feat/rc3-bind",
        )]),
    );
    bind_svc
        .assign_task(
            &console,
            &worker_target(ws, &tb_b.tab_id, Some(tb_b.clone()), Some(repo_b.path())),
            AssignRequest {
                idempotency_key: "a-rc3-b".to_owned(),
                task_id: "t-rc3-b".to_owned(),
                assignment_id: "a-rc3-b".to_owned(),
                worker_tab_id: tb_b.tab_id.clone(),
                work_kind: WorkKind::CodeChange,
                summary: "review binding check".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1,
            },
        )
        .expect("assign");
    let rev_b = code_rev(repo_b.path(), "feat/rc3-bind", &sha_b);
    let rev_b_key = rev_b.key();
    bind_svc
        .submit_report(
            &worker_caller(ws, tb_b.clone(), Some(repo_b.path())),
            SubmitReportRequest {
                idempotency_key: "s-rc3-b".to_owned(),
                task_id: "t-rc3-b".to_owned(),
                assignment_id: "a-rc3-b".to_owned(),
                delivery_id: "d-rc3-b".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: rev_b,
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "submitted".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2,
            },
        )
        .expect("submit");
    bind_svc.store().mutate_snapshot_for_test(|snap| {
        if let Some(d) = snap
            .deliveries
            .get_mut("default")
            .and_then(|m| m.get_mut("d-rc3-b"))
        {
            d.binding.instance.conversation_id = Some("conv-tampered".to_owned());
        }
    });
    assert!(matches!(
        bind_svc.review_delivery(
            &console,
            ReviewRequest {
                idempotency_key: "r-rc3-b".to_owned(),
                decision_id: "dec-rc3-b".to_owned(),
                task_id: "t-rc3-b".to_owned(),
                assignment_id: "a-rc3-b".to_owned(),
                delivery_id: "d-rc3-b".to_owned(),
                reviewed_revision_key: rev_b_key,
                verdict: ReviewVerdict::Accept,
                reason_code: "ok".to_owned(),
                note: "should fail".to_owned(),
                current_workspace_console_tab_id: Some(console_id.to_owned()),
                claimed_caller_tab_id: None,
                now_ms: 3,
            },
        ),
        Err(ReceiptError::UnknownIdentity | ReceiptError::StoreCorrupt)
    ));

    // 2. Bidirectional index integrity in validate_consistency().
    let repo_idx = TempDir::new("rc3-idx");
    let (_, sha_idx) = init_repo_with_feature_branch(repo_idx.path(), "feat/rc3-idx");
    let tb_idx = binding(
        "tab-rc3-idx",
        AgentKind::Agy,
        221,
        Some("conv-rc3-idx"),
        1,
        4,
    );
    let base_svc = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![live_tab(
            ws,
            console_id,
            &tb_idx,
            repo_idx.path(),
            "feat/rc3-idx",
        )]),
    );
    assign_submit_accept(
        &base_svc,
        console_id,
        ws,
        "t-idx",
        "a-idx",
        "d-idx",
        &tb_idx,
        code_rev(repo_idx.path(), "feat/rc3-idx", &sha_idx),
    );
    let base_json = base_svc.store().snapshot_json().expect("base json");
    let idx_verifier = MapPrVerifier::new(vec![(
        "feat/rc3-idx",
        PrLookupOutcome::Merged {
            pr_number: 920,
            head_oid: sha_idx,
        },
    )]);
    let idx_tab = live_tab(ws, console_id, &tb_idx, repo_idx.path(), "feat/rc3-idx");

    type SnapshotCorruption = (&'static str, Box<dyn FnOnce(&mut StoreSnapshot)>);
    let corruptions: Vec<SnapshotCorruption> = vec![
        (
            "orphan assignment",
            Box::new(|s| {
                s.assignments
                    .entry("default".to_owned())
                    .or_default()
                    .insert("orphan-asgn".to_owned(), "nonexistent-task".to_owned());
            }),
        ),
        (
            "task missing from tasks_by_tab",
            Box::new(|s| {
                if let Some(e) = s.tasks_by_tab.first_mut() {
                    e.task_ids.clear();
                }
            }),
        ),
        (
            "orphan delivery",
            Box::new(|s| {
                let mut d = s.get_delivery("default", "d-idx").unwrap().clone();
                d.delivery_id = "orphan-deliv".to_owned();
                d.task_id = "missing-task".to_owned();
                s.deliveries
                    .entry("default".to_owned())
                    .or_default()
                    .insert(d.delivery_id.clone(), d);
            }),
        ),
        (
            "orphan decision",
            Box::new(|s| {
                let mut dec = s.get_decision("default", "dec-d-idx").unwrap().clone();
                dec.decision_id = "orphan-dec".to_owned();
                dec.delivery_id = "missing-deliv".to_owned();
                s.decisions
                    .entry("default".to_owned())
                    .or_default()
                    .insert(dec.decision_id.clone(), dec);
            }),
        ),
        (
            "duplicate latest_task_by_tab",
            Box::new(|s| {
                let dup = s.latest_task_by_tab[0].clone();
                s.latest_task_by_tab.push(dup);
            }),
        ),
    ];

    for (label, corrupt) in corruptions {
        let store = MemoryStore::restore_from_json(&base_json).expect("restore");
        store.mutate_snapshot_for_test(corrupt);
        let svc = TaskReceiptService::new(store);
        let res = evaluate_candidates(&svc, &idx_verifier, std::slice::from_ref(&idx_tab));
        assert_eq!(
            res.store_error,
            Some(ReceiptError::StoreCorrupt),
            "corruption case '{label}' must fail with StoreCorrupt"
        );
        assert!(res.eligible.is_empty(), "case '{label}' must retain tab");
    }

    // 3. Mid-flight store revision gate: Case A (new task assigned during Phase A PR lookup).
    let repo_mid = TempDir::new("rc3-mid");
    let (_, sha_mid) = init_repo_with_feature_branch(repo_mid.path(), "feat/rc3-mid");
    let tb_mid = binding(
        "tab-rc3-mid",
        AgentKind::Codex,
        222,
        Some("conv-rc3-mid"),
        1,
        5,
    );
    let mid_tab = live_tab(ws, console_id, &tb_mid, repo_mid.path(), "feat/rc3-mid");
    let mid_svc = Arc::new(TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![mid_tab.clone()]),
    ));
    assign_submit_accept(
        &mid_svc,
        console_id,
        ws,
        "t-mid-1",
        "a-mid-1",
        "d-mid-1",
        &tb_mid,
        code_rev(repo_mid.path(), "feat/rc3-mid", &sha_mid),
    );
    let plain_verifier = MapPrVerifier::new(vec![(
        "feat/rc3-mid",
        PrLookupOutcome::Merged {
            pr_number: 921,
            head_oid: sha_mid.clone(),
        },
    )]);
    let initial = evaluate_candidates(&mid_svc, &plain_verifier, std::slice::from_ref(&mid_tab));
    assert_eq!(initial.eligible.len(), 1);
    let mut sel = SelectionState::empty();
    sel.toggle("tab-rc3-mid", &initial);

    struct HookPrVerifier {
        sha: String,
        hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }
    impl PrVerifier for HookPrVerifier {
        fn check_branch(
            &self,
            _repo_root: &Path,
            _branch: &str,
            _hint: Option<&PrHint>,
        ) -> PrLookupOutcome {
            if let Some(f) = self.hook.lock().unwrap().take() {
                f();
            }
            PrLookupOutcome::Merged {
                pr_number: 921,
                head_oid: self.sha.clone(),
            }
        }
    }

    let svc_hook = Arc::clone(&mid_svc);
    let tb_mid_gen2 = binding(
        "tab-rc3-mid",
        AgentKind::Codex,
        222,
        Some("conv-rc3-mid"),
        2,
        5,
    );
    let mid_root = repo_mid.path().to_path_buf();
    let hook_verifier = HookPrVerifier {
        sha: sha_mid.clone(),
        hook: Mutex::new(Some(Box::new(move || {
            svc_hook
                .assign_task(
                    &console_caller(ws, console_id),
                    &worker_target(ws, "tab-rc3-mid", Some(tb_mid_gen2), Some(&mid_root)),
                    AssignRequest {
                        idempotency_key: "a-mid-2".to_owned(),
                        task_id: "t-mid-2".to_owned(),
                        assignment_id: "a-mid-2".to_owned(),
                        worker_tab_id: "tab-rc3-mid".to_owned(),
                        work_kind: WorkKind::CodeChange,
                        summary: "mid-flight assignment".to_owned(),
                        claimed_caller_tab_id: None,
                        now_ms: 9_999,
                    },
                )
                .expect("mid-flight assign");
        }))),
    };
    let owner_a = FakeTerminalOwner::new(std::slice::from_ref(&mid_tab).to_vec(), Vec::new());
    let rep_a = execute_close_plan(
        &mid_svc,
        &hook_verifier,
        std::slice::from_ref(&mid_tab),
        &sel,
        &owner_a,
    );
    assert!(
        rep_a.closed.is_empty(),
        "mid-flight new task must block close even with unchanged live_tab"
    );
    assert!(owner_a.closed_tabs().is_empty());
    assert!(rep_a.skipped[0]
        .1
        .contains(&RetentionReason::SelectionStale));

    // Case B: store becomes unavailable right before Phase B commit gate.
    let unavail_svc = Arc::new(TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![mid_tab.clone()]),
    ));
    assign_submit_accept(
        &unavail_svc,
        console_id,
        ws,
        "t-mid-b",
        "a-mid-b",
        "d-mid-b",
        &tb_mid,
        code_rev(repo_mid.path(), "feat/rc3-mid", &sha_mid),
    );
    let snap_b = evaluate_candidates(
        &unavail_svc,
        &plain_verifier,
        std::slice::from_ref(&mid_tab),
    );
    assert_eq!(snap_b.eligible.len(), 1);
    let mut sel_b = SelectionState::empty();
    sel_b.toggle("tab-rc3-mid", &snap_b);
    let owner_b = FakeTerminalOwner::new(std::slice::from_ref(&mid_tab).to_vec(), Vec::new());
    let svc_b = Arc::clone(&unavail_svc);
    owner_b.set_before_commit_hook(move |_| {
        svc_b.store().set_unavailable(true);
    });
    let rep_b = execute_close_plan(
        &unavail_svc,
        &plain_verifier,
        std::slice::from_ref(&mid_tab),
        &sel_b,
        &owner_b,
    );
    assert!(
        rep_b.closed.is_empty(),
        "store outage before Phase B must block close"
    );
    assert!(owner_b.closed_tabs().is_empty());
    assert!(rep_b.skipped[0].1.contains(&RetentionReason::StoreError));
}

#[test]
fn recheck4_unknown_default_branch_retained_pagination_cap_and_gitlab_project_id() {
    let dir = TempDir::new("rc4");

    // 1. Missing refs/remotes/origin/HEAD -> unknown default branch MUST retain (WorktreeCheckFailed).
    let no_default_repo = dir.path().join("no-default");
    let (_, sha_nd) = init_repo_with_feature_branch(&no_default_repo, "feat/no-default");
    git(
        &no_default_repo,
        &["symbolic-ref", "-d", "refs/remotes/origin/HEAD"],
    );
    let merged_nd = MapPrVerifier::new(vec![(
        "feat/no-default",
        PrLookupOutcome::Merged {
            pr_number: 940,
            head_oid: sha_nd.clone(),
        },
    )]);
    assert!(
        verify_code_delivery(
            &no_default_repo,
            "feat/no-default",
            &sha_nd,
            None,
            &merged_nd,
        )
        .contains(&RetentionReason::WorktreeCheckFailed),
        "unknown default branch must retain fail-closed"
    );

    // 2. Custom default branch (`trunk`) detected via origin/HEAD.
    let trunk_repo = dir.path().join("trunk-repo");
    fs::create_dir_all(&trunk_repo).expect("trunk repo");
    git(&trunk_repo, &["init", "-b", "trunk"]);
    fs::write(trunk_repo.join("README.md"), "base\n").expect("readme");
    git(&trunk_repo, &["add", "README.md"]);
    git(&trunk_repo, &["commit", "-m", "init"]);
    let trunk_sha = git(&trunk_repo, &["rev-parse", "HEAD"]);
    git(
        &trunk_repo,
        &["update-ref", "refs/remotes/origin/trunk", &trunk_sha],
    );
    git(
        &trunk_repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ],
    );
    let merged_trunk = MapPrVerifier::new(vec![(
        "trunk",
        PrLookupOutcome::Merged {
            pr_number: 941,
            head_oid: trunk_sha.clone(),
        },
    )]);
    assert!(
        verify_code_delivery(&trunk_repo, "trunk", &trunk_sha, None, &merged_trunk)
            .contains(&RetentionReason::DefaultBranch),
        "custom default branch must be retained"
    );

    // 3. Pagination cap: max_pages = 2 stops after 2 calls, page_size clamped to MAX_API_PAGE_SIZE,
    //    and max_pages clamped to MAX_API_PAGES.
    let gh_repo = dir.path().join("gh-repo");
    let (_, gh_sha) = init_repo_with_feature_branch(&gh_repo, "feat/rc4-gh");
    git(
        &gh_repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example-org/demo-repo.git",
        ],
    );
    let counter_2 = dir.path().join("count-2.log");
    let gh_cap_2 = write_stub_script(
        dir.path(),
        "gh-cap-2",
        &format!(
            r#"echo x >> "{}"
echo '[{{"number":1,"state":"closed","draft":false,"merged_at":null,"head":{{"ref":"o1","sha":"{gh_sha}","repo":{{"full_name":"example-org/demo-repo"}}}},"base":{{"repo":{{"full_name":"example-org/demo-repo"}}}}}},{{"number":2,"state":"closed","draft":false,"merged_at":null,"head":{{"ref":"o2","sha":"{gh_sha}","repo":{{"full_name":"example-org/demo-repo"}}}},"base":{{"repo":{{"full_name":"example-org/demo-repo"}}}}}}]'"#,
            counter_2.display()
        ),
    );
    let v_cap_2 = CliPrVerifier {
        gh_path: gh_cap_2,
        glab_path: dir.path().join("no-glab"),
        search_path: vec![dir.path().to_path_buf()],
        page_size: 2,
        max_pages: 2,
        timeout: std::time::Duration::from_secs(2),
    };
    assert_eq!(
        v_cap_2.check_branch(&gh_repo, "feat/rc4-gh", None),
        PrLookupOutcome::Failed(PrFailure::PaginationLimitExceeded)
    );
    assert_eq!(fs::read_to_string(&counter_2).unwrap().lines().count(), 2);

    let per_page_log = dir.path().join("per-page.log");
    let gh_clamp_size = write_stub_script(
        dir.path(),
        "gh-clamp-size",
        &format!(
            r#"echo "$*" >> "{}"
case "$*" in
  *per_page={MAX_API_PAGE_SIZE}*)
    echo '[]'
    ;;
  *)
    echo "unexpected per_page: $*" >&2
    exit 1
    ;;
esac"#,
            per_page_log.display()
        ),
    );
    let v_clamp_size = CliPrVerifier {
        gh_path: gh_clamp_size,
        glab_path: dir.path().join("no-glab"),
        search_path: vec![dir.path().to_path_buf()],
        page_size: 250,
        max_pages: 2,
        timeout: std::time::Duration::from_secs(2),
    };
    assert_eq!(
        v_clamp_size.check_branch(&gh_repo, "feat/rc4-gh", None),
        PrLookupOutcome::NotFound
    );
    assert!(fs::read_to_string(&per_page_log)
        .unwrap()
        .contains(&format!("per_page={MAX_API_PAGE_SIZE}")));

    let counter_max = dir.path().join("count-max.log");
    let full_page_json = (0..MAX_API_PAGE_SIZE)
        .map(|i| {
            format!(
                r#"{{"number":{i},"state":"closed","draft":false,"merged_at":null,"head":{{"ref":"o{i}","sha":"{gh_sha}","repo":{{"full_name":"example-org/demo-repo"}}}},"base":{{"repo":{{"full_name":"example-org/demo-repo"}}}}}}"#
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let gh_clamp_pages = write_stub_script(
        dir.path(),
        "gh-clamp-pages",
        &format!(
            r#"echo x >> "{}"
printf '[%s]\n' '{full_page_json}'"#,
            counter_max.display()
        ),
    );
    let v_clamp_pages = CliPrVerifier {
        gh_path: gh_clamp_pages,
        glab_path: dir.path().join("no-glab"),
        search_path: vec![dir.path().to_path_buf()],
        page_size: 250,
        max_pages: 50,
        timeout: std::time::Duration::from_secs(5),
    };
    assert_eq!(
        v_clamp_pages.check_branch(&gh_repo, "feat/rc4-gh", None),
        PrLookupOutcome::Failed(PrFailure::PaginationLimitExceeded)
    );
    assert_eq!(
        fs::read_to_string(&counter_max).unwrap().lines().count(),
        MAX_API_PAGES
    );

    // 4. GitLab actual project ID verification & pagination cap.
    let gl_repo = dir.path().join("gl-repo");
    let (_, gl_sha) = init_repo_with_feature_branch(&gl_repo, "feat/rc4-gl");
    git(
        &gl_repo,
        &[
            "remote",
            "add",
            "origin",
            "https://gitlab.com/example-group/demo-repo.git",
        ],
    );

    let mk_glab = |name: &str, proj_json: &str, mr_json: &str| {
        write_stub_script(
            dir.path(),
            name,
            &format!(
                r#"case "$*" in
  *merge_requests*)
    echo '{mr_json}'
    ;;
  *projects/example-group%2Fdemo-repo*)
    echo '{proj_json}'
    ;;
  *)
    echo '[]'
    ;;
esac"#
            ),
        )
    };

    // Wrong project IDs (999 == 999 != actual 42) -> NotFound.
    let glab_wrong_id = mk_glab(
        "glab-wrong-id",
        r#"{"id":42,"path_with_namespace":"example-group/demo-repo"}"#,
        &format!(
            r#"[{{"iid":10,"state":"merged","draft":false,"source_branch":"feat/rc4-gl","source_project_id":999,"target_project_id":999,"sha":"{gl_sha}"}}]"#
        ),
    );
    let v_gl_wrong = CliPrVerifier {
        gh_path: dir.path().join("no-gh"),
        glab_path: glab_wrong_id,
        search_path: vec![dir.path().to_path_buf()],
        page_size: 20,
        max_pages: 2,
        timeout: std::time::Duration::from_secs(2),
    };
    assert_eq!(
        v_gl_wrong.check_branch(&gl_repo, "feat/rc4-gl", None),
        PrLookupOutcome::NotFound
    );

    // Fork MR (source 777 != target 42) -> NotFound.
    let glab_fork = mk_glab(
        "glab-fork",
        r#"{"id":42,"path_with_namespace":"example-group/demo-repo"}"#,
        &format!(
            r#"[{{"iid":11,"state":"merged","draft":false,"source_branch":"feat/rc4-gl","source_project_id":777,"target_project_id":42,"sha":"{gl_sha}"}}]"#
        ),
    );
    let v_gl_fork = CliPrVerifier {
        gh_path: dir.path().join("no-gh"),
        glab_path: glab_fork,
        search_path: vec![dir.path().to_path_buf()],
        page_size: 20,
        max_pages: 2,
        timeout: std::time::Duration::from_secs(2),
    };
    assert_eq!(
        v_gl_fork.check_branch(&gl_repo, "feat/rc4-gl", None),
        PrLookupOutcome::NotFound
    );

    // Project metadata path mismatch -> InvalidRemote.
    let glab_bad_meta = mk_glab(
        "glab-bad-meta",
        r#"{"id":42,"path_with_namespace":"other-group/other-repo"}"#,
        "[]",
    );
    let v_gl_meta = CliPrVerifier {
        gh_path: dir.path().join("no-gh"),
        glab_path: glab_bad_meta,
        search_path: vec![dir.path().to_path_buf()],
        page_size: 20,
        max_pages: 2,
        timeout: std::time::Duration::from_secs(2),
    };
    assert_eq!(
        v_gl_meta.check_branch(&gl_repo, "feat/rc4-gl", None),
        PrLookupOutcome::Failed(PrFailure::InvalidRemote)
    );

    // GitLab pagination cap: full page with max_pages = 1 -> PaginationLimitExceeded.
    let glab_page_cap = mk_glab(
        "glab-page-cap",
        r#"{"id":42,"path_with_namespace":"example-group/demo-repo"}"#,
        &format!(
            r#"[{{"iid":12,"state":"closed","draft":false,"source_branch":"other","source_project_id":42,"target_project_id":42,"sha":"{gl_sha}"}}]"#
        ),
    );
    let v_gl_cap = CliPrVerifier {
        gh_path: dir.path().join("no-gh"),
        glab_path: glab_page_cap,
        search_path: vec![dir.path().to_path_buf()],
        page_size: 1,
        max_pages: 1,
        timeout: std::time::Duration::from_secs(2),
    };
    assert_eq!(
        v_gl_cap.check_branch(&gl_repo, "feat/rc4-gl", None),
        PrLookupOutcome::Failed(PrFailure::PaginationLimitExceeded)
    );
}

#[test]
fn next1_serialized_close_critical_section_blocks_concurrent_assign() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let ws = "ws-ser";
    let console_id = "tab-console";
    let repo = TempDir::new("ser-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/ser");
    let tb1 = binding("tab-ser", AgentKind::Claude, 301, Some("conv-ser"), 1, 5);
    let tb_other = binding(
        "tab-ser-other",
        AgentKind::Claude,
        302,
        Some("conv-ser-other"),
        1,
        5,
    );

    // Scenario A: Closer enters Phase B critical section first -> concurrent assign to a
    // genuinely live worker MUST block until soft-close commits and releases the shared CS.
    let tab = live_tab(ws, console_id, &tb1, repo.path(), "feat/ser");
    let tab_other = live_tab(ws, console_id, &tb_other, repo.path(), "feat/ser-other");
    let owner = Arc::new(FakeTerminalOwner::new(
        vec![tab.clone(), tab_other],
        Vec::new(),
    ));
    let service = Arc::new(TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    ));
    assign_submit_accept(
        &service,
        console_id,
        ws,
        "t-ser-1",
        "a-ser-1",
        "d-ser-1",
        &tb1,
        code_rev(repo.path(), "feat/ser", &sha),
    );
    let verifier = MapPrVerifier::new(vec![(
        "feat/ser",
        PrLookupOutcome::Merged {
            pr_number: 1001,
            head_oid: sha.clone(),
        },
    )]);
    let snap = evaluate_candidates(&service, &verifier, std::slice::from_ref(&tab));
    assert_eq!(snap.eligible.len(), 1);
    let mut sel = SelectionState::empty();
    sel.toggle("tab-ser", &snap);

    let events: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let (in_cs_tx, in_cs_rx) = mpsc::channel::<()>();
    let (assign_start_tx, assign_start_rx) = mpsc::channel::<()>();
    let (assign_done_tx, assign_done_rx) = mpsc::channel::<()>();

    let events_close = Arc::clone(&events);
    let assign_start_rx = Mutex::new(assign_start_rx);
    let assign_done_rx = Arc::new(Mutex::new(assign_done_rx));
    let assign_done_rx_hook = Arc::clone(&assign_done_rx);
    owner.set_inside_close_hook(move |_| {
        in_cs_tx.send(()).expect("signal inside close CS");
        assign_start_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(2))
            .expect("assign thread started");
        events_close.lock().unwrap().push("close_verified");
        // Give assign thread time to contend on the shared critical section.
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            assign_done_rx_hook.lock().unwrap().try_recv().is_err(),
            "assign_task MUST block while Phase B holds the shared critical section"
        );
        events_close.lock().unwrap().push("close_committed");
    });

    let svc_assign = Arc::clone(&service);
    let events_assign = Arc::clone(&events);
    let assign_root = repo.path().to_path_buf();
    let closer_report = std::thread::scope(|s| {
        let assign_handle = s.spawn(move || {
            in_cs_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for close CS");
            assign_start_tx.send(()).expect("signal assign starting");
            svc_assign
                .assign_task(
                    &console_caller(ws, console_id),
                    &worker_target(ws, "tab-ser-other", Some(tb_other), Some(&assign_root)),
                    AssignRequest {
                        idempotency_key: "a-ser-2".to_owned(),
                        task_id: "t-ser-2".to_owned(),
                        assignment_id: "a-ser-2".to_owned(),
                        worker_tab_id: "tab-ser-other".to_owned(),
                        work_kind: WorkKind::CodeChange,
                        summary: "concurrent assign".to_owned(),
                        claimed_caller_tab_id: None,
                        now_ms: 9_000,
                    },
                )
                .expect("assign after close releases CS");
            events_assign.lock().unwrap().push("assign_committed");
            assign_done_tx.send(()).expect("signal assign done");
        });
        let report = execute_close_plan(
            &service,
            &verifier,
            std::slice::from_ref(&tab),
            &sel,
            owner.as_ref(),
        );
        assign_handle.join().expect("join assign");
        report
    });

    assert_eq!(closer_report.closed, vec!["tab-ser".to_owned()]);
    assert!(closer_report.skipped.is_empty());
    assert_eq!(
        *events.lock().unwrap(),
        vec!["close_verified", "close_committed", "assign_committed"]
    );

    // Scenario B: Assigner commits before Phase B enters critical section -> close MUST reject.
    let owner_b = Arc::new(FakeTerminalOwner::new(
        std::slice::from_ref(&tab).to_vec(),
        Vec::new(),
    ));
    let service_b = Arc::new(TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        Arc::clone(&owner_b) as Arc<dyn LiveTargetResolver>,
    ));
    assign_submit_accept(
        &service_b,
        console_id,
        ws,
        "t-ser-b1",
        "a-ser-b1",
        "d-ser-b1",
        &tb1,
        code_rev(repo.path(), "feat/ser", &sha),
    );
    let snap_b = evaluate_candidates(&service_b, &verifier, std::slice::from_ref(&tab));
    assert_eq!(snap_b.eligible.len(), 1);
    let mut sel_b = SelectionState::empty();
    sel_b.toggle("tab-ser", &snap_b);

    struct PrePhaseBAssignVerifier {
        sha: String,
        hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }
    impl PrVerifier for PrePhaseBAssignVerifier {
        fn check_branch(
            &self,
            _repo_root: &Path,
            _branch: &str,
            _hint: Option<&PrHint>,
        ) -> PrLookupOutcome {
            if let Some(f) = self.hook.lock().unwrap().take() {
                f();
            }
            PrLookupOutcome::Merged {
                pr_number: 1002,
                head_oid: self.sha.clone(),
            }
        }
    }

    let svc_b_hook = Arc::clone(&service_b);
    let tb_b2 = binding("tab-ser", AgentKind::Claude, 301, Some("conv-ser"), 2, 5);
    let root_b = repo.path().to_path_buf();
    let pre_verifier = PrePhaseBAssignVerifier {
        sha,
        hook: Mutex::new(Some(Box::new(move || {
            svc_b_hook
                .assign_task(
                    &console_caller(ws, console_id),
                    &worker_target(ws, "tab-ser", Some(tb_b2), Some(&root_b)),
                    AssignRequest {
                        idempotency_key: "a-ser-b2".to_owned(),
                        task_id: "t-ser-b2".to_owned(),
                        assignment_id: "a-ser-b2".to_owned(),
                        worker_tab_id: "tab-ser".to_owned(),
                        work_kind: WorkKind::CodeChange,
                        summary: "assign before Phase B".to_owned(),
                        claimed_caller_tab_id: None,
                        now_ms: 9_100,
                    },
                )
                .expect("assign before Phase B");
        }))),
    };
    let rep_b = execute_close_plan(
        &service_b,
        &pre_verifier,
        std::slice::from_ref(&tab),
        &sel_b,
        owner_b.as_ref(),
    );
    assert!(rep_b.closed.is_empty());
    assert!(owner_b.closed_tabs().is_empty());
    assert!(rep_b.skipped[0]
        .1
        .contains(&RetentionReason::SelectionStale));
}

#[test]
fn next2_retry_validates_live_worker_root_and_identity_before_idempotency() {
    let ws = "ws-retry";
    let console_id = "tab-console";
    let repo = TempDir::new("retry-repo");
    let other_repo = TempDir::new("retry-other-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/retry");
    let tb = binding("tab-retry", AgentKind::Agy, 310, Some("conv-retry"), 1, 7);
    let service = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![live_tab(
            ws,
            console_id,
            &tb,
            repo.path(),
            "feat/retry",
        )]),
    );
    let console = console_caller(ws, console_id);

    let assign_req = AssignRequest {
        idempotency_key: "assign-retry-key".to_owned(),
        task_id: "t-retry".to_owned(),
        assignment_id: "a-retry".to_owned(),
        worker_tab_id: tb.tab_id.clone(),
        work_kind: WorkKind::CodeChange,
        summary: "retry validation".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 1,
    };
    let assigned = service
        .assign_task(
            &console,
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            assign_req.clone(),
        )
        .expect("initial assign");

    // Assign retries MUST check live target_worker work_root and binding first.
    assert_eq!(
        service
            .assign_task(
                &console,
                &worker_target(ws, &tb.tab_id, Some(tb.clone()), None),
                assign_req.clone(),
            )
            .unwrap_err(),
        ReceiptError::UntrustedWorkRoot
    );
    assert_eq!(
        service
            .assign_task(
                &console,
                &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(Path::new(""))),
                assign_req.clone(),
            )
            .unwrap_err(),
        ReceiptError::UntrustedWorkRoot
    );
    assert_eq!(
        service
            .assign_task(
                &console,
                &worker_target(ws, &tb.tab_id, None, Some(repo.path())),
                assign_req.clone(),
            )
            .unwrap_err(),
        ReceiptError::UnknownIdentity
    );
    let changed_assign_tb = binding(
        "tab-retry",
        AgentKind::Agy,
        310,
        Some("conv-retry-new"),
        1,
        7,
    );
    assert_eq!(
        service
            .assign_task(
                &console,
                &worker_target(ws, &tb.tab_id, Some(changed_assign_tb), Some(repo.path())),
                assign_req.clone(),
            )
            .unwrap_err(),
        ReceiptError::IdempotencyConflict
    );
    assert_eq!(
        service
            .assign_task(
                &console,
                &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
                assign_req,
            )
            .expect("valid assign retry"),
        assigned
    );

    let submit_req = SubmitReportRequest {
        idempotency_key: "sub-retry".to_owned(),
        task_id: "t-retry".to_owned(),
        assignment_id: "a-retry".to_owned(),
        delivery_id: "d-retry".to_owned(),
        report_kind: ReportKind::Delivery,
        checked_revision: code_rev(repo.path(), "feat/retry", &sha),
        pr_hint: None,
        checks: vec![],
        evidence_refs: vec![],
        unverified_parts: vec![],
        summary: "initial submit".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 2,
    };
    let submitted = service
        .submit_report(
            &worker_caller(ws, tb.clone(), Some(repo.path())),
            submit_req.clone(),
        )
        .expect("initial submit");

    // Submit retries with missing, empty, or wrong live work_root MUST fail UntrustedWorkRoot.
    for bad_root in [None, Some(Path::new("")), Some(other_repo.path())] {
        assert_eq!(
            service
                .submit_report(&worker_caller(ws, tb.clone(), bad_root), submit_req.clone(),)
                .unwrap_err(),
            ReceiptError::UntrustedWorkRoot
        );
    }

    // Submit retries with mutated epoch, conversation_id, or agent_pid MUST fail UnknownIdentity.
    let mut bad_epoch = tb.clone();
    bad_epoch.tab_reopen_epoch = 2;
    let mut bad_conv = tb.clone();
    bad_conv.instance.conversation_id = Some("conv-other".to_owned());
    let mut bad_pid = tb.clone();
    bad_pid.instance.agent_pid += 99;
    for bad_binding in [bad_epoch, bad_conv, bad_pid] {
        assert_eq!(
            service
                .submit_report(
                    &worker_caller(ws, bad_binding, Some(repo.path())),
                    submit_req.clone(),
                )
                .unwrap_err(),
            ReceiptError::UnknownIdentity
        );
    }

    // Valid unchanged retry returns exact cached DeliveryRecord.
    assert_eq!(
        service
            .submit_report(&worker_caller(ws, tb, Some(repo.path())), submit_req)
            .expect("valid submit retry"),
        submitted
    );
}

#[test]
fn next3_assign_takes_instance_and_work_root_strictly_from_trusted_target() {
    let ws = "ws-target";
    let console_id = "tab-console";
    let console_dir = TempDir::new("target-console-dir");
    let worker_repo = TempDir::new("target-worker-repo");
    let (_, _) = init_repo_with_feature_branch(worker_repo.path(), "feat/target");

    let console_tb = binding(
        console_id,
        AgentKind::Codex,
        320,
        Some("conv-console"),
        1,
        1,
    );
    let worker_tb = binding(
        "tab-worker",
        AgentKind::Claude,
        321,
        Some("conv-worker"),
        3,
        9,
    );
    let service = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![live_tab(
            ws,
            console_id,
            &worker_tb,
            worker_repo.path(),
            "feat/target",
        )]),
    );

    let mut console = console_caller(ws, console_id);
    console.binding = Some(console_tb);
    console.work_root = Some(console_dir.path().to_path_buf());

    let req = |key: &str| AssignRequest {
        idempotency_key: key.to_owned(),
        task_id: "t-target".to_owned(),
        assignment_id: "a-target".to_owned(),
        worker_tab_id: "tab-worker".to_owned(),
        work_kind: WorkKind::CodeChange,
        summary: "trusted target only".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 1,
    };

    // Missing binding -> UnknownIdentity.
    assert_eq!(
        service
            .assign_task(
                &console,
                &worker_target(ws, "tab-worker", None, Some(worker_repo.path())),
                req("k-none"),
            )
            .unwrap_err(),
        ReceiptError::UnknownIdentity
    );

    // Wrong tab_id inside target binding -> CallerIdentityMismatch.
    let wrong_tab_tb = binding(
        "tab-other",
        AgentKind::Claude,
        321,
        Some("conv-worker"),
        3,
        9,
    );
    assert_eq!(
        service
            .assign_task(
                &console,
                &worker_target(
                    ws,
                    "tab-worker",
                    Some(wrong_tab_tb),
                    Some(worker_repo.path()),
                ),
                req("k-wrong-tab"),
            )
            .unwrap_err(),
        ReceiptError::CallerIdentityMismatch
    );

    // Zero lifecycle values or missing conversation_id -> UnknownIdentity.
    let mut zero_pid = worker_tb.clone();
    zero_pid.instance.agent_pid = 0;
    let mut zero_epoch = worker_tb.clone();
    zero_epoch.tab_reopen_epoch = 0;
    let mut zero_gen = worker_tb.clone();
    zero_gen.task_generation = 0;
    let mut no_conv = worker_tb.clone();
    no_conv.instance.conversation_id = None;
    for (idx, bad) in [zero_pid, zero_epoch, zero_gen, no_conv]
        .into_iter()
        .enumerate()
    {
        assert_eq!(
            service
                .assign_task(
                    &console,
                    &worker_target(ws, "tab-worker", Some(bad), Some(worker_repo.path())),
                    req(&format!("k-bad-{idx}")),
                )
                .unwrap_err(),
            ReceiptError::UnknownIdentity
        );
    }

    // Valid target assigns worker_tb and worker_repo, NEVER console's binding or console_dir.
    let task = service
        .assign_task(
            &console,
            &worker_target(
                ws,
                "tab-worker",
                Some(worker_tb.clone()),
                Some(worker_repo.path()),
            ),
            req("k-ok"),
        )
        .expect("valid target assign");
    assert_eq!(task.binding, worker_tb);
    assert_eq!(
        fs::canonicalize(&task.server_work_root).unwrap(),
        fs::canonicalize(worker_repo.path()).unwrap()
    );
}

#[test]
fn next4_shared_cli_mcp_commands_flow_display_and_forbid_close() {
    let ws = "ws-cmd";
    let console_id = "tab-console";
    let repo = TempDir::new("cmd-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/cmd");
    let tb = binding("tab-cmd-w", AgentKind::Claude, 330, Some("conv-cmd"), 1, 4);
    let rev = code_rev(repo.path(), "feat/cmd", &sha);
    let rev_key = rev.key();
    let rev_json = serde_json::to_string(&rev).expect("serialize rev");

    let console = console_caller(ws, console_id);
    let worker = worker_caller(ws, tb.clone(), Some(repo.path()));
    let target = worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path()));
    let service = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![live_tab(ws, console_id, &tb, repo.path(), "feat/cmd")]),
    );

    // 1. Forbidden close-like verbs rejected via BOTH CLI verb parser and JSON parser.
    for verb in [
        "close",
        "soft_close",
        "force_close",
        "close_tab",
        "close_tabs",
        "close_selected",
        "execute_close",
        "dismiss",
    ] {
        assert_eq!(parse_cli_verb(verb), Err(CommandError::CloseForbidden));
        let json = format!(r#"{{"action":"{verb}"}}"#);
        assert_eq!(parse_command_json(&json), Err(CommandError::CloseForbidden));
    }

    // 2. Payload hardening: deny unknown/smuggled server-derived fields.
    for bad_json in [
        r#"{"action":"assign","idempotency_key":"k1","task_id":"t1","assignment_id":"a1","worker_tab_id":"tab-cmd-w","work_kind":"code_change","summary":"x","now_ms":1,"worker_binding":{}}"#.to_owned(),
        r#"{"action":"assign","idempotency_key":"k1","task_id":"t1","assignment_id":"a1","worker_tab_id":"tab-cmd-w","work_kind":"code_change","summary":"x","now_ms":1,"work_root":"/"}"#.to_owned(),
        r#"{"action":"assign","idempotency_key":"k1","task_id":"t1","assignment_id":"a1","worker_tab_id":"tab-cmd-w","work_kind":"code_change","summary":"x","now_ms":1,"server_work_root":"/"}"#.to_owned(),
        format!(
            r#"{{"action":"accept","idempotency_key":"k2","decision_id":"d2","task_id":"t1","assignment_id":"a1","delivery_id":"dl1","reviewed_revision_key":"{rev_key}","reason_code":"ok","now_ms":2,"current_workspace_console_tab_id":"tab-console"}}"#
        ),
        r#"{"action":"list","force":true}"#.to_owned(),
    ] {
        assert!(
            matches!(
                parse_command_json(&bad_json),
                Err(CommandError::InvalidCommand(_))
            ),
            "smuggled payload must be rejected: {bad_json}"
        );
    }

    // 3. Full flow via shared commands: assign -> blocked -> delivery -> return -> revised -> accept.
    let c_ctx = CommandContext {
        caller: &console,
        target_worker: Some(&target),
        current_workspace_console_tab_id: Some(console_id),
    };
    let w_ctx = CommandContext {
        caller: &worker,
        target_worker: None,
        current_workspace_console_tab_id: Some(console_id),
    };

    let assign_cmd = parse_command_json(
        r#"{"action":"assign","idempotency_key":"ca1","task_id":"t-cmd","assignment_id":"a-cmd","worker_tab_id":"tab-cmd-w","work_kind":"code_change","summary":"實作指令層","now_ms":1}"#,
    )
    .expect("parse assign");
    let assigned_out = execute_command(&service, &c_ctx, assign_cmd).expect("exec assign");
    assert!(matches!(
        assigned_out,
        TaskReceiptCommandOutput::Assigned(_)
    ));
    assert!(assigned_out.render_text().contains("已指派"));

    let blocked_cmd = parse_command_json(&format!(
        r#"{{"action":"report","idempotency_key":"cb1","task_id":"t-cmd","assignment_id":"a-cmd","delivery_id":"d-cmd-blk","report_kind":"blocked","checked_revision":{rev_json},"summary":"卡在相依","now_ms":2}}"#
    ))
    .expect("parse blocked");
    let blocked_out = execute_command(&service, &w_ctx, blocked_cmd).expect("exec blocked");
    assert!(matches!(blocked_out, TaskReceiptCommandOutput::Reported(_)));
    assert!(blocked_out.render_text().contains("阻塞回報"));

    let deliv1_cmd = parse_command_json(&format!(
        r#"{{"action":"report","idempotency_key":"cr1","task_id":"t-cmd","assignment_id":"a-cmd","delivery_id":"d-cmd-1","report_kind":"delivery","checked_revision":{rev_json},"summary":"初版交件","now_ms":3}}"#
    ))
    .expect("parse deliv1");
    execute_command(&service, &w_ctx, deliv1_cmd).expect("exec deliv1");

    let ret_cmd = parse_command_json(&format!(
        r#"{{"action":"return","idempotency_key":"cret1","decision_id":"dec-ret-1","task_id":"t-cmd","assignment_id":"a-cmd","delivery_id":"d-cmd-1","reviewed_revision_key":"{rev_key}","reason_code":"missing_tests","note":"請補測試","now_ms":4}}"#
    ))
    .expect("parse return");
    let ret_out = execute_command(&service, &c_ctx, ret_cmd).expect("exec return");
    assert!(matches!(ret_out, TaskReceiptCommandOutput::Returned(_)));
    assert!(ret_out.render_text().contains("已退回"));

    let deliv2_cmd = parse_command_json(&format!(
        r#"{{"action":"report","idempotency_key":"cr2","task_id":"t-cmd","assignment_id":"a-cmd","delivery_id":"d-cmd-2","report_kind":"delivery","checked_revision":{rev_json},"summary":"補齊測試","now_ms":5}}"#
    ))
    .expect("parse deliv2");
    execute_command(&service, &w_ctx, deliv2_cmd).expect("exec deliv2");

    let acc_cmd = parse_command_json(&format!(
        r#"{{"action":"accept","idempotency_key":"cacc1","decision_id":"dec-acc-1","task_id":"t-cmd","assignment_id":"a-cmd","delivery_id":"d-cmd-2","reviewed_revision_key":"{rev_key}","reason_code":"verified","note":"通過","now_ms":6}}"#
    ))
    .expect("parse accept");
    let acc_out = execute_command(&service, &c_ctx, acc_cmd).expect("exec accept");
    assert!(matches!(acc_out, TaskReceiptCommandOutput::Accepted(_)));
    assert!(acc_out.render_text().contains("已驗收"));

    // 4. Restart snapshot restore + list filtering & workspace/profile isolation.
    let json_snap = service.store().snapshot_json().expect("snap");
    let restored =
        TaskReceiptService::new(MemoryStore::restore_from_json(&json_snap).expect("restore"));
    let list_cmd =
        parse_command_json(r#"{"action":"list","worker_tab_id":"tab-cmd-w"}"#).expect("parse list");
    let listed_console =
        execute_command(&restored, &c_ctx, list_cmd.clone()).expect("list console");
    let listed_worker = execute_command(&restored, &w_ctx, list_cmd.clone()).expect("list worker");
    assert_eq!(listed_console, listed_worker);
    let text = listed_console.render_text();
    assert!(text.contains("t-cmd"));
    assert!(text.contains("已驗收"));
    assert!(!text.contains("/Users/"));

    let mut other_ws_caller = console_caller("ws-other", "tab-console-2");
    other_ws_caller.work_root = None;
    let other_ctx = CommandContext {
        caller: &other_ws_caller,
        target_worker: None,
        current_workspace_console_tab_id: Some("tab-console-2"),
    };
    match execute_command(&restored, &other_ctx, list_cmd).expect("list other ws") {
        TaskReceiptCommandOutput::Listed(view) => assert!(view.tasks.is_empty()),
        other => panic!("expected Listed, got {other:?}"),
    }
}

struct LockQueuedFakeStore {
    inner: MemoryStore,
    on_write_enter: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl LockQueuedFakeStore {
    fn new() -> Self {
        Self {
            inner: MemoryStore::new(),
            on_write_enter: Mutex::new(None),
        }
    }

    fn set_on_write_enter(&self, hook: impl FnOnce() + Send + 'static) {
        *self.on_write_enter.lock().expect("write enter lock") = Some(Box::new(hook));
    }

    fn has_idempotency_key(&self, key: &str) -> bool {
        self.inner
            .read_consistent_snapshot()
            .expect("read snapshot")
            .idempotency
            .iter()
            .any(|rec| rec.key == key)
    }
}

impl ReceiptStore for LockQueuedFakeStore {
    fn health_check(&self) -> Result<(), ReceiptError> {
        self.inner.health_check()
    }

    fn validate_consistency(&self) -> Result<(), ReceiptError> {
        self.inner.validate_consistency()
    }

    fn read_consistent_snapshot(&self) -> Result<StoreSnapshot, ReceiptError> {
        self.inner.read_consistent_snapshot()
    }

    fn with_serialized_read<T, F>(&self, f: F) -> Result<T, ReceiptError>
    where
        F: FnOnce(&StoreSnapshot) -> Result<T, ReceiptError>,
    {
        self.inner.with_serialized_read(f)
    }

    fn with_write_tx<T, F>(&self, f: F) -> Result<T, ReceiptError>
    where
        F: FnOnce(&mut StoreSnapshot) -> Result<T, ReceiptError>,
    {
        let hook = self.on_write_enter.lock().expect("write enter lock").take();
        if let Some(cb) = hook {
            cb();
        }
        self.inner.with_write_tx(f)
    }

    fn get_task(
        &self,
        profile_id: &str,
        task_id: &str,
    ) -> Result<Option<TaskRecord>, ReceiptError> {
        self.inner.get_task(profile_id, task_id)
    }

    fn get_delivery(
        &self,
        profile_id: &str,
        delivery_id: &str,
    ) -> Result<Option<DeliveryRecord>, ReceiptError> {
        self.inner.get_delivery(profile_id, delivery_id)
    }

    fn get_decision(
        &self,
        profile_id: &str,
        decision_id: &str,
    ) -> Result<Option<DecisionRecord>, ReceiptError> {
        self.inner.get_decision(profile_id, decision_id)
    }

    fn latest_task_for_tab(
        &self,
        profile_id: &str,
        tab_id: &str,
    ) -> Result<Option<TaskRecord>, ReceiptError> {
        self.inner.latest_task_for_tab(profile_id, tab_id)
    }

    fn tasks_for_tab(
        &self,
        profile_id: &str,
        tab_id: &str,
    ) -> Result<Vec<TaskRecord>, ReceiptError> {
        self.inner.tasks_for_tab(profile_id, tab_id)
    }

    fn list_tasks_for_workspace(
        &self,
        profile_id: &str,
        workspace_key: &str,
    ) -> Result<Vec<TaskRecord>, ReceiptError> {
        self.inner
            .list_tasks_for_workspace(profile_id, workspace_key)
    }
}

struct SeedTaskParams<'a> {
    console_id: &'a str,
    ws: &'a str,
    task_id: &'a str,
    assignment_id: &'a str,
    delivery_id: &'a str,
    tab_binding: &'a TabBinding,
    rev: CheckedRevision,
}

fn seed_accepted_task_in_queued_store(
    service: &TaskReceiptService<LockQueuedFakeStore>,
    params: SeedTaskParams<'_>,
) {
    let SeedTaskParams {
        console_id,
        ws,
        task_id,
        assignment_id,
        delivery_id,
        tab_binding,
        rev,
    } = params;
    let console = console_caller(ws, console_id);
    let rev_root = match &rev {
        CheckedRevision::Code { repo_root, .. } => repo_root.as_path(),
        CheckedRevision::Artifact { workspace_root, .. } => workspace_root.as_path(),
    };
    let target = worker_target(
        ws,
        &tab_binding.tab_id,
        Some(tab_binding.clone()),
        Some(rev_root),
    );
    service
        .assign_task(
            &console,
            &target,
            AssignRequest {
                idempotency_key: format!("assign-{assignment_id}"),
                task_id: task_id.to_owned(),
                assignment_id: assignment_id.to_owned(),
                worker_tab_id: tab_binding.tab_id.clone(),
                work_kind: WorkKind::CodeChange,
                summary: "初始已驗收任務".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("seed assign");

    let worker = worker_caller(ws, tab_binding.clone(), Some(rev_root));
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
                summary: "已提交初始交件".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2_000,
            },
        )
        .expect("seed submit");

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
        .expect("seed accept");
}

#[test]
fn assign_rejects_after_lock_wait_when_tab_closed() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let ws = "ws-qclose";
    let console_id = "tab-console";
    let repo = TempDir::new("qclose-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/qclose");
    let tb1 = binding(
        "tab-qclose",
        AgentKind::Claude,
        401,
        Some("conv-qclose"),
        1,
        5,
    );
    let tb2 = binding(
        "tab-qclose",
        AgentKind::Claude,
        401,
        Some("conv-qclose"),
        2,
        5,
    );

    let tab = live_tab(ws, console_id, &tb1, repo.path(), "feat/qclose");
    let owner = Arc::new(FakeTerminalOwner::new(
        std::slice::from_ref(&tab).to_vec(),
        Vec::new(),
    ));
    let service = Arc::new(TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    ));
    seed_accepted_task_in_queued_store(
        &service,
        SeedTaskParams {
            console_id,
            ws,
            task_id: "t-qclose-1",
            assignment_id: "a-qclose-1",
            delivery_id: "d-qclose-1",
            tab_binding: &tb1,
            rev: code_rev(repo.path(), "feat/qclose", &sha),
        },
    );
    let verifier = MapPrVerifier::new(vec![(
        "feat/qclose",
        PrLookupOutcome::Merged {
            pr_number: 1101,
            head_oid: sha,
        },
    )]);
    let snap = evaluate_candidates(&service, &verifier, std::slice::from_ref(&tab));
    assert_eq!(snap.eligible.len(), 1);
    let mut sel = SelectionState::empty();
    sel.toggle("tab-qclose", &snap);

    let (start_assign_tx, start_assign_rx) = mpsc::channel::<()>();
    let (queued_tx, queued_rx) = mpsc::channel::<()>();
    service.store().set_on_write_enter(move || {
        queued_tx
            .send(())
            .expect("signal assign queued on task lock");
    });

    let queued_rx = Mutex::new(queued_rx);
    owner.set_inside_close_hook(move |_| {
        start_assign_tx.send(()).expect("start queued assign");
        queued_rx
            .lock()
            .expect("queued_rx lock")
            .recv_timeout(Duration::from_secs(2))
            .expect("assign reached task lock");
    });

    let svc_assign = Arc::clone(&service);
    let assign_root = repo.path().to_path_buf();
    let (close_report, assign_result) = std::thread::scope(|s| {
        let assign_handle = s.spawn(move || {
            start_assign_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for close critical section");
            svc_assign.assign_task(
                &console_caller(ws, console_id),
                &worker_target(ws, "tab-qclose", Some(tb2), Some(&assign_root)),
                AssignRequest {
                    idempotency_key: "a-qclose-new".to_owned(),
                    task_id: "t-qclose-new".to_owned(),
                    assignment_id: "a-qclose-new".to_owned(),
                    worker_tab_id: "tab-qclose".to_owned(),
                    work_kind: WorkKind::CodeChange,
                    summary: "assign racing close".to_owned(),
                    claimed_caller_tab_id: None,
                    now_ms: 9_000,
                },
            )
        });
        let report = execute_close_plan(
            &service,
            &verifier,
            std::slice::from_ref(&tab),
            &sel,
            owner.as_ref(),
        );
        let assign_res = assign_handle.join().expect("join assign thread");
        (report, assign_res)
    });

    assert_eq!(close_report.closed, vec!["tab-qclose".to_owned()]);
    assert_eq!(owner.closed_tabs(), vec!["tab-qclose".to_owned()]);
    assert_eq!(
        assign_result.unwrap_err(),
        ReceiptError::UnknownIdentity,
        "assign_task MUST reject with UnknownIdentity after lock wait when target tab was closed"
    );
    assert_eq!(
        service.get_task("default", "t-qclose-new"),
        Err(ReceiptError::NotFound)
    );
    assert!(
        !service.store().has_idempotency_key("a-qclose-new"),
        "rejected assign MUST NOT leave an idempotency record"
    );
}

#[test]
fn assign_rejects_after_lock_wait_when_tab_reopened() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let ws = "ws-qreopen";
    let console_id = "tab-console";
    let repo = TempDir::new("qreopen-repo");
    let (_, _) = init_repo_with_feature_branch(repo.path(), "feat/qreopen");
    let tb = binding(
        "tab-qreopen",
        AgentKind::Agy,
        402,
        Some("conv-qreopen"),
        1,
        5,
    );
    let tab = live_tab(ws, console_id, &tb, repo.path(), "feat/qreopen");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = Arc::new(TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    ));

    let (start_assign_tx, start_assign_rx) = mpsc::channel::<()>();
    let (queued_tx, queued_rx) = mpsc::channel::<()>();
    service.store().set_on_write_enter(move || {
        queued_tx
            .send(())
            .expect("signal assign queued on task lock");
    });

    let svc_assign = Arc::clone(&service);
    let assign_root = repo.path().to_path_buf();
    let assign_result = std::thread::scope(|s| {
        let assign_handle = s.spawn(move || {
            start_assign_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for lock holder");
            svc_assign.assign_task(
                &console_caller(ws, console_id),
                &worker_target(ws, "tab-qreopen", Some(tb), Some(&assign_root)),
                AssignRequest {
                    idempotency_key: "a-qreopen-new".to_owned(),
                    task_id: "t-qreopen-new".to_owned(),
                    assignment_id: "a-qreopen-new".to_owned(),
                    worker_tab_id: "tab-qreopen".to_owned(),
                    work_kind: WorkKind::CodeChange,
                    summary: "assign racing reopen".to_owned(),
                    claimed_caller_tab_id: None,
                    now_ms: 9_100,
                },
            )
        });
        service
            .store()
            .with_serialized_read(|_| {
                start_assign_tx.send(()).expect("start queued assign");
                queued_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("assign reached task lock");
                owner.mutate_tab("tab-qreopen", |t| {
                    t.tab_reopen_epoch = 2;
                });
                Ok(())
            })
            .expect("hold task lock");
        assign_handle.join().expect("join assign thread")
    });

    assert!(
        assign_result.is_err(),
        "assign_task MUST reject after lock wait when target tab was reopened"
    );
    assert_eq!(
        service.get_task("default", "t-qreopen-new"),
        Err(ReceiptError::NotFound)
    );
    assert!(
        !service.store().has_idempotency_key("a-qreopen-new"),
        "rejected assign MUST NOT leave an idempotency record"
    );
}

#[test]
fn assign_rejects_after_lock_wait_when_instance_replaced() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let ws = "ws-qinst";
    let console_id = "tab-console";
    let repo = TempDir::new("qinst-repo");
    let (_, _) = init_repo_with_feature_branch(repo.path(), "feat/qinst");
    let tb = binding(
        "tab-qinst",
        AgentKind::Codex,
        403,
        Some("conv-qinst-old"),
        1,
        5,
    );
    let replacement = instance(AgentKind::Codex, 499, Some("conv-qinst-new"));
    let tab = live_tab(ws, console_id, &tb, repo.path(), "feat/qinst");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = Arc::new(TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    ));

    let (start_assign_tx, start_assign_rx) = mpsc::channel::<()>();
    let (queued_tx, queued_rx) = mpsc::channel::<()>();
    service.store().set_on_write_enter(move || {
        queued_tx
            .send(())
            .expect("signal assign queued on task lock");
    });

    let svc_assign = Arc::clone(&service);
    let assign_root = repo.path().to_path_buf();
    let assign_result = std::thread::scope(|s| {
        let assign_handle = s.spawn(move || {
            start_assign_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for lock holder");
            svc_assign.assign_task(
                &console_caller(ws, console_id),
                &worker_target(ws, "tab-qinst", Some(tb), Some(&assign_root)),
                AssignRequest {
                    idempotency_key: "a-qinst-new".to_owned(),
                    task_id: "t-qinst-new".to_owned(),
                    assignment_id: "a-qinst-new".to_owned(),
                    worker_tab_id: "tab-qinst".to_owned(),
                    work_kind: WorkKind::CodeChange,
                    summary: "assign racing instance replacement".to_owned(),
                    claimed_caller_tab_id: None,
                    now_ms: 9_200,
                },
            )
        });
        service
            .store()
            .with_serialized_read(|_| {
                start_assign_tx.send(()).expect("start queued assign");
                queued_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("assign reached task lock");
                owner.mutate_tab("tab-qinst", |t| {
                    t.live_instance = Some(replacement);
                });
                Ok(())
            })
            .expect("hold task lock");
        assign_handle.join().expect("join assign thread")
    });

    assert!(
        assign_result.is_err(),
        "assign_task MUST reject after lock wait when target live instance changed"
    );
    assert_eq!(
        service.get_task("default", "t-qinst-new"),
        Err(ReceiptError::NotFound)
    );
    assert!(
        !service.store().has_idempotency_key("a-qinst-new"),
        "rejected assign MUST NOT leave an idempotency record"
    );
}

#[test]
fn assign_succeeds_after_lock_wait_when_same_live_instance_remains_valid() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let ws = "ws-qok";
    let console_id = "tab-console";
    let repo = TempDir::new("qok-repo");
    let (_, _) = init_repo_with_feature_branch(repo.path(), "feat/qok");
    let tb = binding("tab-qok", AgentKind::Claude, 404, Some("conv-qok"), 1, 5);
    let tab = live_tab(ws, console_id, &tb, repo.path(), "feat/qok");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = Arc::new(TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    ));

    let (start_assign_tx, start_assign_rx) = mpsc::channel::<()>();
    let (queued_tx, queued_rx) = mpsc::channel::<()>();
    service.store().set_on_write_enter(move || {
        queued_tx
            .send(())
            .expect("signal assign queued on task lock");
    });

    let events: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let svc_assign = Arc::clone(&service);
    let events_assign = Arc::clone(&events);
    let assign_root = repo.path().to_path_buf();
    let assign_tb = tb.clone();
    let assign_result = std::thread::scope(|s| {
        let assign_handle = s.spawn(move || {
            start_assign_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for lock holder");
            let res = svc_assign.assign_task(
                &console_caller(ws, console_id),
                &worker_target(ws, "tab-qok", Some(assign_tb), Some(&assign_root)),
                AssignRequest {
                    idempotency_key: "a-qok-new".to_owned(),
                    task_id: "t-qok-new".to_owned(),
                    assignment_id: "a-qok-new".to_owned(),
                    worker_tab_id: "tab-qok".to_owned(),
                    work_kind: WorkKind::CodeChange,
                    summary: "assign with same valid instance".to_owned(),
                    claimed_caller_tab_id: None,
                    now_ms: 9_300,
                },
            );
            events_assign
                .lock()
                .expect("events lock")
                .push("assign_done");
            res
        });
        service
            .store()
            .with_serialized_read(|_| {
                start_assign_tx.send(()).expect("start queued assign");
                queued_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("assign reached task lock");
                events.lock().expect("events lock").push("holder_releasing");
                Ok(())
            })
            .expect("hold task lock");
        assign_handle.join().expect("join assign thread")
    });

    let assigned = assign_result.expect("same valid live instance must assign cleanly");
    assert_eq!(assigned.task_id, "t-qok-new");
    assert_eq!(assigned.binding, tb);
    assert_eq!(
        *events.lock().expect("events lock"),
        vec!["holder_releasing", "assign_done"]
    );
    assert!(service.get_task("default", "t-qok-new").is_ok());
    assert!(service.store().has_idempotency_key("a-qok-new"));
    assert!(owner.closed_tabs().is_empty());
}

#[test]
fn assign_succeeds_after_accepted_task_on_same_live_instance_and_retry_rejects_changed_target() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let ws = "ws-qnext";
    let console_id = "tab-console";
    let repo = TempDir::new("qnext-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/qnext");
    let tb1 = binding(
        "tab-qnext",
        AgentKind::Claude,
        405,
        Some("conv-qnext"),
        1,
        5,
    );
    let tb2 = binding(
        "tab-qnext",
        AgentKind::Claude,
        405,
        Some("conv-qnext"),
        2,
        5,
    );

    let tab = live_tab(ws, console_id, &tb1, repo.path(), "feat/qnext");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = Arc::new(TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    ));
    seed_accepted_task_in_queued_store(
        &service,
        SeedTaskParams {
            console_id,
            ws,
            task_id: "t-qnext-1",
            assignment_id: "a-qnext-1",
            delivery_id: "d-qnext-1",
            tab_binding: &tb1,
            rev: code_rev(repo.path(), "feat/qnext", &sha),
        },
    );

    let (start_assign_tx, start_assign_rx) = mpsc::channel::<()>();
    let (queued_tx, queued_rx) = mpsc::channel::<()>();
    service.store().set_on_write_enter(move || {
        queued_tx
            .send(())
            .expect("signal assign queued on task lock");
    });

    let events: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let svc_assign = Arc::clone(&service);
    let events_assign = Arc::clone(&events);
    let assign_root = repo.path().to_path_buf();
    let assign_tb = tb2.clone();
    let next_req = AssignRequest {
        idempotency_key: "a-qnext-2".to_owned(),
        task_id: "t-qnext-2".to_owned(),
        assignment_id: "a-qnext-2".to_owned(),
        worker_tab_id: "tab-qnext".to_owned(),
        work_kind: WorkKind::CodeChange,
        summary: "follow-up task on same live instance".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 9_400,
    };
    let thread_req = next_req.clone();

    let assign_result = std::thread::scope(|s| {
        let assign_handle = s.spawn(move || {
            start_assign_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for lock holder");
            let res = svc_assign.assign_task(
                &console_caller(ws, console_id),
                &worker_target(ws, "tab-qnext", Some(assign_tb), Some(&assign_root)),
                thread_req,
            );
            events_assign
                .lock()
                .expect("events lock")
                .push("assign_done");
            res
        });
        service
            .store()
            .with_serialized_read(|_| {
                start_assign_tx.send(()).expect("start queued assign");
                queued_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("assign reached task lock");
                events.lock().expect("events lock").push("holder_releasing");
                Ok(())
            })
            .expect("hold task lock");
        assign_handle.join().expect("join assign thread")
    });

    let assigned =
        assign_result.expect("same live instance with prior accepted task must allow next assign");
    assert_eq!(assigned.task_id, "t-qnext-2");
    assert_eq!(assigned.binding, tb2);
    assert_eq!(
        *events.lock().expect("events lock"),
        vec!["holder_releasing", "assign_done"]
    );
    assert_eq!(
        service
            .get_task("default", "t-qnext-1")
            .expect("prior task")
            .state,
        TaskState::Accepted
    );
    assert_eq!(
        service
            .get_task("default", "t-qnext-2")
            .expect("next task")
            .state,
        TaskState::Assigned
    );
    assert!(service.store().has_idempotency_key("a-qnext-2"));
    assert!(owner.closed_tabs().is_empty());

    // Exact same retry returns the original task without creating duplicates.
    let console = console_caller(ws, console_id);
    let retried = service
        .assign_task(
            &console,
            &worker_target(ws, "tab-qnext", Some(tb2.clone()), Some(repo.path())),
            next_req.clone(),
        )
        .expect("identical retry succeeds");
    assert_eq!(retried, assigned);

    // Retrying with the same idempotency_key after target reopened or replaced MUST NOT reuse cached ok.
    let mut reopened_tb = tb2.clone();
    reopened_tb.tab_reopen_epoch = 2;
    assert_eq!(
        service
            .assign_task(
                &console,
                &worker_target(ws, "tab-qnext", Some(reopened_tb), Some(repo.path())),
                next_req.clone(),
            )
            .unwrap_err(),
        ReceiptError::IdempotencyConflict
    );

    let mut replaced_tb = tb2.clone();
    replaced_tb.instance = instance(AgentKind::Claude, 498, Some("conv-qnext-new"));
    assert_eq!(
        service
            .assign_task(
                &console,
                &worker_target(ws, "tab-qnext", Some(replaced_tb), Some(repo.path())),
                next_req.clone(),
            )
            .unwrap_err(),
        ReceiptError::IdempotencyConflict
    );

    assert_eq!(
        service
            .assign_task(
                &console,
                &worker_target(ws, "tab-qnext", None, Some(repo.path())),
                next_req.clone(),
            )
            .unwrap_err(),
        ReceiptError::UnknownIdentity
    );

    assert_eq!(
        service
            .assign_task(
                &console,
                &worker_target(ws, "tab-qnext", Some(tb2.clone()), None),
                next_req,
            )
            .unwrap_err(),
        ReceiptError::UntrustedWorkRoot
    );

    // Original stored task remains unchanged after all rejected retries.
    let stored = service
        .get_task("default", "t-qnext-2")
        .expect("stored task");
    assert_eq!(stored.binding, tb2);
}

#[test]
fn assign_rejects_after_lock_wait_when_daemon_unreachable() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let ws = "ws-qdaemon";
    let console_id = "tab-console";
    let repo = TempDir::new("qdaemon-repo");
    let (_, _) = init_repo_with_feature_branch(repo.path(), "feat/qdaemon");
    let tb = binding(
        "tab-qdaemon",
        AgentKind::Claude,
        501,
        Some("conv-qdaemon"),
        1,
        5,
    );
    let tab = live_tab(ws, console_id, &tb, repo.path(), "feat/qdaemon");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = Arc::new(TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    ));

    let (start_assign_tx, start_assign_rx) = mpsc::channel::<()>();
    let (queued_tx, queued_rx) = mpsc::channel::<()>();
    service.store().set_on_write_enter(move || {
        queued_tx
            .send(())
            .expect("signal assign queued on task lock");
    });

    let svc_assign = Arc::clone(&service);
    let assign_root = repo.path().to_path_buf();
    let assign_result = std::thread::scope(|s| {
        let assign_handle = s.spawn(move || {
            start_assign_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for lock holder");
            svc_assign.assign_task(
                &console_caller(ws, console_id),
                &worker_target(ws, "tab-qdaemon", Some(tb), Some(&assign_root)),
                AssignRequest {
                    idempotency_key: "a-qdaemon-new".to_owned(),
                    task_id: "t-qdaemon-new".to_owned(),
                    assignment_id: "a-qdaemon-new".to_owned(),
                    worker_tab_id: "tab-qdaemon".to_owned(),
                    work_kind: WorkKind::CodeChange,
                    summary: "assign racing daemon unreachable".to_owned(),
                    claimed_caller_tab_id: None,
                    now_ms: 9_500,
                },
            )
        });
        service
            .store()
            .with_serialized_read(|_| {
                start_assign_tx.send(()).expect("start queued assign");
                queued_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("assign reached task lock");
                // Leave stale worker epoch/instance/work_root intact, mark daemon unreachable.
                owner.mutate_tab("tab-qdaemon", |t| {
                    t.daemon_reachable = false;
                });
                Ok(())
            })
            .expect("hold task lock");
        assign_handle.join().expect("join assign thread")
    });

    assert!(
        assign_result.is_err(),
        "assign_task MUST reject after lock wait when daemon is unreachable"
    );
    assert_eq!(
        service.get_task("default", "t-qdaemon-new"),
        Err(ReceiptError::NotFound)
    );
    assert!(
        !service.store().has_idempotency_key("a-qdaemon-new"),
        "rejected assign MUST NOT leave an idempotency record"
    );
}

#[test]
fn assign_rejects_after_lock_wait_when_workspace_console_changed() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let ws = "ws-qconsole";
    let old_console = "tab-console-old";
    let new_console = "tab-console-new";
    let repo = TempDir::new("qconsole-repo");
    let (_, _) = init_repo_with_feature_branch(repo.path(), "feat/qconsole");
    let tb = binding(
        "tab-qconsole",
        AgentKind::Agy,
        502,
        Some("conv-qconsole"),
        1,
        5,
    );
    let tab = live_tab(ws, old_console, &tb, repo.path(), "feat/qconsole");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = Arc::new(TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    ));

    let (start_assign_tx, start_assign_rx) = mpsc::channel::<()>();
    let (queued_tx, queued_rx) = mpsc::channel::<()>();
    service.store().set_on_write_enter(move || {
        queued_tx
            .send(())
            .expect("signal assign queued on task lock");
    });

    let svc_assign = Arc::clone(&service);
    let assign_root = repo.path().to_path_buf();
    let assign_result = std::thread::scope(|s| {
        let assign_handle = s.spawn(move || {
            start_assign_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for lock holder");
            svc_assign.assign_task(
                &console_caller(ws, old_console),
                &worker_target(ws, "tab-qconsole", Some(tb), Some(&assign_root)),
                AssignRequest {
                    idempotency_key: "a-qconsole-old".to_owned(),
                    task_id: "t-qconsole-old".to_owned(),
                    assignment_id: "a-qconsole-old".to_owned(),
                    worker_tab_id: "tab-qconsole".to_owned(),
                    work_kind: WorkKind::CodeChange,
                    summary: "assign from stale console after switch".to_owned(),
                    claimed_caller_tab_id: None,
                    now_ms: 9_600,
                },
            )
        });
        service
            .store()
            .with_serialized_read(|_| {
                start_assign_tx.send(()).expect("start queued assign");
                queued_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("assign reached task lock");
                owner.mutate_tab("tab-qconsole", |t| {
                    t.workspace_console_tab_id = Some(new_console.to_owned());
                });
                Ok(())
            })
            .expect("hold task lock");
        assign_handle.join().expect("join assign thread")
    });

    assert!(
        assign_result.is_err(),
        "assign_task MUST reject old console after lock wait when workspace console switched"
    );
    assert_eq!(
        service.get_task("default", "t-qconsole-old"),
        Err(ReceiptError::NotFound)
    );
    assert!(
        !service.store().has_idempotency_key("a-qconsole-old"),
        "rejected assign MUST NOT leave an idempotency record"
    );
}

#[test]
fn assign_retry_rejects_when_daemon_unreachable_or_console_changed() {
    let ws = "ws-qretry-auth";
    let old_console = "tab-console-old";
    let new_console = "tab-console-new";
    let repo = TempDir::new("qretry-auth-repo");
    let (_, _) = init_repo_with_feature_branch(repo.path(), "feat/qretry-auth");
    let tb = binding(
        "tab-qretry-auth",
        AgentKind::Codex,
        503,
        Some("conv-qretry-auth"),
        1,
        5,
    );
    let tab = live_tab(ws, old_console, &tb, repo.path(), "feat/qretry-auth");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    );

    let req = AssignRequest {
        idempotency_key: "a-qretry-auth".to_owned(),
        task_id: "t-qretry-auth".to_owned(),
        assignment_id: "a-qretry-auth".to_owned(),
        worker_tab_id: "tab-qretry-auth".to_owned(),
        work_kind: WorkKind::CodeChange,
        summary: "authorized assign before loss of authority".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 9_700,
    };

    let assigned = service
        .assign_task(
            &console_caller(ws, old_console),
            &worker_target(ws, "tab-qretry-auth", Some(tb.clone()), Some(repo.path())),
            req.clone(),
        )
        .expect("initial authorized assign");
    assert_eq!(assigned.task_id, "t-qretry-auth");

    // Daemon becomes unreachable: same-key retry MUST NOT replay cached task.
    owner.mutate_tab("tab-qretry-auth", |t| {
        t.daemon_reachable = false;
    });
    assert!(
        service
            .assign_task(
                &console_caller(ws, old_console),
                &worker_target(ws, "tab-qretry-auth", Some(tb.clone()), Some(repo.path())),
                req.clone(),
            )
            .is_err(),
        "same-key retry MUST NOT replay cached task when daemon is unreachable"
    );

    // Daemon returns, workspace console switches: old console same-key retry MUST NOT replay.
    owner.mutate_tab("tab-qretry-auth", |t| {
        t.daemon_reachable = true;
        t.workspace_console_tab_id = Some(new_console.to_owned());
    });
    assert!(
        service
            .assign_task(
                &console_caller(ws, old_console),
                &worker_target(ws, "tab-qretry-auth", Some(tb), Some(repo.path())),
                req,
            )
            .is_err(),
        "same-key retry from old console MUST NOT replay cached task after console switch"
    );
}

#[test]
fn assign_succeeds_after_lock_wait_for_new_designated_console_and_reachable_daemon() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let ws = "ws-qconsole-ok";
    let old_console = "tab-console-old";
    let new_console = "tab-console-new";
    let repo = TempDir::new("qconsole-ok-repo");
    let (_, _) = init_repo_with_feature_branch(repo.path(), "feat/qconsole-ok");
    let tb = binding(
        "tab-qconsole-ok",
        AgentKind::Claude,
        504,
        Some("conv-qconsole-ok"),
        1,
        5,
    );
    let tab = live_tab(ws, old_console, &tb, repo.path(), "feat/qconsole-ok");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = Arc::new(TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    ));

    let (start_assign_tx, start_assign_rx) = mpsc::channel::<()>();
    let (queued_tx, queued_rx) = mpsc::channel::<()>();
    service.store().set_on_write_enter(move || {
        queued_tx
            .send(())
            .expect("signal assign queued on task lock");
    });

    let events: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let svc_assign = Arc::clone(&service);
    let events_assign = Arc::clone(&events);
    let assign_root = repo.path().to_path_buf();
    let assign_tb = tb.clone();
    let assign_result = std::thread::scope(|s| {
        let assign_handle = s.spawn(move || {
            start_assign_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for lock holder");
            let res = svc_assign.assign_task(
                &console_caller(ws, new_console),
                &worker_target(ws, "tab-qconsole-ok", Some(assign_tb), Some(&assign_root)),
                AssignRequest {
                    idempotency_key: "a-qconsole-ok".to_owned(),
                    task_id: "t-qconsole-ok".to_owned(),
                    assignment_id: "a-qconsole-ok".to_owned(),
                    worker_tab_id: "tab-qconsole-ok".to_owned(),
                    work_kind: WorkKind::CodeChange,
                    summary: "assign from newly designated console".to_owned(),
                    claimed_caller_tab_id: None,
                    now_ms: 9_800,
                },
            );
            events_assign
                .lock()
                .expect("events lock")
                .push("assign_done");
            res
        });
        service
            .store()
            .with_serialized_read(|_| {
                start_assign_tx.send(()).expect("start queued assign");
                queued_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("assign reached task lock");
                owner.mutate_tab("tab-qconsole-ok", |t| {
                    t.daemon_reachable = true;
                    t.workspace_console_tab_id = Some(new_console.to_owned());
                });
                events.lock().expect("events lock").push("holder_releasing");
                Ok(())
            })
            .expect("hold task lock");
        assign_handle.join().expect("join assign thread")
    });

    let assigned =
        assign_result.expect("new designated console with reachable daemon must assign cleanly");
    assert_eq!(assigned.task_id, "t-qconsole-ok");
    assert_eq!(assigned.intended_console_tab_id, new_console);
    assert_eq!(assigned.binding, tb);
    assert_eq!(
        *events.lock().expect("events lock"),
        vec!["holder_releasing", "assign_done"]
    );
    assert!(service.get_task("default", "t-qconsole-ok").is_ok());
    assert!(service.store().has_idempotency_key("a-qconsole-ok"));
    assert!(owner.closed_tabs().is_empty());
}

struct ClosableFakeOwnerResolver {
    owner: Arc<FakeTerminalOwner>,
    closed: std::sync::atomic::AtomicBool,
}

impl ClosableFakeOwnerResolver {
    fn new(owner: Arc<FakeTerminalOwner>) -> Self {
        Self {
            owner,
            closed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn reopen_flag_for_test(&self) {
        self.closed.store(false, Ordering::SeqCst);
    }
}

struct ClosableGuard<'a> {
    closed: &'a std::sync::atomic::AtomicBool,
    inner: Box<dyn LiveTargetGuard + 'a>,
}

impl LiveTargetGuard for ClosableGuard<'_> {
    fn lookup_live_target(
        &self,
        profile_id: &str,
        workspace_key: &str,
        tab_id: &str,
    ) -> Option<LiveTargetState> {
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        self.inner
            .lookup_live_target(profile_id, workspace_key, tab_id)
    }
}

impl LiveTargetResolver for ClosableFakeOwnerResolver {
    fn lookup_live_target(
        &self,
        profile_id: &str,
        workspace_key: &str,
        tab_id: &str,
    ) -> Option<LiveTargetState> {
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        self.owner
            .lookup_live_target(profile_id, workspace_key, tab_id)
    }

    fn lock_live_target(&self) -> Result<Box<dyn LiveTargetGuard + '_>, ReceiptError> {
        let inner = self.owner.lock_live_target()?;
        Ok(Box::new(ClosableGuard {
            closed: &self.closed,
            inner,
        }))
    }
}

#[test]
fn review_rejects_after_lock_wait_when_console_changed_or_daemon_unreachable() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    for (label, verdict, mutate_kind) in [
        ("accept-console-changed", ReviewVerdict::Accept, "console"),
        ("return-console-changed", ReviewVerdict::Return, "console"),
        ("accept-daemon-unreachable", ReviewVerdict::Accept, "daemon"),
    ] {
        let ws = format!("ws-qrev-{label}");
        let old_console = "tab-console-old";
        let new_console = "tab-console-new";
        let repo = TempDir::new(&format!("qrev-{label}"));
        let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/qrev");
        let tb = binding("tab-qrev", AgentKind::Claude, 601, Some("conv-qrev"), 1, 5);
        let tab = live_tab(&ws, old_console, &tb, repo.path(), "feat/qrev");
        let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
        let service = Arc::new(TaskReceiptService::new_with_live_resolver(
            LockQueuedFakeStore::new(),
            Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
        ));

        service
            .assign_task(
                &console_caller(&ws, old_console),
                &worker_target(&ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
                AssignRequest {
                    idempotency_key: "a-qrev".to_owned(),
                    task_id: "t-qrev".to_owned(),
                    assignment_id: "a-qrev".to_owned(),
                    worker_tab_id: tb.tab_id.clone(),
                    work_kind: WorkKind::CodeChange,
                    summary: "seed for queued review".to_owned(),
                    claimed_caller_tab_id: None,
                    now_ms: 1_000,
                },
            )
            .expect("assign");
        let rev = code_rev(repo.path(), "feat/qrev", &sha);
        let rev_key = rev.key();
        service
            .submit_report(
                &worker_caller(&ws, tb, Some(repo.path())),
                SubmitReportRequest {
                    idempotency_key: "s-qrev".to_owned(),
                    task_id: "t-qrev".to_owned(),
                    assignment_id: "a-qrev".to_owned(),
                    delivery_id: "d-qrev".to_owned(),
                    report_kind: ReportKind::Delivery,
                    checked_revision: rev,
                    pr_hint: None,
                    checks: vec![],
                    evidence_refs: vec![],
                    unverified_parts: vec![],
                    summary: "submitted delivery".to_owned(),
                    claimed_caller_tab_id: None,
                    now_ms: 2_000,
                },
            )
            .expect("submit");

        let (start_tx, start_rx) = mpsc::channel::<()>();
        let (queued_tx, queued_rx) = mpsc::channel::<()>();
        service.store().set_on_write_enter(move || {
            queued_tx
                .send(())
                .expect("signal review queued on task lock");
        });

        let svc_review = Arc::clone(&service);
        let ws_review = ws.clone();
        let rev_key_thread = rev_key.clone();
        let review_result = std::thread::scope(|s| {
            let handle = s.spawn(move || {
                start_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("wait for lock holder");
                svc_review.review_delivery(
                    &console_caller(&ws_review, old_console),
                    ReviewRequest {
                        idempotency_key: "r-qrev-race".to_owned(),
                        decision_id: "dec-qrev-race".to_owned(),
                        task_id: "t-qrev".to_owned(),
                        assignment_id: "a-qrev".to_owned(),
                        delivery_id: "d-qrev".to_owned(),
                        reviewed_revision_key: rev_key_thread,
                        verdict,
                        reason_code: "check".to_owned(),
                        note: "racing review".to_owned(),
                        current_workspace_console_tab_id: Some(old_console.to_owned()),
                        claimed_caller_tab_id: None,
                        now_ms: 3_000,
                    },
                )
            });
            service
                .store()
                .with_serialized_read(|_| {
                    start_tx.send(()).expect("start queued review");
                    queued_rx
                        .recv_timeout(Duration::from_secs(2))
                        .expect("review reached task lock");
                    owner.mutate_tab("tab-qrev", |t| match mutate_kind {
                        "console" => t.workspace_console_tab_id = Some(new_console.to_owned()),
                        "daemon" => t.daemon_reachable = false,
                        _ => unreachable!(),
                    });
                    Ok(())
                })
                .expect("hold task lock");
            handle.join().expect("join review thread")
        });

        assert!(
            review_result.is_err(),
            "case '{label}' MUST reject review_delivery after lock wait"
        );
        let task = service.get_task("default", "t-qrev").expect("task intact");
        assert_eq!(task.state, TaskState::Submitted, "case '{label}'");
        assert_eq!(task.latest_decision_id, None, "case '{label}'");
        let delivery = service
            .store()
            .get_delivery("default", "d-qrev")
            .expect("get delivery")
            .expect("delivery intact");
        assert!(!delivery.returned_terminal, "case '{label}'");
        assert_eq!(
            service
                .store()
                .get_decision("default", "dec-qrev-race")
                .expect("get decision"),
            None,
            "case '{label}' MUST NOT persist decision"
        );
        assert!(
            !service.store().has_idempotency_key("r-qrev-race"),
            "case '{label}' MUST NOT leave an idempotency record"
        );
    }
}

#[test]
fn review_retry_rejects_when_console_changed_or_daemon_unreachable() {
    let ws = "ws-qrev-retry";
    let old_console = "tab-console-old";
    let new_console = "tab-console-new";
    let repo = TempDir::new("qrev-retry-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/qrev-retry");
    let tb = binding(
        "tab-qrev-retry",
        AgentKind::Agy,
        602,
        Some("conv-qrev-retry"),
        1,
        5,
    );
    let tab = live_tab(ws, old_console, &tb, repo.path(), "feat/qrev-retry");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    );

    service
        .assign_task(
            &console_caller(ws, old_console),
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "a-qrev-retry".to_owned(),
                task_id: "t-qrev-retry".to_owned(),
                assignment_id: "a-qrev-retry".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
                work_kind: WorkKind::CodeChange,
                summary: "seed for review retry".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign");
    let rev = code_rev(repo.path(), "feat/qrev-retry", &sha);
    let rev_key = rev.key();
    service
        .submit_report(
            &worker_caller(ws, tb, Some(repo.path())),
            SubmitReportRequest {
                idempotency_key: "s-qrev-retry".to_owned(),
                task_id: "t-qrev-retry".to_owned(),
                assignment_id: "a-qrev-retry".to_owned(),
                delivery_id: "d-qrev-retry".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: rev,
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "submitted".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2_000,
            },
        )
        .expect("submit");

    let req = ReviewRequest {
        idempotency_key: "r-qrev-retry".to_owned(),
        decision_id: "dec-qrev-retry".to_owned(),
        task_id: "t-qrev-retry".to_owned(),
        assignment_id: "a-qrev-retry".to_owned(),
        delivery_id: "d-qrev-retry".to_owned(),
        reviewed_revision_key: rev_key,
        verdict: ReviewVerdict::Accept,
        reason_code: "ok".to_owned(),
        note: "approved".to_owned(),
        current_workspace_console_tab_id: Some(old_console.to_owned()),
        claimed_caller_tab_id: None,
        now_ms: 3_000,
    };
    let decision = service
        .review_delivery(&console_caller(ws, old_console), req.clone())
        .expect("initial authorized review");
    assert_eq!(decision.decision_id, "dec-qrev-retry");

    owner.mutate_tab("tab-qrev-retry", |t| {
        t.daemon_reachable = false;
    });
    assert!(
        service
            .review_delivery(&console_caller(ws, old_console), req.clone())
            .is_err(),
        "same-key review retry MUST NOT replay decision when daemon is unreachable"
    );

    owner.mutate_tab("tab-qrev-retry", |t| {
        t.daemon_reachable = true;
        t.workspace_console_tab_id = Some(new_console.to_owned());
    });
    assert!(
        service
            .review_delivery(&console_caller(ws, old_console), req)
            .is_err(),
        "same-key review retry from old console MUST NOT replay decision after console switch"
    );
}

#[test]
fn submit_rejects_after_lock_wait_when_worker_closed_reopened_replaced_unreachable_or_root_changed()
{
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    for mutate_kind in ["closed", "reopened", "replaced", "daemon", "root"] {
        let ws = format!("ws-qsub-{mutate_kind}");
        let console_id = "tab-console";
        let repo = TempDir::new(&format!("qsub-{mutate_kind}"));
        let other_repo = TempDir::new(&format!("qsub-other-{mutate_kind}"));
        let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/qsub");
        let (_, _) = init_repo_with_feature_branch(other_repo.path(), "feat/qsub");
        let tb = binding(
            "tab-qsub",
            AgentKind::Codex,
            603,
            Some("conv-qsub-old"),
            1,
            5,
        );
        let replacement = instance(AgentKind::Codex, 699, Some("conv-qsub-new"));
        let tab = live_tab(&ws, console_id, &tb, repo.path(), "feat/qsub");
        let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
        let resolver = Arc::new(ClosableFakeOwnerResolver::new(Arc::clone(&owner)));
        let service = Arc::new(TaskReceiptService::new_with_live_resolver(
            LockQueuedFakeStore::new(),
            Arc::clone(&resolver) as Arc<dyn LiveTargetResolver>,
        ));

        service
            .assign_task(
                &console_caller(&ws, console_id),
                &worker_target(&ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
                AssignRequest {
                    idempotency_key: "a-qsub".to_owned(),
                    task_id: "t-qsub".to_owned(),
                    assignment_id: "a-qsub".to_owned(),
                    worker_tab_id: tb.tab_id.clone(),
                    work_kind: WorkKind::CodeChange,
                    summary: "seed for queued submit".to_owned(),
                    claimed_caller_tab_id: None,
                    now_ms: 1_000,
                },
            )
            .expect("assign");

        let (start_tx, start_rx) = mpsc::channel::<()>();
        let (queued_tx, queued_rx) = mpsc::channel::<()>();
        service.store().set_on_write_enter(move || {
            queued_tx
                .send(())
                .expect("signal submit queued on task lock");
        });

        let svc_submit = Arc::clone(&service);
        let ws_submit = ws.clone();
        let tb_submit = tb.clone();
        let submit_root = repo.path().to_path_buf();
        let other_root = other_repo.path().to_path_buf();
        let rev = code_rev(repo.path(), "feat/qsub", &sha);
        let submit_result = std::thread::scope(|s| {
            let handle = s.spawn(move || {
                start_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("wait for lock holder");
                svc_submit.submit_report(
                    &worker_caller(&ws_submit, tb_submit, Some(&submit_root)),
                    SubmitReportRequest {
                        idempotency_key: "s-qsub-race".to_owned(),
                        task_id: "t-qsub".to_owned(),
                        assignment_id: "a-qsub".to_owned(),
                        delivery_id: "d-qsub-race".to_owned(),
                        report_kind: ReportKind::Delivery,
                        checked_revision: rev,
                        pr_hint: None,
                        checks: vec![],
                        evidence_refs: vec![],
                        unverified_parts: vec![],
                        summary: "racing submit".to_owned(),
                        claimed_caller_tab_id: None,
                        now_ms: 2_000,
                    },
                )
            });
            service
                .store()
                .with_serialized_read(|_| {
                    start_tx.send(()).expect("start queued submit");
                    queued_rx
                        .recv_timeout(Duration::from_secs(2))
                        .expect("submit reached task lock");
                    match mutate_kind {
                        "closed" => resolver.mark_closed(),
                        "reopened" => owner.mutate_tab("tab-qsub", |t| {
                            t.tab_reopen_epoch = 2;
                        }),
                        "replaced" => owner.mutate_tab("tab-qsub", |t| {
                            t.live_instance = Some(replacement);
                        }),
                        "daemon" => owner.mutate_tab("tab-qsub", |t| {
                            t.daemon_reachable = false;
                        }),
                        "root" => owner.mutate_tab("tab-qsub", |t| {
                            t.work_root = other_root;
                        }),
                        _ => unreachable!(),
                    }
                    Ok(())
                })
                .expect("hold task lock");
            handle.join().expect("join submit thread")
        });

        assert!(
            submit_result.is_err(),
            "case '{mutate_kind}' MUST reject submit_report after lock wait"
        );
        let task = service.get_task("default", "t-qsub").expect("task intact");
        assert_eq!(task.state, TaskState::Assigned, "case '{mutate_kind}'");
        assert_eq!(task.latest_delivery_id, None, "case '{mutate_kind}'");
        assert_eq!(
            service
                .store()
                .get_delivery("default", "d-qsub-race")
                .expect("get delivery"),
            None,
            "case '{mutate_kind}' MUST NOT persist delivery"
        );
        assert!(
            !service.store().has_idempotency_key("s-qsub-race"),
            "case '{mutate_kind}' MUST NOT leave an idempotency record"
        );
    }
}

#[test]
fn submit_retry_rejects_when_worker_state_invalidated() {
    let ws = "ws-qsub-retry";
    let console_id = "tab-console";
    let repo = TempDir::new("qsub-retry-repo");
    let other_repo = TempDir::new("qsub-retry-other");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/qsub-retry");
    let (_, _) = init_repo_with_feature_branch(other_repo.path(), "feat/qsub-retry");
    let tb = binding(
        "tab-qsub-retry",
        AgentKind::Claude,
        604,
        Some("conv-qsub-retry"),
        1,
        5,
    );
    let replacement = instance(AgentKind::Claude, 698, Some("conv-qsub-retry-new"));
    let tab = live_tab(ws, console_id, &tb, repo.path(), "feat/qsub-retry");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let resolver = Arc::new(ClosableFakeOwnerResolver::new(Arc::clone(&owner)));
    let service = TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&resolver) as Arc<dyn LiveTargetResolver>,
    );

    service
        .assign_task(
            &console_caller(ws, console_id),
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "a-qsub-retry".to_owned(),
                task_id: "t-qsub-retry".to_owned(),
                assignment_id: "a-qsub-retry".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
                work_kind: WorkKind::CodeChange,
                summary: "seed for submit retry".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign");

    let req = SubmitReportRequest {
        idempotency_key: "s-qsub-retry".to_owned(),
        task_id: "t-qsub-retry".to_owned(),
        assignment_id: "a-qsub-retry".to_owned(),
        delivery_id: "d-qsub-retry".to_owned(),
        report_kind: ReportKind::Delivery,
        checked_revision: code_rev(repo.path(), "feat/qsub-retry", &sha),
        pr_hint: None,
        checks: vec![],
        evidence_refs: vec![],
        unverified_parts: vec![],
        summary: "initial valid submit".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 2_000,
    };
    let worker = worker_caller(ws, tb.clone(), Some(repo.path()));
    let delivered = service
        .submit_report(&worker, req.clone())
        .expect("initial valid submit");
    assert_eq!(delivered.delivery_id, "d-qsub-retry");

    // 1. Daemon unreachable.
    owner.mutate_tab("tab-qsub-retry", |t| t.daemon_reachable = false);
    assert!(
        service.submit_report(&worker, req.clone()).is_err(),
        "submit retry MUST reject when daemon is unreachable"
    );
    owner.mutate_tab("tab-qsub-retry", |t| t.daemon_reachable = true);

    // 2. Tab reopened.
    owner.mutate_tab("tab-qsub-retry", |t| t.tab_reopen_epoch = 2);
    assert!(
        service.submit_report(&worker, req.clone()).is_err(),
        "submit retry MUST reject when tab was reopened"
    );
    owner.mutate_tab("tab-qsub-retry", |t| t.tab_reopen_epoch = 1);

    // 3. Instance replaced.
    owner.mutate_tab("tab-qsub-retry", |t| {
        t.live_instance = Some(replacement);
    });
    assert!(
        service.submit_report(&worker, req.clone()).is_err(),
        "submit retry MUST reject when live instance was replaced"
    );
    owner.mutate_tab("tab-qsub-retry", |t| {
        t.live_instance = Some(tb.instance.clone());
    });

    // 4. Work root changed.
    owner.mutate_tab("tab-qsub-retry", |t| {
        t.work_root = other_repo.path().to_path_buf();
    });
    assert!(
        service.submit_report(&worker, req.clone()).is_err(),
        "submit retry MUST reject when work root changed"
    );
    owner.mutate_tab("tab-qsub-retry", |t| {
        t.work_root = repo.path().to_path_buf();
    });

    // 5. Tab closed.
    resolver.mark_closed();
    assert!(
        service.submit_report(&worker, req.clone()).is_err(),
        "submit retry MUST reject when tab was closed"
    );
    resolver.reopen_flag_for_test();

    // Positive sanity: valid unchanged state still replays cleanly.
    assert_eq!(
        service
            .submit_report(&worker, req)
            .expect("valid retry replays"),
        delivered
    );
}

#[test]
fn submit_and_review_succeed_after_lock_wait_and_exact_retry_replays() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let ws = "ws-qsr-ok";
    let console_id = "tab-console";
    let repo = TempDir::new("qsr-ok-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/qsr-ok");
    let tb = binding(
        "tab-qsr-ok",
        AgentKind::Claude,
        605,
        Some("conv-qsr-ok"),
        1,
        5,
    );
    let tab = live_tab(ws, console_id, &tb, repo.path(), "feat/qsr-ok");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = Arc::new(TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    ));

    service
        .assign_task(
            &console_caller(ws, console_id),
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "a-qsr-ok".to_owned(),
                task_id: "t-qsr-ok".to_owned(),
                assignment_id: "a-qsr-ok".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
                work_kind: WorkKind::CodeChange,
                summary: "seed for valid submit and review".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign");

    let rev = code_rev(repo.path(), "feat/qsr-ok", &sha);
    let rev_key = rev.key();
    let submit_req = SubmitReportRequest {
        idempotency_key: "s-qsr-ok".to_owned(),
        task_id: "t-qsr-ok".to_owned(),
        assignment_id: "a-qsr-ok".to_owned(),
        delivery_id: "d-qsr-ok".to_owned(),
        report_kind: ReportKind::Delivery,
        checked_revision: rev,
        pr_hint: None,
        checks: vec![],
        evidence_refs: vec![],
        unverified_parts: vec![],
        summary: "valid submit after lock wait".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 2_000,
    };

    // Submit after lock wait succeeds and exact retry replays.
    let (s_start_tx, s_start_rx) = mpsc::channel::<()>();
    let (s_queued_tx, s_queued_rx) = mpsc::channel::<()>();
    service.store().set_on_write_enter(move || {
        s_queued_tx
            .send(())
            .expect("signal submit queued on task lock");
    });
    let svc_s = Arc::clone(&service);
    let tb_s = tb.clone();
    let root_s = repo.path().to_path_buf();
    let submit_req_thread = submit_req.clone();
    let delivered = std::thread::scope(|s| {
        let handle = s.spawn(move || {
            s_start_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for lock holder");
            svc_s.submit_report(&worker_caller(ws, tb_s, Some(&root_s)), submit_req_thread)
        });
        service
            .store()
            .with_serialized_read(|_| {
                s_start_tx.send(()).expect("start queued submit");
                s_queued_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("submit reached task lock");
                Ok(())
            })
            .expect("hold task lock");
        handle.join().expect("join submit thread")
    })
    .expect("valid submit after lock wait must succeed");
    assert_eq!(
        service
            .submit_report(&worker_caller(ws, tb, Some(repo.path())), submit_req)
            .expect("exact submit retry replays"),
        delivered
    );

    // Review after lock wait succeeds and exact retry replays.
    let review_req = ReviewRequest {
        idempotency_key: "r-qsr-ok".to_owned(),
        decision_id: "dec-qsr-ok".to_owned(),
        task_id: "t-qsr-ok".to_owned(),
        assignment_id: "a-qsr-ok".to_owned(),
        delivery_id: "d-qsr-ok".to_owned(),
        reviewed_revision_key: rev_key,
        verdict: ReviewVerdict::Accept,
        reason_code: "ok".to_owned(),
        note: "approved".to_owned(),
        current_workspace_console_tab_id: Some(console_id.to_owned()),
        claimed_caller_tab_id: None,
        now_ms: 3_000,
    };
    let (r_start_tx, r_start_rx) = mpsc::channel::<()>();
    let (r_queued_tx, r_queued_rx) = mpsc::channel::<()>();
    service.store().set_on_write_enter(move || {
        r_queued_tx
            .send(())
            .expect("signal review queued on task lock");
    });
    let svc_r = Arc::clone(&service);
    let review_req_thread = review_req.clone();
    let decided = std::thread::scope(|s| {
        let handle = s.spawn(move || {
            r_start_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for lock holder");
            svc_r.review_delivery(&console_caller(ws, console_id), review_req_thread)
        });
        service
            .store()
            .with_serialized_read(|_| {
                r_start_tx.send(()).expect("start queued review");
                r_queued_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("review reached task lock");
                Ok(())
            })
            .expect("hold task lock");
        handle.join().expect("join review thread")
    })
    .expect("valid review after lock wait must succeed");
    assert_eq!(
        service
            .review_delivery(&console_caller(ws, console_id), review_req)
            .expect("exact review retry replays"),
        decided
    );
    assert_eq!(
        service.get_task("default", "t-qsr-ok").unwrap().state,
        TaskState::Accepted
    );
}

#[test]
fn submit_rejects_mismatched_work_kind_and_revision_in_both_directions() {
    let ws = "ws-wk-mismatch";
    let console_id = "tab-console";
    let repo = TempDir::new("wk-mismatch-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/wk-mismatch");
    let artifact_bytes = b"approved spec\n";
    fs::write(repo.path().join("spec.md"), artifact_bytes).expect("write spec");
    let artifact_sha = sha256_hex(artifact_bytes);

    let tb_code = binding(
        "tab-wk-code",
        AgentKind::Claude,
        701,
        Some("conv-wk-c"),
        1,
        5,
    );
    let tb_doc = binding("tab-wk-doc", AgentKind::Agy, 702, Some("conv-wk-d"), 1, 5);
    let service = TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        live_owner(vec![
            live_tab(ws, console_id, &tb_code, repo.path(), "feat/wk-mismatch"),
            live_tab(ws, console_id, &tb_doc, repo.path(), "feat/wk-mismatch"),
        ]),
    );

    let code_revision = code_rev(repo.path(), "feat/wk-mismatch", &sha);
    let artifact_revision = CheckedRevision::Artifact {
        workspace_root: repo.path().to_path_buf(),
        relative_path: PathBuf::from("spec.md"),
        sha256: artifact_sha,
    };

    service
        .assign_task(
            &console_caller(ws, console_id),
            &worker_target(
                ws,
                &tb_code.tab_id,
                Some(tb_code.clone()),
                Some(repo.path()),
            ),
            AssignRequest {
                idempotency_key: "a-wk-code".to_owned(),
                task_id: "t-wk-code".to_owned(),
                assignment_id: "a-wk-code".to_owned(),
                worker_tab_id: tb_code.tab_id.clone(),
                work_kind: WorkKind::CodeChange,
                summary: "code change task".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign code task");
    service
        .assign_task(
            &console_caller(ws, console_id),
            &worker_target(ws, &tb_doc.tab_id, Some(tb_doc.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "a-wk-doc".to_owned(),
                task_id: "t-wk-doc".to_owned(),
                assignment_id: "a-wk-doc".to_owned(),
                worker_tab_id: tb_doc.tab_id.clone(),
                work_kind: WorkKind::NonCode,
                summary: "non-code task".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign non-code task");

    // Direction 1: CodeChange task MUST reject Artifact delivery.
    let err_code = service.submit_report(
        &worker_caller(ws, tb_code.clone(), Some(repo.path())),
        SubmitReportRequest {
            idempotency_key: "s-wk-code-bad".to_owned(),
            task_id: "t-wk-code".to_owned(),
            assignment_id: "a-wk-code".to_owned(),
            delivery_id: "d-wk-code-bad".to_owned(),
            report_kind: ReportKind::Delivery,
            checked_revision: artifact_revision.clone(),
            pr_hint: None,
            checks: vec![],
            evidence_refs: vec![],
            unverified_parts: vec![],
            summary: "artifact for code task".to_owned(),
            claimed_caller_tab_id: None,
            now_ms: 2_000,
        },
    );
    assert!(
        err_code.is_err(),
        "CodeChange task MUST reject NonCode Artifact delivery"
    );
    let code_task = service.get_task("default", "t-wk-code").expect("code task");
    assert_eq!(code_task.state, TaskState::Assigned);
    assert_eq!(code_task.latest_delivery_id, None);
    assert_eq!(
        service
            .store()
            .get_delivery("default", "d-wk-code-bad")
            .expect("get delivery"),
        None
    );
    assert!(!service.store().has_idempotency_key("s-wk-code-bad"));

    // Direction 2: NonCode task MUST reject Code delivery.
    let err_doc = service.submit_report(
        &worker_caller(ws, tb_doc.clone(), Some(repo.path())),
        SubmitReportRequest {
            idempotency_key: "s-wk-doc-bad".to_owned(),
            task_id: "t-wk-doc".to_owned(),
            assignment_id: "a-wk-doc".to_owned(),
            delivery_id: "d-wk-doc-bad".to_owned(),
            report_kind: ReportKind::Delivery,
            checked_revision: code_revision.clone(),
            pr_hint: None,
            checks: vec![],
            evidence_refs: vec![],
            unverified_parts: vec![],
            summary: "code for non-code task".to_owned(),
            claimed_caller_tab_id: None,
            now_ms: 2_000,
        },
    );
    assert!(
        err_doc.is_err(),
        "NonCode task MUST reject CodeChange Code delivery"
    );
    let doc_task = service.get_task("default", "t-wk-doc").expect("doc task");
    assert_eq!(doc_task.state, TaskState::Assigned);
    assert_eq!(doc_task.latest_delivery_id, None);
    assert_eq!(
        service
            .store()
            .get_delivery("default", "d-wk-doc-bad")
            .expect("get delivery"),
        None
    );
    assert!(!service.store().has_idempotency_key("s-wk-doc-bad"));

    // Positive controls: matching kinds submit cleanly.
    service
        .submit_report(
            &worker_caller(ws, tb_code, Some(repo.path())),
            SubmitReportRequest {
                idempotency_key: "s-wk-code-ok".to_owned(),
                task_id: "t-wk-code".to_owned(),
                assignment_id: "a-wk-code".to_owned(),
                delivery_id: "d-wk-code-ok".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: code_revision,
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "matching code delivery".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2_500,
            },
        )
        .expect("matching CodeChange delivery succeeds");
    service
        .submit_report(
            &worker_caller(ws, tb_doc, Some(repo.path())),
            SubmitReportRequest {
                idempotency_key: "s-wk-doc-ok".to_owned(),
                task_id: "t-wk-doc".to_owned(),
                assignment_id: "a-wk-doc".to_owned(),
                delivery_id: "d-wk-doc-ok".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: artifact_revision,
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "matching artifact delivery".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2_500,
            },
        )
        .expect("matching NonCode delivery succeeds");
}

#[test]
fn evaluator_and_store_reject_stored_work_kind_revision_mismatch() {
    let ws = "ws-wk-stored";
    let console_id = "tab-console";
    let repo = TempDir::new("wk-stored-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/wk-stored");
    let artifact_bytes = fs::read(repo.path().join("README.md")).expect("read tracked README.md");
    assert_eq!(artifact_bytes, b"base\n");
    let artifact_sha = sha256_hex(&artifact_bytes);

    let tb_code = binding(
        "tab-wks-code",
        AgentKind::Claude,
        703,
        Some("conv-wks-c"),
        1,
        5,
    );
    let tb_doc = binding(
        "tab-wks-doc",
        AgentKind::Codex,
        704,
        Some("conv-wks-d"),
        1,
        5,
    );
    let tab_code = live_tab(ws, console_id, &tb_code, repo.path(), "feat/wk-stored");
    let tab_doc = live_tab(ws, console_id, &tb_doc, repo.path(), "feat/wk-stored");
    let verifier = MapPrVerifier::new(vec![(
        "feat/wk-stored",
        PrLookupOutcome::Merged {
            pr_number: 1703,
            head_oid: sha.clone(),
        },
    )]);

    let code_revision = code_rev(repo.path(), "feat/wk-stored", &sha);
    let artifact_revision = CheckedRevision::Artifact {
        workspace_root: repo.path().to_path_buf(),
        relative_path: PathBuf::from("README.md"),
        sha256: artifact_sha,
    };

    let seed = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![tab_code.clone(), tab_doc.clone()]),
    );
    assign_submit_accept(
        &seed,
        console_id,
        ws,
        "t-wks-code",
        "a-wks-code",
        "d-wks-code",
        &tb_code,
        code_revision.clone(),
    );
    assign_submit_accept(
        &seed,
        console_id,
        ws,
        "t-wks-doc",
        "a-wks-doc",
        "d-wks-doc",
        &tb_doc,
        artifact_revision.clone(),
    );

    // Positive control: both matching stored tasks are eligible.
    let ok_snap = evaluate_candidates(&seed, &verifier, &[tab_code.clone(), tab_doc.clone()]);
    assert!(ok_snap.store_error.is_none());
    assert_eq!(ok_snap.eligible.len(), 2);

    let base_json = seed.store().snapshot_json().expect("base snapshot json");

    // Case A: stored CodeChange task carrying an Artifact delivery & decision.
    let store_a = MemoryStore::restore_from_json(&base_json).expect("restore A");
    let art_key = artifact_revision.key();
    store_a.mutate_snapshot_for_test(|snap| {
        if let Some(d) = snap
            .deliveries
            .get_mut("default")
            .and_then(|m| m.get_mut("d-wks-code"))
        {
            d.checked_revision = artifact_revision;
        }
        if let Some(dec) = snap
            .decisions
            .get_mut("default")
            .and_then(|m| m.get_mut("dec-d-wks-code"))
        {
            dec.reviewed_revision_key = art_key;
        }
    });
    let svc_a = TaskReceiptService::new_with_live_resolver(
        store_a,
        live_owner(vec![tab_code.clone(), tab_doc.clone()]),
    );
    let snap_a = evaluate_candidates(&svc_a, &verifier, &[tab_code.clone(), tab_doc.clone()]);
    assert!(
        snap_a.store_error.is_some() || !snap_a.eligible.iter().any(|e| e.tab_id == "tab-wks-code"),
        "stored CodeChange task with Artifact delivery MUST NOT be close-eligible"
    );

    // Case B: stored NonCode task carrying a Code delivery & decision.
    let store_b = MemoryStore::restore_from_json(&base_json).expect("restore B");
    let code_key = code_revision.key();
    store_b.mutate_snapshot_for_test(|snap| {
        if let Some(d) = snap
            .deliveries
            .get_mut("default")
            .and_then(|m| m.get_mut("d-wks-doc"))
        {
            d.checked_revision = code_revision;
        }
        if let Some(dec) = snap
            .decisions
            .get_mut("default")
            .and_then(|m| m.get_mut("dec-d-wks-doc"))
        {
            dec.reviewed_revision_key = code_key;
        }
    });
    let svc_b = TaskReceiptService::new_with_live_resolver(
        store_b,
        live_owner(vec![tab_code.clone(), tab_doc.clone()]),
    );
    let snap_b = evaluate_candidates(&svc_b, &verifier, &[tab_code, tab_doc]);
    assert!(
        snap_b.store_error.is_some() || !snap_b.eligible.iter().any(|e| e.tab_id == "tab-wks-doc"),
        "stored NonCode task with Code delivery MUST NOT be close-eligible"
    );
}

#[test]
fn review_rejects_after_lock_wait_when_worker_state_changes_with_same_console() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    for (verdict_label, verdict) in [
        ("accept", ReviewVerdict::Accept),
        ("return", ReviewVerdict::Return),
    ] {
        for mutate_kind in [
            "instance_replaced",
            "conversation_changed",
            "reopened",
            "agent_started_us_changed",
            "work_root_changed",
        ] {
            let ws = format!("ws-qrevw-{verdict_label}-{mutate_kind}");
            let console_id = "tab-console";
            let repo = TempDir::new(&format!("qrevw-{verdict_label}-{mutate_kind}"));
            let other_repo = TempDir::new(&format!("qrevw-other-{verdict_label}-{mutate_kind}"));
            let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/qrevw");
            let (_, _) = init_repo_with_feature_branch(other_repo.path(), "feat/qrevw");
            let tb = binding(
                "tab-qrevw",
                AgentKind::Claude,
                705,
                Some("conv-qrevw-old"),
                1,
                5,
            );
            let replacement = instance(AgentKind::Claude, 799, Some("conv-qrevw-new"));
            let tab = live_tab(&ws, console_id, &tb, repo.path(), "feat/qrevw");
            let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
            let service = Arc::new(TaskReceiptService::new_with_live_resolver(
                LockQueuedFakeStore::new(),
                Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
            ));

            service
                .assign_task(
                    &console_caller(&ws, console_id),
                    &worker_target(&ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
                    AssignRequest {
                        idempotency_key: "a-qrevw".to_owned(),
                        task_id: "t-qrevw".to_owned(),
                        assignment_id: "a-qrevw".to_owned(),
                        worker_tab_id: tb.tab_id.clone(),
                        work_kind: WorkKind::CodeChange,
                        summary: "seed for queued review worker check".to_owned(),
                        claimed_caller_tab_id: None,
                        now_ms: 1_000,
                    },
                )
                .expect("assign");
            let rev = code_rev(repo.path(), "feat/qrevw", &sha);
            let rev_key = rev.key();
            service
                .submit_report(
                    &worker_caller(&ws, tb, Some(repo.path())),
                    SubmitReportRequest {
                        idempotency_key: "s-qrevw".to_owned(),
                        task_id: "t-qrevw".to_owned(),
                        assignment_id: "a-qrevw".to_owned(),
                        delivery_id: "d-qrevw".to_owned(),
                        report_kind: ReportKind::Delivery,
                        checked_revision: rev,
                        pr_hint: None,
                        checks: vec![],
                        evidence_refs: vec![],
                        unverified_parts: vec![],
                        summary: "submitted delivery".to_owned(),
                        claimed_caller_tab_id: None,
                        now_ms: 2_000,
                    },
                )
                .expect("submit");

            let (start_tx, start_rx) = mpsc::channel::<()>();
            let (queued_tx, queued_rx) = mpsc::channel::<()>();
            service.store().set_on_write_enter(move || {
                queued_tx
                    .send(())
                    .expect("signal review queued on task lock");
            });

            let svc_review = Arc::clone(&service);
            let ws_review = ws.clone();
            let rev_key_thread = rev_key.clone();
            let other_root = other_repo.path().to_path_buf();
            let review_result = std::thread::scope(|s| {
                let handle = s.spawn(move || {
                    start_rx
                        .recv_timeout(Duration::from_secs(2))
                        .expect("wait for lock holder");
                    svc_review.review_delivery(
                        &console_caller(&ws_review, console_id),
                        ReviewRequest {
                            idempotency_key: "r-qrevw-race".to_owned(),
                            decision_id: "dec-qrevw-race".to_owned(),
                            task_id: "t-qrevw".to_owned(),
                            assignment_id: "a-qrevw".to_owned(),
                            delivery_id: "d-qrevw".to_owned(),
                            reviewed_revision_key: rev_key_thread,
                            verdict,
                            reason_code: "check".to_owned(),
                            note: "racing review".to_owned(),
                            current_workspace_console_tab_id: Some(console_id.to_owned()),
                            claimed_caller_tab_id: None,
                            now_ms: 3_000,
                        },
                    )
                });
                service
                    .store()
                    .with_serialized_read(|_| {
                        start_tx.send(()).expect("start queued review");
                        queued_rx
                            .recv_timeout(Duration::from_secs(2))
                            .expect("review reached task lock");
                        owner.mutate_tab("tab-qrevw", |t| match mutate_kind {
                            "instance_replaced" => t.live_instance = Some(replacement),
                            "conversation_changed" => {
                                if let Some(inst) = &mut t.live_instance {
                                    inst.conversation_id = Some("conv-qrevw-other".to_owned());
                                }
                            }
                            "reopened" => t.tab_reopen_epoch = 2,
                            "agent_started_us_changed" => {
                                if let Some(inst) = &mut t.live_instance {
                                    inst.agent_started_us += 1;
                                }
                            }
                            "work_root_changed" => t.work_root = other_root,
                            _ => unreachable!(),
                        });
                        Ok(())
                    })
                    .expect("hold task lock");
                handle.join().expect("join review thread")
            });

            assert!(
                review_result.is_err(),
                "case '{verdict_label}/{mutate_kind}' MUST reject review_delivery when worker changed"
            );
            let task = service.get_task("default", "t-qrevw").expect("task intact");
            assert_eq!(
                task.state,
                TaskState::Submitted,
                "case '{verdict_label}/{mutate_kind}'"
            );
            assert_eq!(
                task.latest_decision_id, None,
                "case '{verdict_label}/{mutate_kind}'"
            );
            let delivery = service
                .store()
                .get_delivery("default", "d-qrevw")
                .expect("get delivery")
                .expect("delivery intact");
            assert!(
                !delivery.returned_terminal,
                "case '{verdict_label}/{mutate_kind}'"
            );
            assert_eq!(
                service
                    .store()
                    .get_decision("default", "dec-qrevw-race")
                    .expect("get decision"),
                None,
                "case '{verdict_label}/{mutate_kind}' MUST NOT persist decision"
            );
            assert!(
                !service.store().has_idempotency_key("r-qrevw-race"),
                "case '{verdict_label}/{mutate_kind}' MUST NOT leave an idempotency record"
            );
        }
    }
}

#[test]
fn review_retry_rejects_when_worker_state_changes_with_same_console() {
    let ws = "ws-qrevw-retry";
    let console_id = "tab-console";
    let repo = TempDir::new("qrevw-retry-repo");
    let other_repo = TempDir::new("qrevw-retry-other");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/qrevw-retry");
    let (_, _) = init_repo_with_feature_branch(other_repo.path(), "feat/qrevw-retry");
    let tb = binding(
        "tab-qrevw-retry",
        AgentKind::Agy,
        706,
        Some("conv-qrevw-retry"),
        1,
        5,
    );
    let replacement = instance(AgentKind::Agy, 798, Some("conv-qrevw-retry-new"));
    let tab = live_tab(ws, console_id, &tb, repo.path(), "feat/qrevw-retry");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    );

    service
        .assign_task(
            &console_caller(ws, console_id),
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "a-qrevw-retry".to_owned(),
                task_id: "t-qrevw-retry".to_owned(),
                assignment_id: "a-qrevw-retry".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
                work_kind: WorkKind::CodeChange,
                summary: "seed for review retry worker check".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign");
    let rev = code_rev(repo.path(), "feat/qrevw-retry", &sha);
    let rev_key = rev.key();
    service
        .submit_report(
            &worker_caller(ws, tb.clone(), Some(repo.path())),
            SubmitReportRequest {
                idempotency_key: "s-qrevw-retry".to_owned(),
                task_id: "t-qrevw-retry".to_owned(),
                assignment_id: "a-qrevw-retry".to_owned(),
                delivery_id: "d-qrevw-retry".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: rev,
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "submitted".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2_000,
            },
        )
        .expect("submit");

    let req = ReviewRequest {
        idempotency_key: "r-qrevw-retry".to_owned(),
        decision_id: "dec-qrevw-retry".to_owned(),
        task_id: "t-qrevw-retry".to_owned(),
        assignment_id: "a-qrevw-retry".to_owned(),
        delivery_id: "d-qrevw-retry".to_owned(),
        reviewed_revision_key: rev_key,
        verdict: ReviewVerdict::Accept,
        reason_code: "ok".to_owned(),
        note: "approved".to_owned(),
        current_workspace_console_tab_id: Some(console_id.to_owned()),
        claimed_caller_tab_id: None,
        now_ms: 3_000,
    };
    let decision = service
        .review_delivery(&console_caller(ws, console_id), req.clone())
        .expect("initial authorized review");
    assert_eq!(decision.decision_id, "dec-qrevw-retry");

    // 1. Instance replaced.
    owner.mutate_tab("tab-qrevw-retry", |t| {
        t.live_instance = Some(replacement);
    });
    assert!(
        service
            .review_delivery(&console_caller(ws, console_id), req.clone())
            .is_err(),
        "review retry MUST reject when worker instance was replaced"
    );
    owner.mutate_tab("tab-qrevw-retry", |t| {
        t.live_instance = Some(tb.instance.clone());
    });

    // 2. Conversation changed.
    owner.mutate_tab("tab-qrevw-retry", |t| {
        if let Some(inst) = &mut t.live_instance {
            inst.conversation_id = Some("conv-qrevw-other".to_owned());
        }
    });
    assert!(
        service
            .review_delivery(&console_caller(ws, console_id), req.clone())
            .is_err(),
        "review retry MUST reject when worker conversation changed"
    );
    owner.mutate_tab("tab-qrevw-retry", |t| {
        t.live_instance = Some(tb.instance.clone());
    });

    // 3. Reopened.
    owner.mutate_tab("tab-qrevw-retry", |t| t.tab_reopen_epoch = 2);
    assert!(
        service
            .review_delivery(&console_caller(ws, console_id), req.clone())
            .is_err(),
        "review retry MUST reject when worker tab reopened"
    );
    owner.mutate_tab("tab-qrevw-retry", |t| t.tab_reopen_epoch = 1);

    // 4. Process start time changed.
    owner.mutate_tab("tab-qrevw-retry", |t| {
        if let Some(inst) = &mut t.live_instance {
            inst.agent_started_us += 1;
        }
    });
    assert!(
        service
            .review_delivery(&console_caller(ws, console_id), req.clone())
            .is_err(),
        "review retry MUST reject when worker agent_started_us changed"
    );
    owner.mutate_tab("tab-qrevw-retry", |t| {
        t.live_instance = Some(tb.instance.clone());
    });

    // 5. Work root changed.
    owner.mutate_tab("tab-qrevw-retry", |t| {
        t.work_root = other_repo.path().to_path_buf();
    });
    assert!(
        service
            .review_delivery(&console_caller(ws, console_id), req.clone())
            .is_err(),
        "review retry MUST reject when worker work_root changed"
    );
    owner.mutate_tab("tab-qrevw-retry", |t| {
        t.work_root = repo.path().to_path_buf();
    });

    // Positive control: unchanged valid worker & same console still replay cached decision.
    assert_eq!(
        service
            .review_delivery(&console_caller(ws, console_id), req)
            .expect("valid review retry replays"),
        decision
    );
}

#[test]
fn non_code_artifact_inside_nested_dirty_git_repo_is_retained() {
    // Case A: outer root is NOT a git repo; artifact lives inside a nested git repo.
    let outer_non_repo = TempDir::new("nested-non-repo");
    fs::set_permissions(outer_non_repo.path(), fs::Permissions::from_mode(0o700))
        .expect("chmod 0700");
    let nested_a = outer_non_repo.path().join("nested");
    let (_, _) = init_repo_with_feature_branch(&nested_a, "feat/nested-a");
    let bytes_a = b"nested spec A\n";
    let sha_a = sha256_hex(bytes_a);
    fs::write(nested_a.join("spec.md"), bytes_a).expect("write spec A");
    git(&nested_a, &["add", "spec.md"]);
    git(&nested_a, &["commit", "-m", "track spec A"]);

    // Positive control: clean nested git repo with matching SHA passes.
    assert!(
        verify_non_code_artifact(outer_non_repo.path(), Path::new("nested/spec.md"), &sha_a)
            .is_empty()
    );

    // Untracked file inside nested repo MUST retain despite matching artifact SHA.
    fs::write(nested_a.join("wip.tmp"), "dirty\n").expect("write untracked");
    let dirty_a =
        verify_non_code_artifact(outer_non_repo.path(), Path::new("nested/spec.md"), &sha_a);
    assert!(
        dirty_a.contains(&RetentionReason::DirtyWorktree),
        "expected DirtyWorktree for untracked file in nested repo, got {dirty_a:?}"
    );
    fs::remove_file(nested_a.join("wip.tmp")).expect("rm untracked");

    // Case B: outer root IS a clean git repo; artifact lives inside a separate nested git repo.
    let outer_repo = TempDir::new("nested-outer-repo");
    fs::set_permissions(outer_repo.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let (_, _) = init_repo_with_feature_branch(outer_repo.path(), "feat/outer-clean");
    fs::write(outer_repo.path().join(".gitignore"), "nested/\n").expect("gitignore nested");
    git(outer_repo.path(), &["add", ".gitignore"]);
    git(outer_repo.path(), &["commit", "-m", "ignore nested"]);

    let nested_b = outer_repo.path().join("nested");
    let (_, _) = init_repo_with_feature_branch(&nested_b, "feat/nested-b");
    let bytes_b = b"nested spec B\n";
    let sha_b = sha256_hex(bytes_b);
    fs::write(nested_b.join("spec.md"), bytes_b).expect("write spec B");
    fs::write(nested_b.join("other.md"), "clean\n").expect("write other B");
    git(&nested_b, &["add", "spec.md", "other.md"]);
    git(&nested_b, &["commit", "-m", "track spec B and other B"]);

    // Positive control: both outer and nested repos clean.
    assert!(
        verify_non_code_artifact(outer_repo.path(), Path::new("nested/spec.md"), &sha_b).is_empty()
    );

    // Uncommitted modification to another tracked file inside nested repo MUST retain.
    fs::write(nested_b.join("other.md"), "modified\n").expect("modify other B");
    let dirty_b = verify_non_code_artifact(outer_repo.path(), Path::new("nested/spec.md"), &sha_b);
    assert!(
        dirty_b.contains(&RetentionReason::DirtyWorktree),
        "expected DirtyWorktree for modified file in nested repo, got {dirty_b:?}"
    );
}

#[test]
fn cli_pr_verifier_preserves_remote_host_and_rejects_wrong_or_unsupported_host() {
    let dir = TempDir::new("remote-host");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    let repo_a = dir.path().join("repo-a");
    let (_, sha_a) = init_repo_with_feature_branch(&repo_a, "feat/host");
    git(
        &repo_a,
        &[
            "remote",
            "add",
            "origin",
            "https://gitlab-a.example.invalid/example-group/demo-repo.git",
        ],
    );

    let repo_b = dir.path().join("repo-b");
    let (_, sha_b) = init_repo_with_feature_branch(&repo_b, "feat/host");
    git(
        &repo_b,
        &[
            "remote",
            "add",
            "origin",
            "https://gitlab-b.example.invalid/example-group/demo-repo.git",
        ],
    );

    let repo_unsupported = dir.path().join("repo-unsupported");
    let (_, _) = init_repo_with_feature_branch(&repo_unsupported, "feat/host");
    git(
        &repo_unsupported,
        &[
            "remote",
            "add",
            "origin",
            "https://ghe.example.invalid/example-org/demo-repo.git",
        ],
    );

    let argv_log = dir.path().join("glab-argv.log");
    let glab_stub = write_stub_script(
        dir.path(),
        "glab-host-stub",
        &format!(
            r#"echo "$*" >> "{log}"
case "$*" in
  *gitlab-a.example.invalid*projects/example-group%2Fdemo-repo*)
    echo '{{"id":101,"path_with_namespace":"example-group/demo-repo"}}'
    ;;
  *gitlab-a.example.invalid*merge_requests*)
    echo '[{{"iid":11,"state":"merged","draft":false,"source_branch":"feat/host","source_project_id":101,"target_project_id":101,"sha":"{sha_a}"}}]'
    ;;
  *gitlab-b.example.invalid*projects/example-group%2Fdemo-repo*)
    echo '{{"id":202,"path_with_namespace":"example-group/demo-repo"}}'
    ;;
  *gitlab-b.example.invalid*merge_requests*)
    echo '[{{"iid":22,"state":"merged","draft":false,"source_branch":"feat/host","source_project_id":202,"target_project_id":202,"sha":"{sha_b}"}}]'
    ;;
  *projects/example-group%2Fdemo-repo*)
    echo '{{"id":999,"path_with_namespace":"example-group/demo-repo"}}'
    ;;
  *merge_requests*)
    echo '[{{"iid":99,"state":"merged","draft":false,"source_branch":"feat/host","source_project_id":999,"target_project_id":999,"sha":"{sha_a}"}}]'
    ;;
  *)
    echo '[]'
    ;;
esac"#,
            log = argv_log.display(),
            sha_a = sha_a,
            sha_b = sha_b,
        ),
    );
    let verifier = CliPrVerifier {
        gh_path: dir.path().join("no-gh"),
        glab_path: glab_stub,
        search_path: vec![dir.path().to_path_buf()],
        page_size: 20,
        max_pages: 3,
        timeout: std::time::Duration::from_secs(2),
    };

    assert_eq!(
        verifier.check_branch(
            &repo_a,
            "feat/host",
            Some(&PrHint {
                provider: PrProvider::GitLab,
                number: 11,
            }),
        ),
        PrLookupOutcome::Merged {
            pr_number: 11,
            head_oid: sha_a,
        },
        "repo_a must be checked explicitly against gitlab-a.example.invalid"
    );
    assert_eq!(
        verifier.check_branch(
            &repo_b,
            "feat/host",
            Some(&PrHint {
                provider: PrProvider::GitLab,
                number: 22,
            }),
        ),
        PrLookupOutcome::Merged {
            pr_number: 22,
            head_oid: sha_b,
        },
        "repo_b must be checked explicitly against gitlab-b.example.invalid"
    );

    let logged = fs::read_to_string(&argv_log).expect("read argv log");
    assert!(
        logged.contains("gitlab-a.example.invalid") && logged.contains("gitlab-b.example.invalid"),
        "glab stub argv MUST carry each parsed remote host explicitly, got:\n{logged}"
    );

    assert_eq!(
        verifier.check_branch(
            &repo_unsupported,
            "feat/host",
            Some(&PrHint {
                provider: PrProvider::GitHub,
                number: 10,
            }),
        ),
        PrLookupOutcome::Failed(PrFailure::InvalidRemote),
        "unsupported or mismatched host MUST fail conservatively with InvalidRemote"
    );
}

#[test]
fn cli_pr_verifier_times_out_when_grandchild_holds_pipe_after_parent_exits() {
    let dir = TempDir::new("grandchild-pipe");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let repo = dir.path().join("repo");
    let (_, _) = init_repo_with_feature_branch(&repo, "feat/pipe");
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example-org/demo-repo.git",
        ],
    );

    let preflight_file = dir.path().join("preflight.done");
    let parent_started_file = dir.path().join("parent.started");
    let parent_exiting_file = dir.path().join("parent.exiting");
    let ready_file = dir.path().join("grandchild.ready");
    let release_file = dir.path().join("grandchild.release");
    let done_file = dir.path().join("grandchild.done");
    let gh_grandchild = write_stub_script(
        dir.path(),
        "gh-grandchild",
        &format!(
            r#"if [ ! -f "{preflight}" ]; then
  echo preflight > "{preflight}"
  echo '[]'
  exit 0
fi
echo started > "{started}"
(
  trap '' HUP
  echo ready > "{ready}"
  i=0
  while [ "$i" -lt 50 ]; do
    if [ -f "{release}" ]; then
      break
    fi
    /bin/sleep 0.02
    i=$((i + 1))
  done
  echo done > "{done}"
) &
w=0
while [ ! -f "{ready}" ] && [ "$w" -lt 10 ]; do
  /bin/sleep 0.005
  w=$((w + 1))
done
if [ ! -f "{ready}" ]; then
  exit 2
fi
echo exiting > "{exiting}"
exit 0"#,
            preflight = preflight_file.display(),
            started = parent_started_file.display(),
            ready = ready_file.display(),
            release = release_file.display(),
            done = done_file.display(),
            exiting = parent_exiting_file.display(),
        ),
    );
    let preflight_verifier = CliPrVerifier {
        gh_path: gh_grandchild.clone(),
        glab_path: dir.path().join("no-glab"),
        search_path: vec![dir.path().to_path_buf()],
        page_size: 20,
        max_pages: 2,
        timeout: std::time::Duration::from_secs(2),
    };
    let preflight_outcome = preflight_verifier.check_branch(
        &repo,
        "feat/pipe",
        Some(&PrHint {
            provider: PrProvider::GitHub,
            number: 1,
        }),
    );
    assert_eq!(
        preflight_outcome,
        PrLookupOutcome::NotFound,
        "preflight must prove the fake gh executable launches and returns []"
    );
    assert!(
        preflight_file.exists() && !parent_started_file.exists() && !ready_file.exists(),
        "preflight must only write preflight marker without starting grandchild"
    );

    let verifier = CliPrVerifier {
        gh_path: gh_grandchild,
        glab_path: dir.path().join("no-glab"),
        search_path: vec![dir.path().to_path_buf()],
        page_size: 20,
        max_pages: 2,
        timeout: std::time::Duration::from_millis(150),
    };

    let start = std::time::Instant::now();
    let outcome = verifier.check_branch(
        &repo,
        "feat/pipe",
        Some(&PrHint {
            provider: PrProvider::GitHub,
            number: 1,
        }),
    );
    let elapsed = start.elapsed();

    // Release the pipe-holder grandchild and wait boundedly for its own done marker.
    let _ = fs::write(&release_file, b"release\n");
    let wait_deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
    while !done_file.exists() && std::time::Instant::now() < wait_deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    let state = format!(
        "started={}, ready={}, exiting={}, done={}, elapsed={elapsed:?}, outcome={outcome:?}",
        parent_started_file.exists(),
        ready_file.exists(),
        parent_exiting_file.exists(),
        done_file.exists(),
    );
    assert!(
        parent_started_file.exists(),
        "missing parent.started: {state}"
    );
    assert!(ready_file.exists(), "missing grandchild.ready: {state}");
    assert!(
        parent_exiting_file.exists(),
        "missing parent.exiting: {state}"
    );
    assert!(done_file.exists(), "missing grandchild.done: {state}");
    assert_eq!(
        outcome,
        PrLookupOutcome::Failed(PrFailure::Timeout),
        "grandchild holding stdout/stderr after parent exit MUST time out conservatively ({state})"
    );
    assert!(
        elapsed < std::time::Duration::from_millis(700),
        "timeout MUST return within budget without waiting for grandchild sleep ({state})"
    );
}

#[test]
fn cli_pr_verifier_handles_port_ambiguous_label_and_custom_gitlab_host() {
    let dir = TempDir::new("remote-extra");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    let repo_port = dir.path().join("repo-port");
    let (_, sha_port) = init_repo_with_feature_branch(&repo_port, "feat/extra");
    git(
        &repo_port,
        &[
            "remote",
            "add",
            "origin",
            "https://gitlab.example.invalid:8443/example-group/demo-repo.git",
        ],
    );

    let repo_ambig = dir.path().join("repo-ambig");
    let (_, sha_ambig) = init_repo_with_feature_branch(&repo_ambig, "feat/extra");
    git(
        &repo_ambig,
        &[
            "remote",
            "add",
            "origin",
            "https://gitlab-news.example.invalid/example-group/demo-repo.git",
        ],
    );

    let repo_custom_gl = dir.path().join("repo-custom-gl");
    let (_, sha_custom) = init_repo_with_feature_branch(&repo_custom_gl, "feat/extra");
    git(
        &repo_custom_gl,
        &[
            "remote",
            "add",
            "origin",
            "https://git.corp.example.invalid/example-group/demo-repo.git",
        ],
    );

    let repo_gh_def = dir.path().join("repo-gh-def");
    let (_, sha_gh) = init_repo_with_feature_branch(&repo_gh_def, "feat/extra");
    git(
        &repo_gh_def,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example-org/demo-repo.git",
        ],
    );

    let repo_gl_def = dir.path().join("repo-gl-def");
    let (_, sha_gl) = init_repo_with_feature_branch(&repo_gl_def, "feat/extra");
    git(
        &repo_gl_def,
        &[
            "remote",
            "add",
            "origin",
            "https://gitlab.com/example-group/demo-repo.git",
        ],
    );

    let argv_log = dir.path().join("extra-argv.log");
    let gh_stub = write_stub_script(
        dir.path(),
        "gh-extra-stub",
        &format!(
            r#"echo "gh $*" >> "{log}"
case "$*" in
  *"--hostname github.com"*"repos/example-org/demo-repo/pulls"*)
    echo '[{{"number":41,"state":"merged","draft":false,"merged_at":"2026-12-30T10:00:00Z","head":{{"ref":"feat/extra","sha":"{sha_gh}","repo":{{"full_name":"example-org/demo-repo"}}}},"base":{{"repo":{{"full_name":"example-org/demo-repo"}}}}}}]'
    ;;
  *)
    echo '[]'
    ;;
esac"#,
            log = argv_log.display(),
        ),
    );
    let glab_stub = write_stub_script(
        dir.path(),
        "glab-extra-stub",
        &format!(
            r#"echo "glab $*" >> "{log}"
case "$*" in
  *"--hostname git.corp.example.invalid"*projects/example-group%2Fdemo-repo*)
    echo '{{"id":303,"path_with_namespace":"example-group/demo-repo"}}'
    ;;
  *"--hostname git.corp.example.invalid"*merge_requests*)
    echo '[{{"iid":33,"state":"merged","draft":false,"source_branch":"feat/extra","source_project_id":303,"target_project_id":303,"sha":"{sha_custom}"}}]'
    ;;
  *"--hostname gitlab.com"*projects/example-group%2Fdemo-repo*)
    echo '{{"id":404,"path_with_namespace":"example-group/demo-repo"}}'
    ;;
  *"--hostname gitlab.com"*merge_requests*)
    echo '[{{"iid":44,"state":"merged","draft":false,"source_branch":"feat/extra","source_project_id":404,"target_project_id":404,"sha":"{sha_gl}"}}]'
    ;;
  *"--hostname gitlab.example.invalid:8443"*projects/example-group%2Fdemo-repo*)
    echo '{{"id":505,"path_with_namespace":"example-group/demo-repo"}}'
    ;;
  *"--hostname gitlab.example.invalid:8443"*merge_requests*)
    echo '[{{"iid":55,"state":"merged","draft":false,"source_branch":"feat/extra","source_project_id":505,"target_project_id":505,"sha":"{sha_port}"}}]'
    ;;
  *projects/example-group%2Fdemo-repo*)
    echo '{{"id":999,"path_with_namespace":"example-group/demo-repo"}}'
    ;;
  *merge_requests*)
    echo '[{{"iid":99,"state":"merged","draft":false,"source_branch":"feat/extra","source_project_id":999,"target_project_id":999,"sha":"{sha_ambig}"}}]'
    ;;
  *)
    echo '[]'
    ;;
esac"#,
            log = argv_log.display(),
        ),
    );
    let verifier = CliPrVerifier {
        gh_path: gh_stub,
        glab_path: glab_stub,
        search_path: vec![dir.path().to_path_buf()],
        page_size: 20,
        max_pages: 3,
        timeout: std::time::Duration::from_secs(2),
    };

    // 1. Non-default HTTPS port MUST NOT silently drop :8443 and match gitlab.example.invalid.
    let port_outcome = verifier.check_branch(
        &repo_port,
        "feat/extra",
        Some(&PrHint {
            provider: PrProvider::GitLab,
            number: 55,
        }),
    );
    assert!(
        port_outcome == PrLookupOutcome::Failed(PrFailure::InvalidRemote)
            || port_outcome
                == PrLookupOutcome::Merged {
                    pr_number: 55,
                    head_oid: sha_port,
                },
        "non-default port :8443 must be preserved or rejected with InvalidRemote, got {port_outcome:?}"
    );

    // 2. Host merely containing `gitlab-` without provider hint MUST NOT be auto-classified.
    let ambig_outcome = verifier.check_branch(&repo_ambig, "feat/extra", None);
    assert_eq!(
        ambig_outcome,
        PrLookupOutcome::Failed(PrFailure::InvalidRemote),
        "ambiguous host containing gitlab- without explicit provider cue must fail closed"
    );

    // 3. Legitimate custom GitLab host without `gitlab` substring works with explicit GitLab hint.
    assert_eq!(
        verifier.check_branch(
            &repo_custom_gl,
            "feat/extra",
            Some(&PrHint {
                provider: PrProvider::GitLab,
                number: 33,
            }),
        ),
        PrLookupOutcome::Merged {
            pr_number: 33,
            head_oid: sha_custom,
        },
        "custom GitLab host with explicit hint must query exact hostname git.corp.example.invalid"
    );

    // 4. Default github.com and gitlab.com continue to work without regression.
    assert_eq!(
        verifier.check_branch(
            &repo_gh_def,
            "feat/extra",
            Some(&PrHint {
                provider: PrProvider::GitHub,
                number: 41,
            }),
        ),
        PrLookupOutcome::Merged {
            pr_number: 41,
            head_oid: sha_gh,
        }
    );
    assert_eq!(
        verifier.check_branch(
            &repo_gl_def,
            "feat/extra",
            Some(&PrHint {
                provider: PrProvider::GitLab,
                number: 44,
            }),
        ),
        PrLookupOutcome::Merged {
            pr_number: 44,
            head_oid: sha_gl,
        }
    );
}

#[test]
fn cli_pr_verifier_closes_pipe_read_end_after_grandchild_timeout() {
    let dir = TempDir::new("grandchild-epipe");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let repo = dir.path().join("repo");
    let (_, _) = init_repo_with_feature_branch(&repo, "feat/epipe");
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example-org/demo-repo.git",
        ],
    );

    let preflight_file = dir.path().join("preflight.done");
    let parent_started_file = dir.path().join("parent.started");
    let parent_exiting_file = dir.path().join("parent.exiting");
    let ready_file = dir.path().join("grandchild.ready");
    let release_file = dir.path().join("grandchild.release");
    let probe_file = dir.path().join("grandchild.probe");
    let done_file = dir.path().join("grandchild.done");
    let gh_stub = write_stub_script(
        dir.path(),
        "gh-epipe-stub",
        &format!(
            r#"if [ ! -f "{preflight}" ]; then
  echo preflight > "{preflight}"
  echo '[]'
  exit 0
fi
echo started > "{started}"
(
  trap '' HUP
  trap '' PIPE
  echo ready > "{ready}"
  i=0
  while [ "$i" -lt 50 ]; do
    if [ -f "{release}" ]; then
      break
    fi
    /bin/sleep 0.02
    i=$((i + 1))
  done
  if (printf 'x\n'); then
    echo open > "{probe}"
  else
    echo epipe > "{probe}"
  fi
  echo done > "{done}"
) &
w=0
while [ ! -f "{ready}" ] && [ "$w" -lt 10 ]; do
  /bin/sleep 0.005
  w=$((w + 1))
done
if [ ! -f "{ready}" ]; then
  exit 2
fi
echo exiting > "{exiting}"
exit 0"#,
            preflight = preflight_file.display(),
            started = parent_started_file.display(),
            ready = ready_file.display(),
            release = release_file.display(),
            probe = probe_file.display(),
            done = done_file.display(),
            exiting = parent_exiting_file.display(),
        ),
    );

    let preflight_verifier = CliPrVerifier {
        gh_path: gh_stub.clone(),
        glab_path: dir.path().join("no-glab"),
        search_path: vec![dir.path().to_path_buf()],
        page_size: 20,
        max_pages: 2,
        timeout: std::time::Duration::from_secs(2),
    };
    assert_eq!(
        preflight_verifier.check_branch(
            &repo,
            "feat/epipe",
            Some(&PrHint {
                provider: PrProvider::GitHub,
                number: 1,
            }),
        ),
        PrLookupOutcome::NotFound
    );
    assert!(preflight_file.exists() && !parent_started_file.exists() && !ready_file.exists());

    let verifier = CliPrVerifier {
        gh_path: gh_stub,
        glab_path: dir.path().join("no-glab"),
        search_path: vec![dir.path().to_path_buf()],
        page_size: 20,
        max_pages: 2,
        timeout: std::time::Duration::from_millis(150),
    };
    let start = std::time::Instant::now();
    let outcome = verifier.check_branch(
        &repo,
        "feat/epipe",
        Some(&PrHint {
            provider: PrProvider::GitHub,
            number: 1,
        }),
    );
    let elapsed = start.elapsed();

    let _ = fs::write(&release_file, b"release\n");
    let wait_deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
    while !done_file.exists() && std::time::Instant::now() < wait_deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    let state = format!(
        "started={}, ready={}, exiting={}, done={}, elapsed={elapsed:?}, outcome={outcome:?}",
        parent_started_file.exists(),
        ready_file.exists(),
        parent_exiting_file.exists(),
        done_file.exists(),
    );
    assert!(
        parent_started_file.exists(),
        "missing parent.started: {state}"
    );
    assert!(ready_file.exists(), "missing grandchild.ready: {state}");
    assert!(
        parent_exiting_file.exists(),
        "missing parent.exiting: {state}"
    );
    assert!(done_file.exists(), "missing grandchild.done: {state}");
    assert_eq!(
        outcome,
        PrLookupOutcome::Failed(PrFailure::Timeout),
        "grandchild timeout must fail conservatively ({state})"
    );
    assert!(
        elapsed < std::time::Duration::from_millis(700),
        "timeout must return within budget ({state})"
    );
    let probe = fs::read_to_string(&probe_file)
        .expect("read probe result")
        .trim()
        .to_owned();
    assert_eq!(
        probe, "epipe",
        "pipe read end MUST be closed after timeout so reader thread cannot block forever ({state})"
    );
}

#[test]
fn non_code_artifact_under_nested_broken_git_dir_fails_closed() {
    let outer = TempDir::new("nested-broken-outer");
    fs::set_permissions(outer.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    // Positive control: plain non-git nested directory passes cleanly.
    let plain_docs = outer.path().join("plain/docs");
    fs::create_dir_all(&plain_docs).expect("create plain docs");
    let plain_bytes = b"plain report\n";
    let plain_sha = sha256_hex(plain_bytes);
    fs::write(plain_docs.join("report.md"), plain_bytes).expect("write plain report");
    assert!(
        verify_non_code_artifact(outer.path(), Path::new("plain/docs/report.md"), &plain_sha)
            .is_empty(),
        "plain non-git nested path should pass"
    );

    // Broken nested `.git` one level above `docs/report.md` MUST fail closed.
    let nonexistent_gitdir = outer.path().join("missing-gitdir-target");
    let nested_docs = outer.path().join("nested/docs");
    fs::create_dir_all(&nested_docs).expect("create nested docs");
    fs::write(
        outer.path().join("nested/.git"),
        format!("gitdir: {}\n", nonexistent_gitdir.display()),
    )
    .expect("write broken nested .git");
    let nested_bytes = b"nested report\n";
    let nested_sha = sha256_hex(nested_bytes);
    fs::write(nested_docs.join("report.md"), nested_bytes).expect("write nested report");

    let reasons = verify_non_code_artifact(
        outer.path(),
        Path::new("nested/docs/report.md"),
        &nested_sha,
    );
    assert!(
        reasons.contains(&RetentionReason::WorktreeCheckFailed),
        "broken ancestor nested/.git MUST fail closed with WorktreeCheckFailed, got {reasons:?}"
    );
}

#[test]
fn cli_pr_verifier_uses_effective_fetch_url_for_insteadof() {
    let dir = TempDir::new("effective-insteadof");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    let repo_instead = dir.path().join("repo-instead");
    let (_, sha_instead) = init_repo_with_feature_branch(&repo_instead, "feat/instead");
    git(
        &repo_instead,
        &[
            "remote",
            "add",
            "origin",
            "https://raw.example.invalid/example-group/demo-repo.git",
        ],
    );
    git(
        &repo_instead,
        &[
            "config",
            "url.https://gitlab.effective.example.invalid/.insteadOf",
            "https://raw.example.invalid/",
        ],
    );

    let argv_log = dir.path().join("insteadof-argv.log");
    let glab_stub = write_stub_script(
        dir.path(),
        "glab-insteadof-stub",
        &format!(
            r#"echo "$*" >> "{log}"
case "$*" in
  *"--hostname gitlab.effective.example.invalid"*projects/example-group%2Fdemo-repo*)
    echo '{{"id":710,"path_with_namespace":"example-group/demo-repo"}}'
    ;;
  *"--hostname gitlab.effective.example.invalid"*merge_requests*)
    echo '[{{"iid":71,"state":"merged","draft":false,"source_branch":"feat/instead","source_project_id":710,"target_project_id":710,"sha":"{sha_instead}"}}]'
    ;;
  *projects/example-group%2Fdemo-repo*)
    echo '{{"id":990,"path_with_namespace":"example-group/demo-repo"}}'
    ;;
  *merge_requests*)
    echo '[{{"iid":99,"state":"merged","draft":false,"source_branch":"feat/instead","source_project_id":990,"target_project_id":990,"sha":"{sha_instead}"}}]'
    ;;
  *)
    echo '[]'
    ;;
esac"#,
            log = argv_log.display(),
        ),
    );
    let verifier = CliPrVerifier {
        gh_path: dir.path().join("no-gh"),
        glab_path: glab_stub,
        search_path: vec![dir.path().to_path_buf()],
        page_size: 20,
        max_pages: 3,
        timeout: std::time::Duration::from_secs(2),
    };

    assert_eq!(
        verifier.check_branch(
            &repo_instead,
            "feat/instead",
            Some(&PrHint {
                provider: PrProvider::GitLab,
                number: 71,
            }),
        ),
        PrLookupOutcome::Merged {
            pr_number: 71,
            head_oid: sha_instead,
        },
        "insteadOf effective host gitlab.effective.example.invalid must be queried instead of raw.example.invalid"
    );

    let logged = fs::read_to_string(&argv_log).expect("read argv log");
    assert!(
        logged.contains("gitlab.effective.example.invalid")
            && !logged.contains("raw.example.invalid"),
        "unexpected glab argv log:\n{logged}"
    );
}

#[test]
fn cli_pr_verifier_uses_first_effective_fetch_url_for_multi_url() {
    let dir = TempDir::new("effective-multi-url");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    let repo_multi = dir.path().join("repo-multi");
    let (_, sha_multi) = init_repo_with_feature_branch(&repo_multi, "feat/multi-url");
    git(
        &repo_multi,
        &[
            "remote",
            "add",
            "origin",
            "https://gitlab.com/example-group/first-repo.git",
        ],
    );
    git(
        &repo_multi,
        &[
            "remote",
            "set-url",
            "--add",
            "origin",
            "https://gitlab.com/example-group/second-repo.git",
        ],
    );

    let argv_log = dir.path().join("multi-url-argv.log");
    let glab_stub = write_stub_script(
        dir.path(),
        "glab-multi-stub",
        &format!(
            r#"echo "$*" >> "{log}"
case "$*" in
  *"--hostname gitlab.com"*"projects/example-group%2Ffirst-repo"*)
    echo '{{"id":720,"path_with_namespace":"example-group/first-repo"}}'
    ;;
  *"--hostname gitlab.com"*"projects/example-group%2Fsecond-repo"*)
    echo '{{"id":820,"path_with_namespace":"example-group/second-repo"}}'
    ;;
  *"--hostname gitlab.com"*"projects/720/merge_requests"*)
    echo '[{{"iid":72,"state":"merged","draft":false,"source_branch":"feat/multi-url","source_project_id":720,"target_project_id":720,"sha":"{sha_multi}"}}]'
    ;;
  *"--hostname gitlab.com"*"projects/820/merge_requests"*)
    echo '[{{"iid":82,"state":"merged","draft":false,"source_branch":"feat/multi-url","source_project_id":820,"target_project_id":820,"sha":"{sha_multi}"}}]'
    ;;
  *)
    echo '[]'
    ;;
esac"#,
            log = argv_log.display(),
        ),
    );
    let verifier = CliPrVerifier {
        gh_path: dir.path().join("no-gh"),
        glab_path: glab_stub,
        search_path: vec![dir.path().to_path_buf()],
        page_size: 20,
        max_pages: 3,
        timeout: std::time::Duration::from_secs(2),
    };

    let outcome = verifier.check_branch(
        &repo_multi,
        "feat/multi-url",
        Some(&PrHint {
            provider: PrProvider::GitLab,
            number: 72,
        }),
    );
    let logged = fs::read_to_string(&argv_log).unwrap_or_default();

    assert!(
        logged.contains("--hostname gitlab.com")
            && logged.contains("projects/example-group%2Ffirst-repo")
            && !logged.contains("second-repo"),
        "expected first effective fetch URL host/path without second-repo; outcome={outcome:?}\nargv:\n{logged}"
    );
    assert_eq!(
        outcome,
        PrLookupOutcome::Merged {
            pr_number: 72,
            head_oid: sha_multi,
        },
        "multi-URL remote must query the first effective fetch URL; argv:\n{logged}"
    );
}

#[test]
fn git_verify_ignores_inherited_git_dir_and_git_work_tree_env() {
    use home::Alone;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let dir = TempDir::new("env-poison");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let child_home = dir.path().join("child-home");
    let child_tmp = dir.path().join("child-tmp");
    fs::create_dir_all(&child_home).expect("child home");
    fs::create_dir_all(&child_tmp).expect("child tmp");
    fs::set_permissions(&child_home, fs::Permissions::from_mode(0o700)).expect("chmod home");
    fs::set_permissions(&child_tmp, fs::Permissions::from_mode(0o700)).expect("chmod tmp");

    // Repo A is dirty (untracked file); Repo B is a clean clone on the exact same
    // non-default feature branch, HEAD SHA, and origin/HEAD -> origin/main refs.
    let repo_a = dir.path().join("repo-a-dirty");
    let (base_sha, sha_a) = init_repo_with_feature_branch(&repo_a, "feat/env");
    let readme_bytes = fs::read(repo_a.join("README.md")).expect("read README.md");
    let readme_sha = sha256_hex(&readme_bytes);

    let repo_b = dir.path().join("repo-b-clean");
    let clone_out = Command::new("git")
        .args(["clone", "--branch", "feat/env"])
        .arg(&repo_a)
        .arg(&repo_b)
        .output()
        .expect("clone repo B");
    assert!(clone_out.status.success(), "clone repo B failed");
    git(
        &repo_b,
        &["update-ref", "refs/remotes/origin/main", &base_sha],
    );
    git(
        &repo_b,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    let sha_b = git(&repo_b, &["rev-parse", "HEAD"]);
    assert_eq!(sha_a, sha_b, "repos A and B must share the exact same SHA");

    let merged = MapPrVerifier::new(vec![(
        "feat/env",
        PrLookupOutcome::Merged {
            pr_number: 88,
            head_oid: sha_a.clone(),
        },
    )]);

    // Positive control: clean repo B satisfies every verification check cleanly.
    assert!(
        verify_code_delivery(&repo_b, "feat/env", &sha_b, None, &merged).is_empty(),
        "clean repo B must pass verify_code_delivery"
    );
    assert!(
        verify_non_code_artifact(&repo_b, Path::new("README.md"), &readme_sha).is_empty(),
        "clean repo B must pass verify_non_code_artifact"
    );

    // Original control: dirty repo A is retained ONLY for DirtyWorktree.
    fs::write(repo_a.join("wip.tmp"), "dirty A\n").expect("dirty repo A");
    assert_eq!(
        verify_code_delivery(&repo_a, "feat/env", &sha_a, None, &merged),
        vec![RetentionReason::DirtyWorktree],
        "dirty repo A must be retained solely for DirtyWorktree (code)"
    );
    assert_eq!(
        verify_non_code_artifact(&repo_a, Path::new("README.md"), &readme_sha),
        vec![RetentionReason::DirtyWorktree],
        "dirty repo A must be retained solely for DirtyWorktree (non-code)"
    );

    let out_file = dir.path().join("child.stdout");
    let err_file = dir.path().join("child.stderr");
    let out_fd = fs::File::create(&out_file).expect("create child stdout");
    let err_fd = fs::File::create(&err_file).expect("create child stderr");

    let exe = std::env::current_exe().expect("current test exe");
    let mut cmd = Command::new(exe);
    cmd.alone()
        .env("HOME", &child_home)
        .env("TMPDIR", &child_tmp)
        .env("GIT_DIR", repo_b.join(".git"))
        .env("GIT_WORK_TREE", &repo_b)
        .env("RUSTERM_TEST_INNER_CHILD", "1")
        .env("RUSTERM_TEST_REPO_A", &repo_a)
        .env("RUSTERM_TEST_SHA", &sha_a)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_fd))
        .stderr(Stdio::from(err_fd))
        .args([
            "--exact",
            "git_verify_ignores_inherited_git_dir_and_git_work_tree_child",
            "--nocapture",
        ]);
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }

    let mut child = cmd.spawn().expect("spawn isolated child test");
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        match child.try_wait().expect("poll child test") {
            Some(st) => break st,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("isolated child test timed out after 5s");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    let stdout = fs::read_to_string(&out_file).unwrap_or_default();
    let stderr = fs::read_to_string(&err_file).unwrap_or_default();
    assert!(
        status.success(),
        "isolated child failed under GIT_DIR/GIT_WORK_TREE:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn git_verify_ignores_inherited_git_dir_and_git_work_tree_child() {
    if std::env::var("RUSTERM_TEST_INNER_CHILD").as_deref() != Ok("1") {
        return;
    }
    let repo_a = PathBuf::from(std::env::var_os("RUSTERM_TEST_REPO_A").expect("repo A env"));
    let sha = std::env::var("RUSTERM_TEST_SHA").expect("sha env");
    let readme_bytes = fs::read(repo_a.join("README.md")).expect("read README.md");
    let readme_sha = sha256_hex(&readme_bytes);

    let merged = MapPrVerifier::new(vec![(
        "feat/env",
        PrLookupOutcome::Merged {
            pr_number: 88,
            head_oid: sha.clone(),
        },
    )]);
    let code_reasons = verify_code_delivery(&repo_a, "feat/env", &sha, None, &merged);
    let art_reasons = verify_non_code_artifact(&repo_a, Path::new("README.md"), &readme_sha);
    let code_ok = code_reasons.contains(&RetentionReason::DirtyWorktree);
    let art_ok = art_reasons.contains(&RetentionReason::DirtyWorktree);
    assert!(
        code_ok && art_ok,
        "inherited GIT_DIR/GIT_WORK_TREE must NOT hide dirty repo A: code={code_reasons:?}, non_code={art_reasons:?}"
    );
}

fn run_isolated_child_bounded(
    dir: &Path,
    label: &str,
    mut cmd: Command,
) -> (std::process::ExitStatus, String, String) {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let out_file = dir.join(format!("{label}.stdout"));
    let err_file = dir.join(format!("{label}.stderr"));
    let out_fd = fs::File::create(&out_file).expect("create child stdout");
    let err_fd = fs::File::create(&err_file).expect("create child stderr");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(out_fd))
        .stderr(Stdio::from(err_fd));
    let mut child = cmd.spawn().expect("spawn isolated child");
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        match child.try_wait().expect("poll isolated child") {
            Some(st) => break st,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("isolated child '{label}' timed out after 5s");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    let stdout = fs::read_to_string(&out_file).unwrap_or_default();
    let stderr = fs::read_to_string(&err_file).unwrap_or_default();
    (status, stdout, stderr)
}

#[test]
fn cli_pr_verifier_respects_git_config_system_and_explicit_nosystem() {
    use home::Alone;

    let dir = TempDir::new("git-config-sys");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let child_home = dir.path().join("child-home");
    let child_tmp = dir.path().join("child-tmp");
    fs::create_dir_all(&child_home).expect("child home");
    fs::create_dir_all(&child_tmp).expect("child tmp");
    fs::set_permissions(&child_home, fs::Permissions::from_mode(0o700)).expect("chmod home");
    fs::set_permissions(&child_tmp, fs::Permissions::from_mode(0o700)).expect("chmod tmp");

    let empty_global = dir.path().join("empty-global.gitconfig");
    fs::write(&empty_global, "").expect("write empty global config");
    let system_cfg = dir.path().join("system.gitconfig");
    fs::write(
        &system_cfg,
        "[url \"https://gitlab.effective.example.invalid/\"]\n\tinsteadOf = https://raw.example.invalid/\n",
    )
    .expect("write system config");

    let repo = dir.path().join("repo");
    let (_, sha) = init_repo_with_feature_branch(&repo, "feat/sys");
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://raw.example.invalid/example-group/demo-repo.git",
        ],
    );

    let glab_stub = write_stub_script(
        dir.path(),
        "glab-sys-stub",
        &format!(
            r#"case "$*" in
  *"--hostname gitlab.effective.example.invalid"*"projects/example-group%2Fdemo-repo"*)
    echo '{{"id":910,"path_with_namespace":"example-group/demo-repo"}}'
    ;;
  *"--hostname gitlab.effective.example.invalid"*"projects/910/merge_requests"*)
    echo '[{{"iid":91,"state":"merged","draft":false,"source_branch":"feat/sys","source_project_id":910,"target_project_id":910,"sha":"{sha}"}}]'
    ;;
  *"--hostname raw.example.invalid"*"projects/example-group%2Fdemo-repo"*)
    echo '{{"id":920,"path_with_namespace":"example-group/demo-repo"}}'
    ;;
  *"--hostname raw.example.invalid"*"projects/920/merge_requests"*)
    echo '[{{"iid":92,"state":"merged","draft":false,"source_branch":"feat/sys","source_project_id":920,"target_project_id":920,"sha":"{sha}"}}]'
    ;;
  *)
    echo '[]'
    ;;
esac"#,
        ),
    );

    let exe = std::env::current_exe().expect("current test exe");
    let mut failures = Vec::new();
    for (mode, expected_label) in [("nosystem", "sys-off"), ("system", "sys-on")] {
        let mut cmd = Command::new(&exe);
        cmd.alone()
            .env("HOME", &child_home)
            .env("TMPDIR", &child_tmp)
            .env("GIT_CONFIG_SYSTEM", &system_cfg)
            .env("GIT_CONFIG_GLOBAL", &empty_global)
            .env("RUSTERM_TEST_SYS_CHILD", mode)
            .env("RUSTERM_TEST_SYS_REPO", &repo)
            .env("RUSTERM_TEST_SYS_GLAB", &glab_stub)
            .env("RUSTERM_TEST_SYS_SHA", &sha)
            .env("RUSTERM_TEST_SYS_DIR", dir.path())
            .args([
                "--exact",
                "cli_pr_verifier_respects_git_config_system_child",
                "--nocapture",
            ]);
        if mode == "nosystem" {
            cmd.env("GIT_CONFIG_NOSYSTEM", "1");
        }
        if let Some(path) = std::env::var_os("PATH") {
            cmd.env("PATH", path);
        }
        let (status, stdout, stderr) = run_isolated_child_bounded(dir.path(), expected_label, cmd);
        if !status.success() {
            failures.push(format!(
                "mode '{mode}' failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n---\n"));
}

#[test]
fn cli_pr_verifier_respects_git_config_system_child() {
    let Ok(mode) = std::env::var("RUSTERM_TEST_SYS_CHILD") else {
        return;
    };
    let repo = PathBuf::from(std::env::var_os("RUSTERM_TEST_SYS_REPO").expect("repo"));
    let glab = PathBuf::from(std::env::var_os("RUSTERM_TEST_SYS_GLAB").expect("glab"));
    let sha = std::env::var("RUSTERM_TEST_SYS_SHA").expect("sha");
    let dir = PathBuf::from(std::env::var_os("RUSTERM_TEST_SYS_DIR").expect("dir"));
    let verifier = CliPrVerifier {
        gh_path: dir.join("no-gh"),
        glab_path: glab,
        search_path: vec![dir],
        page_size: 20,
        max_pages: 3,
        timeout: std::time::Duration::from_secs(2),
    };
    let expected_pr = match mode.as_str() {
        "system" => 91,
        "nosystem" => 92,
        other => panic!("unexpected mode: {other}"),
    };
    assert_eq!(
        verifier.check_branch(
            &repo,
            "feat/sys",
            Some(&PrHint {
                provider: PrProvider::GitLab,
                number: expected_pr,
            }),
        ),
        PrLookupOutcome::Merged {
            pr_number: expected_pr,
            head_oid: sha,
        },
        "mode '{mode}' produced wrong host lookup"
    );
}

#[test]
fn cli_pr_verifier_rejects_git_config_exit_2_or_128_and_only_falls_back_on_exit_1() {
    use home::Alone;

    let dir = TempDir::new("git-exit-codes");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let child_home = dir.path().join("child-home");
    let child_tmp = dir.path().join("child-tmp");
    let fake_bin = dir.path().join("fake-bin");
    fs::create_dir_all(&child_home).expect("child home");
    fs::create_dir_all(&child_tmp).expect("child tmp");
    fs::create_dir_all(&fake_bin).expect("fake bin");
    fs::set_permissions(&child_home, fs::Permissions::from_mode(0o700)).expect("chmod home");
    fs::set_permissions(&child_tmp, fs::Permissions::from_mode(0o700)).expect("chmod tmp");
    fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o700)).expect("chmod fake bin");

    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).expect("repo dir");
    let sha = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";
    let glab_stub = write_stub_script(
        dir.path(),
        "glab-exit-stub",
        &format!(
            r#"echo "$*" >> "$RUSTERM_TEST_GLAB_LOG"
case "$*" in
  *"--hostname gitlab.com"*"projects/example-group%2Fdemo-repo"*)
    echo '{{"id":930,"path_with_namespace":"example-group/demo-repo"}}'
    ;;
  *"--hostname gitlab.com"*"projects/930/merge_requests"*)
    echo '[{{"iid":93,"state":"merged","draft":false,"source_branch":"feat/exit","source_project_id":930,"target_project_id":930,"sha":"{sha}"}}]'
    ;;
  *)
    echo '[]'
    ;;
esac"#,
        ),
    );
    let _ = write_stub_script(
        &fake_bin,
        "git",
        r#"case "$*" in
  *"config --get branch.feat/exit.remote"*)
    exit "$RUSTERM_TEST_CONFIG_EXIT"
    ;;
  *"remote get-url -- origin"*)
    echo 'https://gitlab.com/example-group/demo-repo.git'
    exit 0
    ;;
  *)
    exit 1
    ;;
esac"#,
    );

    let exe = std::env::current_exe().expect("current test exe");
    let mut failures = Vec::new();
    for code in ["1", "2", "128"] {
        let glab_log = dir.path().join(format!("glab-exit-{code}.log"));
        let mut cmd = Command::new(&exe);
        cmd.alone()
            .env("HOME", &child_home)
            .env("TMPDIR", &child_tmp)
            .env("PATH", &fake_bin)
            .env("RUSTERM_TEST_CONFIG_EXIT", code)
            .env("RUSTERM_TEST_GLAB_LOG", &glab_log)
            .env("RUSTERM_TEST_EXIT_REPO", &repo)
            .env("RUSTERM_TEST_EXIT_GLAB", &glab_stub)
            .env("RUSTERM_TEST_EXIT_SHA", sha)
            .env("RUSTERM_TEST_EXIT_DIR", dir.path())
            .args([
                "--exact",
                "cli_pr_verifier_branch_remote_exit_child",
                "--nocapture",
            ]);
        let (status, stdout, stderr) =
            run_isolated_child_bounded(dir.path(), &format!("exit-{code}"), cmd);
        if !status.success() {
            failures.push(format!(
                "config exit code '{code}' failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n---\n"));
}

#[test]
fn cli_pr_verifier_branch_remote_exit_child() {
    let Ok(code) = std::env::var("RUSTERM_TEST_CONFIG_EXIT") else {
        return;
    };
    let repo = PathBuf::from(std::env::var_os("RUSTERM_TEST_EXIT_REPO").expect("repo"));
    let glab = PathBuf::from(std::env::var_os("RUSTERM_TEST_EXIT_GLAB").expect("glab"));
    let glab_log = PathBuf::from(std::env::var_os("RUSTERM_TEST_GLAB_LOG").expect("glab log"));
    let sha = std::env::var("RUSTERM_TEST_EXIT_SHA").expect("sha");
    let dir = PathBuf::from(std::env::var_os("RUSTERM_TEST_EXIT_DIR").expect("dir"));
    let verifier = CliPrVerifier {
        gh_path: dir.join("no-gh"),
        glab_path: glab,
        search_path: vec![dir],
        page_size: 20,
        max_pages: 3,
        timeout: std::time::Duration::from_secs(2),
    };
    let outcome = verifier.check_branch(
        &repo,
        "feat/exit",
        Some(&PrHint {
            provider: PrProvider::GitLab,
            number: 93,
        }),
    );
    match code.as_str() {
        "2" | "128" => {
            assert_eq!(
                outcome,
                PrLookupOutcome::Failed(PrFailure::InvalidRemote),
                "git config exit {code} with empty output MUST fail closed, never fallback to origin"
            );
            assert!(
                !glab_log.exists(),
                "provider MUST NOT be invoked when git config exits {code}"
            );
        }
        "1" => {
            assert_eq!(
                outcome,
                PrLookupOutcome::Merged {
                    pr_number: 93,
                    head_oid: sha,
                },
                "git config exit 1 (unset) must still fall back to origin"
            );
        }
        other => panic!("unexpected code: {other}"),
    }
}

#[test]
fn non_code_artifact_under_symlinked_dot_git_to_external_clean_repo_is_retained() {
    let dir = TempDir::new("symlink-dot-git");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    let external_clean = dir.path().join("external-clean");
    let (_, _) = init_repo_with_feature_branch(&external_clean, "feat/ext-clean");
    let ext_docs = external_clean.join("docs");
    fs::create_dir_all(&ext_docs).expect("create external docs");
    let bytes = b"symlink git report\n";
    let sha = sha256_hex(bytes);
    fs::write(ext_docs.join("report.md"), bytes).expect("write external report");
    git(&external_clean, &["add", "docs/report.md"]);
    git(&external_clean, &["commit", "-m", "track report"]);

    let workspace = dir.path().join("workspace");
    let nested = workspace.join("nested");
    let tracked = git(&external_clean, &["ls-files", "-z"]);
    for rel in tracked.split('\0').filter(|s| !s.is_empty()) {
        let src = external_clean.join(rel);
        let dst = nested.join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).expect("create nested parent");
        }
        fs::copy(&src, &dst).expect("copy tracked file");
        let mode = fs::metadata(&src).expect("stat src").permissions().mode();
        fs::set_permissions(&dst, fs::Permissions::from_mode(mode)).expect("preserve mode");
    }
    std::os::unix::fs::symlink(external_clean.join(".git"), nested.join(".git"))
        .expect("symlink nested/.git");

    // Confirm both external repo and symlinked nested view report strictly clean to git status.
    let ext_status = git(
        &external_clean,
        &["status", "--porcelain=v1", "--untracked-files=all", "-z"],
    );
    assert!(ext_status.is_empty(), "external repo must be clean");
    let nested_status = git(
        &nested,
        &["status", "--porcelain=v1", "--untracked-files=all", "-z"],
    );
    assert!(
        nested_status.is_empty(),
        "nested symlink view must appear clean to git status"
    );

    let reasons = verify_non_code_artifact(&workspace, Path::new("nested/docs/report.md"), &sha);
    assert!(
        reasons.contains(&RetentionReason::WorktreeCheckFailed),
        "symlinked .git pointing to external clean repo MUST fail closed, got {reasons:?}"
    );
}

#[test]
fn idempotency_snapshot_corruption_rejected_and_historical_replay_preserved() {
    let ws = "ws-ic";
    let console_id = "tab-console";
    let repo1 = TempDir::new("ic-repo-1");
    let repo2 = TempDir::new("ic-repo-2");
    let (_, sha1) = init_repo_with_feature_branch(repo1.path(), "feat/ic-1");
    let (_, sha2) = init_repo_with_feature_branch(repo2.path(), "feat/ic-2");
    let tb1 = binding("tab-ic-1", AgentKind::Claude, 801, Some("conv-ic-1"), 1, 5);
    let tb2 = binding("tab-ic-2", AgentKind::Claude, 802, Some("conv-ic-2"), 1, 5);
    let tab1 = live_tab(ws, console_id, &tb1, repo1.path(), "feat/ic-1");
    let tab2 = live_tab(ws, console_id, &tb2, repo2.path(), "feat/ic-2");
    let service = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        live_owner(vec![tab1.clone(), tab2.clone()]),
    );
    let console = console_caller(ws, console_id);
    let rev1 = code_rev(repo1.path(), "feat/ic-1", &sha1);
    let rev2 = code_rev(repo2.path(), "feat/ic-2", &sha2);
    let rev1_key = rev1.key();
    let rev2_key = rev2.key();

    // Task 1: assign -> submit -> Return (so d-ic-1 is now returned_terminal=true).
    let a1_req = AssignRequest {
        idempotency_key: "ic-a1".to_owned(),
        task_id: "t-ic-1".to_owned(),
        assignment_id: "a-ic-1".to_owned(),
        worker_tab_id: tb1.tab_id.clone(),
        work_kind: WorkKind::CodeChange,
        summary: "task one".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 1_000,
    };
    let s1_req = SubmitReportRequest {
        idempotency_key: "ic-s1".to_owned(),
        task_id: "t-ic-1".to_owned(),
        assignment_id: "a-ic-1".to_owned(),
        delivery_id: "d-ic-1".to_owned(),
        report_kind: ReportKind::Delivery,
        checked_revision: rev1,
        pr_hint: None,
        checks: vec![],
        evidence_refs: vec![],
        unverified_parts: vec![],
        summary: "delivery one".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 2_000,
    };
    let r1_req = ReviewRequest {
        idempotency_key: "ic-r1".to_owned(),
        decision_id: "dec-ic-1".to_owned(),
        task_id: "t-ic-1".to_owned(),
        assignment_id: "a-ic-1".to_owned(),
        delivery_id: "d-ic-1".to_owned(),
        reviewed_revision_key: rev1_key,
        verdict: ReviewVerdict::Return,
        reason_code: "needs_fix".to_owned(),
        note: "return one".to_owned(),
        current_workspace_console_tab_id: Some(console_id.to_owned()),
        claimed_caller_tab_id: None,
        now_ms: 3_000,
    };
    let a1 = service
        .assign_task(
            &console,
            &worker_target(ws, &tb1.tab_id, Some(tb1.clone()), Some(repo1.path())),
            a1_req.clone(),
        )
        .expect("assign 1");
    let s1 = service
        .submit_report(
            &worker_caller(ws, tb1.clone(), Some(repo1.path())),
            s1_req.clone(),
        )
        .expect("submit 1");
    let r1 = service
        .review_delivery(&console, r1_req.clone())
        .expect("review 1 return");

    // Task 2: assign -> submit -> Accept.
    let a2_req = AssignRequest {
        idempotency_key: "ic-a2".to_owned(),
        task_id: "t-ic-2".to_owned(),
        assignment_id: "a-ic-2".to_owned(),
        worker_tab_id: tb2.tab_id.clone(),
        work_kind: WorkKind::CodeChange,
        summary: "task two".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 1_100,
    };
    let a2 = service
        .assign_task(
            &console,
            &worker_target(ws, &tb2.tab_id, Some(tb2.clone()), Some(repo2.path())),
            a2_req.clone(),
        )
        .expect("assign 2");
    let s2 = service
        .submit_report(
            &worker_caller(ws, tb2.clone(), Some(repo2.path())),
            SubmitReportRequest {
                idempotency_key: "ic-s2".to_owned(),
                task_id: "t-ic-2".to_owned(),
                assignment_id: "a-ic-2".to_owned(),
                delivery_id: "d-ic-2".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: rev2,
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "delivery two".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2_100,
            },
        )
        .expect("submit 2");
    let r2 = service
        .review_delivery(
            &console,
            ReviewRequest {
                idempotency_key: "ic-r2".to_owned(),
                decision_id: "dec-ic-2".to_owned(),
                task_id: "t-ic-2".to_owned(),
                assignment_id: "a-ic-2".to_owned(),
                delivery_id: "d-ic-2".to_owned(),
                reviewed_revision_key: rev2_key,
                verdict: ReviewVerdict::Accept,
                reason_code: "ok".to_owned(),
                note: "accept two".to_owned(),
                current_workspace_console_tab_id: Some(console_id.to_owned()),
                claimed_caller_tab_id: None,
                now_ms: 3_100,
            },
        )
        .expect("review 2 accept");

    // Positive controls: legitimate historical replays return initial values even after
    // task 1 moved to Returned (d-ic-1.returned_terminal=true) and task 2 moved to Accepted.
    let replayed_a1 = service
        .assign_task(
            &console,
            &worker_target(ws, &tb1.tab_id, Some(tb1.clone()), Some(repo1.path())),
            a1_req.clone(),
        )
        .expect("replay assign 1");
    assert_eq!(replayed_a1, a1);
    assert_eq!(replayed_a1.state, TaskState::Assigned);
    let replayed_s1 = service
        .submit_report(
            &worker_caller(ws, tb1.clone(), Some(repo1.path())),
            s1_req.clone(),
        )
        .expect("replay submit 1");
    assert_eq!(replayed_s1, s1);
    assert!(!replayed_s1.returned_terminal);
    assert_eq!(
        service
            .review_delivery(&console, r1_req.clone())
            .expect("replay review 1"),
        r1
    );
    let replayed_a2 = service
        .assign_task(
            &console,
            &worker_target(ws, &tb2.tab_id, Some(tb2.clone()), Some(repo2.path())),
            a2_req,
        )
        .expect("replay assign 2");
    assert_eq!(replayed_a2, a2);
    assert_eq!(replayed_a2.state, TaskState::Assigned);

    let base_json = service.store().snapshot_json().expect("base snapshot json");
    let verifier = MapPrVerifier::new(vec![
        (
            "feat/ic-1",
            PrLookupOutcome::Merged {
                pr_number: 801,
                head_oid: sha1,
            },
        ),
        (
            "feat/ic-2",
            PrLookupOutcome::Merged {
                pr_number: 802,
                head_oid: sha2,
            },
        ),
    ]);

    let a2_json = serde_json::to_string(&a2).expect("a2 json");
    let s2_json = serde_json::to_string(&s2).expect("s2 json");
    let r2_json = serde_json::to_string(&r2).expect("r2 json");
    let mut missing_task = a2;
    missing_task.task_id = "missing-task-id".to_owned();
    let missing_task_json = serde_json::to_string(&missing_task).expect("missing task json");

    type CorruptCase = (
        &'static str,
        &'static str,
        Box<dyn FnOnce(&mut StoreSnapshot)>,
    );
    let cases: Vec<CorruptCase> = vec![
        (
            "review response swapped",
            "review",
            Box::new(move |snap| {
                if let Some(rec) = snap.idempotency.iter_mut().find(|r| r.key == "ic-r1") {
                    rec.entry.response_json = r2_json;
                }
            }),
        ),
        (
            "duplicate full scope+key",
            "assign",
            Box::new(|snap| {
                let dup = snap.idempotency[0].clone();
                snap.idempotency.push(dup);
            }),
        ),
        (
            "assign response swapped",
            "assign",
            Box::new(move |snap| {
                if let Some(rec) = snap.idempotency.iter_mut().find(|r| r.key == "ic-a1") {
                    rec.entry.response_json = a2_json;
                }
            }),
        ),
        (
            "submit response swapped",
            "submit",
            Box::new(move |snap| {
                if let Some(rec) = snap.idempotency.iter_mut().find(|r| r.key == "ic-s1") {
                    rec.entry.response_json = s2_json;
                }
            }),
        ),
        (
            "unknown op_kind",
            "assign",
            Box::new(|snap| {
                if let Some(rec) = snap.idempotency.iter_mut().find(|r| r.key == "ic-a1") {
                    rec.op_kind = "delete".to_owned();
                }
            }),
        ),
        (
            "wrong caller_tab_id",
            "review",
            Box::new(|snap| {
                if let Some(rec) = snap.idempotency.iter_mut().find(|r| r.key == "ic-r1") {
                    rec.caller_tab_id = "tab-wrong-caller".to_owned();
                }
            }),
        ),
        (
            "wrong profile_id",
            "assign",
            Box::new(|snap| {
                if let Some(rec) = snap.idempotency.iter_mut().find(|r| r.key == "ic-a1") {
                    rec.profile_id = "other-profile".to_owned();
                }
            }),
        ),
        (
            "wrong workspace_key",
            "assign",
            Box::new(|snap| {
                if let Some(rec) = snap.idempotency.iter_mut().find(|r| r.key == "ic-a1") {
                    rec.workspace_key = "ws-other".to_owned();
                }
            }),
        ),
        (
            "invalid fingerprint",
            "assign",
            Box::new(|snap| {
                if let Some(rec) = snap.idempotency.iter_mut().find(|r| r.key == "ic-a1") {
                    rec.entry.fingerprint = "not-a-sha256".to_owned();
                }
            }),
        ),
        (
            "valid-format changed fingerprint",
            "assign",
            Box::new(|snap| {
                if let Some(rec) = snap.idempotency.iter_mut().find(|r| r.key == "ic-a1") {
                    rec.entry.fingerprint = "f".repeat(64);
                }
            }),
        ),
        (
            "changed valid key",
            "assign",
            Box::new(|snap| {
                if let Some(rec) = snap.idempotency.iter_mut().find(|r| r.key == "ic-a1") {
                    rec.key = "ic-a1-renamed".to_owned();
                }
            }),
        ),
        (
            "corrupt response_json",
            "assign",
            Box::new(|snap| {
                if let Some(rec) = snap.idempotency.iter_mut().find(|r| r.key == "ic-a1") {
                    rec.entry.response_json = "{broken".to_owned();
                }
            }),
        ),
        (
            "missing referenced record",
            "assign",
            Box::new(move |snap| {
                if let Some(rec) = snap.idempotency.iter_mut().find(|r| r.key == "ic-a1") {
                    rec.entry.response_json = missing_task_json;
                }
            }),
        ),
    ];

    let mut failures = Vec::new();
    for (label, retry_op, mutate) in cases {
        let mut corrupt_snap: StoreSnapshot =
            serde_json::from_str(&base_json).expect("parse base snapshot");
        mutate(&mut corrupt_snap);
        let raw_corrupt = serde_json::to_string(&corrupt_snap).expect("serialize corrupt");
        assert_eq!(corrupt_snap.schema_version, 1, "case '{label}'");
        assert_ne!(
            raw_corrupt, base_json,
            "case '{label}' must actually mutate snapshot"
        );

        if !matches!(
            MemoryStore::restore_from_json(&raw_corrupt),
            Err(ReceiptError::StoreCorrupt)
        ) {
            failures.push(format!(
                "case '{label}': restore_from_json must reject with StoreCorrupt"
            ));
        }

        let store = MemoryStore::restore_from_json(&base_json).expect("restore base");
        store.mutate_snapshot_for_test(|s| *s = corrupt_snap.clone());
        let svc = TaskReceiptService::new_with_live_resolver(
            store,
            live_owner(vec![tab1.clone(), tab2.clone()]),
        );

        let retry_res = match retry_op {
            "assign" => svc
                .assign_task(
                    &console,
                    &worker_target(ws, &tb1.tab_id, Some(tb1.clone()), Some(repo1.path())),
                    a1_req.clone(),
                )
                .map(|_| ()),
            "submit" => svc
                .submit_report(
                    &worker_caller(ws, tb1.clone(), Some(repo1.path())),
                    s1_req.clone(),
                )
                .map(|_| ()),
            "review" => svc.review_delivery(&console, r1_req.clone()).map(|_| ()),
            other => unreachable!("unexpected op: {other}"),
        };
        if retry_res != Err(ReceiptError::StoreCorrupt) {
            failures.push(format!(
                "case '{label}': same-key {retry_op} retry must fail with StoreCorrupt, got {retry_res:?}"
            ));
        }

        let eval = evaluate_candidates(&svc, &verifier, &[tab1.clone(), tab2.clone()]);
        if eval.store_error != Some(ReceiptError::StoreCorrupt) || !eval.eligible.is_empty() {
            failures.push(format!(
                "case '{label}': evaluate_candidates must reject with StoreCorrupt and 0 eligible, got err={:?}, eligible={}",
                eval.store_error,
                eval.eligible.len()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn corrupt_store_blocks_review_and_skips_with_write_tx_callback() {
    use std::sync::atomic::AtomicBool;

    let ws = "ws-corrupt-tx";
    let console_id = "tab-console";
    let repo = TempDir::new("corrupt-tx-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/corrupt-tx");
    let tb = binding("tab-cor-1", AgentKind::Agy, 803, Some("conv-cor-1"), 1, 5);
    let tab = live_tab(ws, console_id, &tb, repo.path(), "feat/corrupt-tx");
    let service =
        TaskReceiptService::new_with_live_resolver(MemoryStore::new(), live_owner(vec![tab]));
    let console = console_caller(ws, console_id);
    let rev = code_rev(repo.path(), "feat/corrupt-tx", &sha);
    let rev_key = rev.key();

    service
        .assign_task(
            &console,
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "cor-a1".to_owned(),
                task_id: "t-cor-1".to_owned(),
                assignment_id: "a-cor-1".to_owned(),
                worker_tab_id: tb.tab_id.clone(),
                work_kind: WorkKind::CodeChange,
                summary: "seed for corrupt tx".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign");
    service
        .submit_report(
            &worker_caller(ws, tb, Some(repo.path())),
            SubmitReportRequest {
                idempotency_key: "cor-s1".to_owned(),
                task_id: "t-cor-1".to_owned(),
                assignment_id: "a-cor-1".to_owned(),
                delivery_id: "d-cor-1".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: rev,
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "submitted".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2_000,
            },
        )
        .expect("submit");

    // Inject dangling latest_decision_id on a Submitted task.
    service.store().mutate_snapshot_for_test(|snap| {
        if let Some(task) = snap
            .tasks
            .get_mut("default")
            .and_then(|m| m.get_mut("t-cor-1"))
        {
            task.latest_decision_id = Some("missing-dec".to_owned());
        }
    });

    // Collect all observations before asserting so no early panic hides another gap.
    let callback_ran = AtomicBool::new(false);
    let tx_err = service.store().with_write_tx(|_| {
        callback_ran.store(true, Ordering::SeqCst);
        Ok(())
    });
    let ran = callback_ran.load(Ordering::SeqCst);

    let rev_err = service.review_delivery(
        &console,
        ReviewRequest {
            idempotency_key: "cor-r1".to_owned(),
            decision_id: "dec-cor-1".to_owned(),
            task_id: "t-cor-1".to_owned(),
            assignment_id: "a-cor-1".to_owned(),
            delivery_id: "d-cor-1".to_owned(),
            reviewed_revision_key: rev_key,
            verdict: ReviewVerdict::Accept,
            reason_code: "ok".to_owned(),
            note: "should fail".to_owned(),
            current_workspace_console_tab_id: Some(console_id.to_owned()),
            claimed_caller_tab_id: None,
            now_ms: 3_000,
        },
    );

    let mut dec_exists = false;
    let mut key_exists = false;
    let mut dangling_preserved = false;
    service.store().mutate_snapshot_for_test(|snap| {
        dec_exists = snap.get_decision("default", "dec-cor-1").is_some();
        key_exists = snap.idempotency.iter().any(|r| r.key == "cor-r1");
        dangling_preserved = snap
            .get_task("default", "t-cor-1")
            .is_some_and(|t| t.latest_decision_id.as_deref() == Some("missing-dec"));
    });

    let mut failures = Vec::new();
    if tx_err != Err(ReceiptError::StoreCorrupt) {
        failures.push(format!(
            "with_write_tx must return Err(StoreCorrupt), got {tx_err:?}"
        ));
    }
    if ran {
        failures.push("with_write_tx MUST NOT execute callback on corrupt store".to_owned());
    }
    if rev_err != Err(ReceiptError::StoreCorrupt) {
        failures.push(format!(
            "review_delivery must return Err(StoreCorrupt), got {rev_err:?}"
        ));
    }
    if dec_exists {
        failures.push("review_delivery MUST NOT create dec-cor-1 on corrupt store".to_owned());
    }
    if key_exists {
        failures.push("review_delivery MUST NOT create cor-r1 idempotency key".to_owned());
    }
    if !dangling_preserved {
        failures.push("dangling latest_decision_id must remain untouched".to_owned());
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn git_verify_rejects_core_worktree_redirecting_to_clean_other_repo() {
    let dir = TempDir::new("core-worktree-redir");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    let repo_a = dir.path().join("repo-a-dirty");
    let (base_sha, sha_a) = init_repo_with_feature_branch(&repo_a, "feat/cwt");
    let readme_bytes = fs::read(repo_a.join("README.md")).expect("read README.md");
    let readme_sha = sha256_hex(&readme_bytes);

    let repo_b = dir.path().join("repo-b-clean");
    let clone_out = Command::new("git")
        .args(["clone", "--branch", "feat/cwt"])
        .arg(&repo_a)
        .arg(&repo_b)
        .output()
        .expect("clone repo B");
    assert!(clone_out.status.success(), "clone repo B failed");
    git(
        &repo_b,
        &["update-ref", "refs/remotes/origin/main", &base_sha],
    );
    git(
        &repo_b,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    let sha_b = git(&repo_b, &["rev-parse", "HEAD"]);
    assert_eq!(sha_a, sha_b);

    let merged = MapPrVerifier::new(vec![(
        "feat/cwt",
        PrLookupOutcome::Merged {
            pr_number: 94,
            head_oid: sha_a.clone(),
        },
    )]);

    // Positive control: clean repo B passes both checks.
    assert!(verify_code_delivery(&repo_b, "feat/cwt", &sha_b, None, &merged).is_empty());
    assert!(verify_non_code_artifact(&repo_b, Path::new("README.md"), &readme_sha).is_empty());

    // Dirty repo A and redirect its local core.worktree to clean repo B.
    fs::write(repo_a.join("wip.tmp"), "dirty A\n").expect("dirty repo A");
    let canon_b = fs::canonicalize(&repo_b).expect("canon repo B");
    git(
        &repo_a,
        &["config", "core.worktree", &canon_b.to_string_lossy()],
    );
    let toplevel = git(&repo_a, &["rev-parse", "--show-toplevel"]);
    assert_eq!(
        fs::canonicalize(toplevel).expect("canon toplevel"),
        canon_b,
        "core.worktree should redirect git -C repo_a to repo_b"
    );
    assert!(
        git(
            &repo_a,
            &["status", "--porcelain=v1", "--untracked-files=all", "-z"],
        )
        .is_empty(),
        "redirected git status looks clean against repo_b"
    );

    let code_reasons = verify_code_delivery(&repo_a, "feat/cwt", &sha_a, None, &merged);
    let art_reasons = verify_non_code_artifact(&repo_a, Path::new("README.md"), &readme_sha);
    let mut failures = Vec::new();
    if code_reasons.is_empty() {
        failures.push(
            "verify_code_delivery MUST reject repo_a when core.worktree points to clean repo_b"
                .to_owned(),
        );
    }
    if art_reasons.is_empty() {
        failures.push(
            "verify_non_code_artifact MUST reject repo_a when core.worktree points to clean repo_b"
                .to_owned(),
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn code_delivery_under_symlinked_dot_git_to_external_clean_repo_is_retained() {
    let dir = TempDir::new("symlink-dot-git-code");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    let external_clean = dir.path().join("external-clean");
    let (_, sha) = init_repo_with_feature_branch(&external_clean, "feat/ext-code");
    let nested = dir.path().join("workspace/nested");
    let tracked = git(&external_clean, &["ls-files", "-z"]);
    for rel in tracked.split('\0').filter(|s| !s.is_empty()) {
        let src = external_clean.join(rel);
        let dst = nested.join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).expect("create nested parent");
        }
        fs::copy(&src, &dst).expect("copy tracked file");
        let mode = fs::metadata(&src).expect("stat src").permissions().mode();
        fs::set_permissions(&dst, fs::Permissions::from_mode(mode)).expect("preserve mode");
    }
    std::os::unix::fs::symlink(external_clean.join(".git"), nested.join(".git"))
        .expect("symlink nested/.git");
    assert!(
        git(
            &nested,
            &["status", "--porcelain=v1", "--untracked-files=all", "-z"],
        )
        .is_empty(),
        "nested symlink view must appear clean to git status"
    );

    let merged = MapPrVerifier::new(vec![(
        "feat/ext-code",
        PrLookupOutcome::Merged {
            pr_number: 95,
            head_oid: sha.clone(),
        },
    )]);
    let reasons = verify_code_delivery(&nested, "feat/ext-code", &sha, None, &merged);
    assert!(
        reasons.contains(&RetentionReason::WorktreeCheckFailed),
        "verify_code_delivery MUST reject symlinked .git with WorktreeCheckFailed, got {reasons:?}"
    );
}

#[test]
fn verify_code_delivery_rejects_branch_remote_config_error_and_allows_unset() {
    use home::Alone;

    let dir = TempDir::new("br-remote-err");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let child_home = dir.path().join("child-home");
    let child_tmp = dir.path().join("child-tmp");
    let fake_bin = dir.path().join("fake-bin");
    fs::create_dir_all(&child_home).expect("child home");
    fs::create_dir_all(&child_tmp).expect("child tmp");
    fs::create_dir_all(&fake_bin).expect("fake bin");
    fs::set_permissions(&child_home, fs::Permissions::from_mode(0o700)).expect("chmod home");
    fs::set_permissions(&child_tmp, fs::Permissions::from_mode(0o700)).expect("chmod tmp");
    fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o700)).expect("chmod fake bin");

    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).expect("repo dir");
    fs::create_dir(repo.join(".git")).expect("fixture git marker");
    let sha = "b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3";
    let _ = write_stub_script(
        &fake_bin,
        "git",
        &format!(
            r#"case "$*" in
  *"rev-parse --is-inside-work-tree"*)
    echo 'true'
    exit 0
    ;;
  *"rev-parse --show-toplevel"*)
    echo '{repo}'
    exit 0
    ;;
  *"symbolic-ref --quiet --short HEAD"*)
    echo 'feat/br-err'
    exit 0
    ;;
  *"config --get branch.feat/br-err.remote"*)
    exit "$RUSTERM_TEST_BR_EXIT"
    ;;
  *"symbolic-ref --quiet refs/remotes/origin/HEAD"*)
    echo 'refs/remotes/origin/main'
    exit 0
    ;;
  *"status --porcelain=v1 --untracked-files=all -z"*)
    exit 0
    ;;
  *"rev-parse HEAD"*)
    echo '{sha}'
    exit 0
    ;;
  *)
    exit 1
    ;;
esac"#,
            repo = repo.display(),
        ),
    );

    let exe = std::env::current_exe().expect("current test exe");
    let mut failures = Vec::new();
    for code in ["1", "2", "128"] {
        let mut cmd = Command::new(&exe);
        cmd.alone()
            .env("HOME", &child_home)
            .env("TMPDIR", &child_tmp)
            .env("PATH", &fake_bin)
            .env("RUSTERM_TEST_BR_EXIT", code)
            .env("RUSTERM_TEST_BR_REPO", &repo)
            .env("RUSTERM_TEST_BR_SHA", sha)
            .args([
                "--exact",
                "verify_code_delivery_branch_remote_exit_child",
                "--nocapture",
            ]);
        let (status, stdout, stderr) =
            run_isolated_child_bounded(dir.path(), &format!("br-exit-{code}"), cmd);
        if !status.success() {
            failures.push(format!(
                "branch remote exit '{code}' failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n---\n"));
}

#[test]
fn verify_code_delivery_branch_remote_exit_child() {
    use std::sync::atomic::AtomicBool;

    let Ok(code) = std::env::var("RUSTERM_TEST_BR_EXIT") else {
        return;
    };
    let repo = PathBuf::from(std::env::var_os("RUSTERM_TEST_BR_REPO").expect("repo"));
    let sha = std::env::var("RUSTERM_TEST_BR_SHA").expect("sha");

    struct CountingPrVerifier {
        sha: String,
        called: AtomicBool,
    }
    impl PrVerifier for CountingPrVerifier {
        fn check_branch(
            &self,
            _repo_root: &Path,
            _branch: &str,
            _hint: Option<&PrHint>,
        ) -> PrLookupOutcome {
            self.called.store(true, Ordering::SeqCst);
            PrLookupOutcome::Merged {
                pr_number: 96,
                head_oid: self.sha.clone(),
            }
        }
    }

    let verifier = CountingPrVerifier {
        sha: sha.clone(),
        called: AtomicBool::new(false),
    };
    let reasons = verify_code_delivery(&repo, "feat/br-err", &sha, None, &verifier);
    let was_called = verifier.called.load(Ordering::SeqCst);
    match code.as_str() {
        "1" => {
            assert!(
                reasons.is_empty() && was_called,
                "exit 1 (unset) must fall back to origin: reasons={reasons:?}, called={was_called}"
            );
        }
        "2" | "128" => {
            assert!(
                reasons.contains(&RetentionReason::WorktreeCheckFailed) && !was_called,
                "exit {code} MUST fail closed with WorktreeCheckFailed and NOT invoke provider: reasons={reasons:?}, called={was_called}"
            );
        }
        other => panic!("unexpected code: {other}"),
    }
}

#[test]
fn non_code_artifact_rejects_bare_repo_or_unexpected_inside_work_tree_stdout() {
    use home::Alone;

    let dir = TempDir::new("bare-and-unexpected");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    // Case A: bare git repository with a file inside MUST NOT pass as non-git.
    let bare = dir.path().join("bare.git");
    let init_out = Command::new("git")
        .args(["init", "--bare"])
        .arg(&bare)
        .output()
        .expect("init bare");
    assert!(init_out.status.success(), "git init --bare failed");
    let bytes = b"bare repo report\n";
    let sha = sha256_hex(bytes);
    fs::write(bare.join("report.md"), bytes).expect("write report");
    let bare_reasons = verify_non_code_artifact(&bare, Path::new("report.md"), &sha);

    // Case B: fake git returning `false` or abnormal stdout with exit 0 while `.git` exists.
    let child_home = dir.path().join("child-home");
    let child_tmp = dir.path().join("child-tmp");
    let fake_bin = dir.path().join("fake-bin");
    let marker_repo = dir.path().join("marker-repo");
    fs::create_dir_all(&child_home).expect("child home");
    fs::create_dir_all(&child_tmp).expect("child tmp");
    fs::create_dir_all(&fake_bin).expect("fake bin");
    fs::create_dir_all(marker_repo.join(".git")).expect("marker .git");
    fs::write(marker_repo.join("report.md"), bytes).expect("write marker report");
    fs::set_permissions(&child_home, fs::Permissions::from_mode(0o700)).expect("chmod home");
    fs::set_permissions(&child_tmp, fs::Permissions::from_mode(0o700)).expect("chmod tmp");
    fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o700)).expect("chmod fake bin");

    let _ = write_stub_script(
        &fake_bin,
        "git",
        r#"case "$*" in
  *"rev-parse --is-inside-work-tree"*)
    echo "$RUSTERM_TEST_INSIDE_STDOUT"
    exit 0
    ;;
  *)
    exit 1
    ;;
esac"#,
    );

    let exe = std::env::current_exe().expect("current test exe");
    let mut failures = Vec::new();
    if !bare_reasons.contains(&RetentionReason::WorktreeCheckFailed) {
        failures.push(format!(
            "bare repo MUST fail closed with WorktreeCheckFailed, got {bare_reasons:?}"
        ));
    }
    for out_val in ["false", "unexpected"] {
        let mut cmd = Command::new(&exe);
        cmd.alone()
            .env("HOME", &child_home)
            .env("TMPDIR", &child_tmp)
            .env("PATH", &fake_bin)
            .env("RUSTERM_TEST_INSIDE_STDOUT", out_val)
            .env("RUSTERM_TEST_MARKER_REPO", &marker_repo)
            .env("RUSTERM_TEST_MARKER_SHA", &sha)
            .args([
                "--exact",
                "non_code_artifact_inside_work_tree_stdout_child",
                "--nocapture",
            ]);
        let (status, stdout, stderr) =
            run_isolated_child_bounded(dir.path(), &format!("inside-{out_val}"), cmd);
        if !status.success() {
            failures.push(format!(
                "inside-work-tree stdout '{out_val}' failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n---\n"));
}

#[test]
fn non_code_artifact_inside_work_tree_stdout_child() {
    let Ok(out_val) = std::env::var("RUSTERM_TEST_INSIDE_STDOUT") else {
        return;
    };
    let repo = PathBuf::from(std::env::var_os("RUSTERM_TEST_MARKER_REPO").expect("repo"));
    let sha = std::env::var("RUSTERM_TEST_MARKER_SHA").expect("sha");
    let reasons = verify_non_code_artifact(&repo, Path::new("report.md"), &sha);
    assert!(
        reasons.contains(&RetentionReason::WorktreeCheckFailed),
        "unexpected --is-inside-work-tree stdout '{out_val}' with .git marker MUST fail closed, got {reasons:?}"
    );
}

#[test]
fn non_code_artifact_rejects_broken_dot_git_above_canon_root_and_preserves_valid_subdir() {
    let dir = TempDir::new("broken-above-root");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    let bytes = b"subdir report\n";
    let sha = sha256_hex(bytes);

    // Positive control A: legitimate subdir inside a clean real git repo.
    let clean_repo = dir.path().join("clean-repo");
    let (_, _) = init_repo_with_feature_branch(&clean_repo, "feat/clean-sub");
    let clean_sub = clean_repo.join("sub");
    fs::create_dir_all(&clean_sub).expect("clean sub");
    fs::write(clean_sub.join("report.md"), bytes).expect("write clean sub report");
    git(&clean_repo, &["add", "sub/report.md"]);
    git(&clean_repo, &["commit", "-m", "track sub report"]);
    let clean_sub_reasons = verify_non_code_artifact(&clean_sub, Path::new("report.md"), &sha);

    // Positive control B: legitimate plain non-git directory.
    let plain_sub = dir.path().join("plain/sub");
    fs::create_dir_all(&plain_sub).expect("plain sub");
    fs::write(plain_sub.join("report.md"), bytes).expect("write plain sub report");
    let plain_reasons = verify_non_code_artifact(&plain_sub, Path::new("report.md"), &sha);

    // Negative: broken `.git` one level ABOVE `canon_root`.
    let broken_outer = dir.path().join("broken-outer");
    let broken_sub = broken_outer.join("sub");
    fs::create_dir_all(&broken_sub).expect("broken sub");
    fs::write(
        broken_outer.join(".git"),
        format!("gitdir: {}\n", dir.path().join("nonexistent-dir").display()),
    )
    .expect("write broken outer .git");
    fs::write(broken_sub.join("report.md"), bytes).expect("write broken sub report");
    let broken_reasons = verify_non_code_artifact(&broken_sub, Path::new("report.md"), &sha);

    let mut failures = Vec::new();
    if !clean_sub_reasons.is_empty() {
        failures.push(format!(
            "valid clean repo subdir must pass, got {clean_sub_reasons:?}"
        ));
    }
    if !plain_reasons.is_empty() {
        failures.push(format!(
            "plain non-git subdir must pass, got {plain_reasons:?}"
        ));
    }
    if !broken_reasons.contains(&RetentionReason::WorktreeCheckFailed) {
        failures.push(format!(
            "broken .git above canon_root MUST fail closed with WorktreeCheckFailed, got {broken_reasons:?}"
        ));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn assign_rejects_after_lock_wait_when_active_task_generation_advanced() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let ws = "ws-qgen";
    let console_id = "tab-console";
    let repo = TempDir::new("qgen-repo");
    let (_, _) = init_repo_with_feature_branch(repo.path(), "feat/qgen");
    let tb1 = binding("tab-qgen", AgentKind::Claude, 901, Some("conv-qgen"), 1, 5);
    let tb2 = binding("tab-qgen", AgentKind::Claude, 901, Some("conv-qgen"), 2, 5);
    let tab = live_tab(ws, console_id, &tb1, repo.path(), "feat/qgen");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = Arc::new(TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    ));

    // Seed initial task at gen 1 while owner is genuinely at gen 1.
    service
        .assign_task(
            &console_caller(ws, console_id),
            &worker_target(ws, &tb1.tab_id, Some(tb1.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "a-qgen-1".to_owned(),
                task_id: "t-qgen-1".to_owned(),
                assignment_id: "a-qgen-1".to_owned(),
                worker_tab_id: "tab-qgen".to_owned(),
                work_kind: WorkKind::CodeChange,
                summary: "initial gen 1".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("seed gen 1");

    // Advance owner to gen 2 before queuing the gen 2 assignment.
    owner.mutate_tab("tab-qgen", |t| {
        t.active_task_generation = 2;
    });

    let (start_tx, start_rx) = mpsc::channel::<()>();
    let (queued_tx, queued_rx) = mpsc::channel::<()>();
    service.store().set_on_write_enter(move || {
        queued_tx
            .send(())
            .expect("signal assign queued on task lock");
    });

    let svc_assign = Arc::clone(&service);
    let assign_root = repo.path().to_path_buf();
    let assign_result = std::thread::scope(|s| {
        let handle = s.spawn(move || {
            start_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for lock holder");
            svc_assign.assign_task(
                &console_caller(ws, console_id),
                &worker_target(ws, "tab-qgen", Some(tb2), Some(&assign_root)),
                AssignRequest {
                    idempotency_key: "a-qgen-2".to_owned(),
                    task_id: "t-qgen-2".to_owned(),
                    assignment_id: "a-qgen-2".to_owned(),
                    worker_tab_id: "tab-qgen".to_owned(),
                    work_kind: WorkKind::CodeChange,
                    summary: "stale gen 2".to_owned(),
                    claimed_caller_tab_id: None,
                    now_ms: 2_000,
                },
            )
        });
        service
            .store()
            .with_serialized_read(|_| {
                start_tx.send(()).expect("start queued assign");
                queued_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("assign reached task lock");
                owner.mutate_tab("tab-qgen", |t| {
                    t.active_task_generation = 3;
                });
                Ok(())
            })
            .expect("hold task lock");
        handle.join().expect("join assign thread")
    });

    assert!(
        assign_result.is_err(),
        "assign_task for gen 2 MUST reject when owner active_task_generation advanced to 3"
    );
    assert_eq!(
        service.get_task("default", "t-qgen-2"),
        Err(ReceiptError::NotFound)
    );
    assert!(!service.store().has_idempotency_key("a-qgen-2"));
    assert_eq!(
        service
            .store()
            .latest_task_for_tab("default", "tab-qgen")
            .expect("latest task")
            .map(|t| t.task_id),
        Some("t-qgen-1".to_owned()),
        "rejected assign MUST NOT advance latest_task_for_tab"
    );
}

#[test]
fn submit_rejects_after_lock_wait_when_input_seq_advanced_and_retry_rejects() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let ws = "ws-qseq";
    let console_id = "tab-console";
    let repo = TempDir::new("qseq-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/qseq");
    let tb = binding("tab-qseq", AgentKind::Agy, 902, Some("conv-qseq"), 1, 5);
    let tab = live_tab(ws, console_id, &tb, repo.path(), "feat/qseq");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = Arc::new(TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    ));

    service
        .assign_task(
            &console_caller(ws, console_id),
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "a-qseq-1".to_owned(),
                task_id: "t-qseq-1".to_owned(),
                assignment_id: "a-qseq-1".to_owned(),
                worker_tab_id: "tab-qseq".to_owned(),
                work_kind: WorkKind::CodeChange,
                summary: "seed for input_seq race".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign");

    let rev = code_rev(repo.path(), "feat/qseq", &sha);
    let req = SubmitReportRequest {
        idempotency_key: "s-qseq-1".to_owned(),
        task_id: "t-qseq-1".to_owned(),
        assignment_id: "a-qseq-1".to_owned(),
        delivery_id: "d-qseq-1".to_owned(),
        report_kind: ReportKind::Delivery,
        checked_revision: rev,
        pr_hint: None,
        checks: vec![],
        evidence_refs: vec![],
        unverified_parts: vec![],
        summary: "stale input_seq 5".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 2_000,
    };

    let (start_tx, start_rx) = mpsc::channel::<()>();
    let (queued_tx, queued_rx) = mpsc::channel::<()>();
    service.store().set_on_write_enter(move || {
        queued_tx
            .send(())
            .expect("signal submit queued on task lock");
    });

    let svc_sub = Arc::clone(&service);
    let tb_sub = tb.clone();
    let root_sub = repo.path().to_path_buf();
    let req_thread = req.clone();
    let submit_result = std::thread::scope(|s| {
        let handle = s.spawn(move || {
            start_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for lock holder");
            svc_sub.submit_report(&worker_caller(ws, tb_sub, Some(&root_sub)), req_thread)
        });
        service
            .store()
            .with_serialized_read(|_| {
                start_tx.send(()).expect("start queued submit");
                queued_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("submit reached task lock");
                owner.mutate_tab("tab-qseq", |t| {
                    t.input_seq = 6;
                });
                Ok(())
            })
            .expect("hold task lock");
        handle.join().expect("join submit thread")
    });

    let mut failures = Vec::new();
    if submit_result.is_ok() {
        failures.push(
            "submit_report with input_seq=5 MUST reject when owner input_seq advanced to 6"
                .to_owned(),
        );
    }
    if service
        .store()
        .get_delivery("default", "d-qseq-1")
        .expect("get delivery")
        .is_some()
    {
        failures.push("stale submit MUST NOT record delivery with input_seq=5".to_owned());
    }
    if service.store().has_idempotency_key("s-qseq-1") {
        failures.push("stale submit MUST NOT leave idempotency key s-qseq-1".to_owned());
    }

    // Retry check: restore matching input_seq=5, submit cleanly, then advance to 6.
    owner.mutate_tab("tab-qseq", |t| {
        t.input_seq = 5;
    });
    if service
        .store()
        .get_delivery("default", "d-qseq-1")
        .expect("get delivery")
        .is_none()
    {
        let _ = service
            .submit_report(
                &worker_caller(ws, tb.clone(), Some(repo.path())),
                req.clone(),
            )
            .expect("valid submit at input_seq=5");
    }
    owner.mutate_tab("tab-qseq", |t| {
        t.input_seq = 6;
    });
    if service
        .submit_report(&worker_caller(ws, tb, Some(repo.path())), req)
        .is_ok()
    {
        failures.push(
            "same-key submit retry MUST NOT replay old success after input_seq advanced 5->6"
                .to_owned(),
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn submit_allows_older_task_generation_on_same_live_instance_when_now_at_gen2() {
    let ws = "ws-qmg";
    let console_id = "tab-console";
    let repo = TempDir::new("qmg-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/qmg");
    let tb1 = binding("tab-qmg", AgentKind::Claude, 903, Some("conv-qmg"), 1, 5);
    let tb2 = binding("tab-qmg", AgentKind::Claude, 903, Some("conv-qmg"), 2, 5);
    let tab = live_tab(ws, console_id, &tb1, repo.path(), "feat/qmg");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    );
    let console = console_caller(ws, console_id);

    service
        .assign_task(
            &console,
            &worker_target(ws, &tb1.tab_id, Some(tb1.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "a-qmg-1".to_owned(),
                task_id: "t-qmg-1".to_owned(),
                assignment_id: "a-qmg-1".to_owned(),
                worker_tab_id: "tab-qmg".to_owned(),
                work_kind: WorkKind::CodeChange,
                summary: "gen 1 task".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign gen 1");
    owner.mutate_tab("tab-qmg", |t| {
        t.active_task_generation = 2;
    });
    service
        .assign_task(
            &console,
            &worker_target(ws, &tb2.tab_id, Some(tb2.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "a-qmg-2".to_owned(),
                task_id: "t-qmg-2".to_owned(),
                assignment_id: "a-qmg-2".to_owned(),
                worker_tab_id: "tab-qmg".to_owned(),
                work_kind: WorkKind::CodeChange,
                summary: "gen 2 task".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_100,
            },
        )
        .expect("assign gen 2");

    let rev = code_rev(repo.path(), "feat/qmg", &sha);
    service
        .submit_report(
            &worker_caller(ws, tb1, Some(repo.path())),
            SubmitReportRequest {
                idempotency_key: "s-qmg-1".to_owned(),
                task_id: "t-qmg-1".to_owned(),
                assignment_id: "a-qmg-1".to_owned(),
                delivery_id: "d-qmg-1".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: rev.clone(),
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "gen 1 delivery while owner at gen 2".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2_000,
            },
        )
        .expect("older gen 1 task must still submit cleanly while owner is at gen 2");
    service
        .submit_report(
            &worker_caller(ws, tb2, Some(repo.path())),
            SubmitReportRequest {
                idempotency_key: "s-qmg-2".to_owned(),
                task_id: "t-qmg-2".to_owned(),
                assignment_id: "a-qmg-2".to_owned(),
                delivery_id: "d-qmg-2".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: rev,
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "gen 2 delivery".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2_100,
            },
        )
        .expect("gen 2 task must submit cleanly");
}

#[test]
fn submit_rejects_when_console_changed_before_or_during_lock_wait_and_retry_rejects() {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let ws = "ws-qsubc";
    let old_console = "tab-console-old";
    let new_console = "tab-console-new";
    let repo = TempDir::new("qsubc-repo");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/qsubc");
    let tb = binding("tab-qsubc", AgentKind::Codex, 904, Some("conv-qsubc"), 1, 5);
    let tab = live_tab(ws, old_console, &tb, repo.path(), "feat/qsubc");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = Arc::new(TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    ));

    service
        .assign_task(
            &console_caller(ws, old_console),
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "a-qsubc-1".to_owned(),
                task_id: "t-qsubc-1".to_owned(),
                assignment_id: "a-qsubc-1".to_owned(),
                worker_tab_id: "tab-qsubc".to_owned(),
                work_kind: WorkKind::CodeChange,
                summary: "seed for submit console switch".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign");

    let rev = code_rev(repo.path(), "feat/qsubc", &sha);
    let req = SubmitReportRequest {
        idempotency_key: "s-qsubc-1".to_owned(),
        task_id: "t-qsubc-1".to_owned(),
        assignment_id: "a-qsubc-1".to_owned(),
        delivery_id: "d-qsubc-1".to_owned(),
        report_kind: ReportKind::Delivery,
        checked_revision: rev,
        pr_hint: None,
        checks: vec![],
        evidence_refs: vec![],
        unverified_parts: vec![],
        summary: "submit while console switches".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 2_000,
    };

    // Case A: console changes WHILE waiting for the store lock.
    let (start_tx, start_rx) = mpsc::channel::<()>();
    let (queued_tx, queued_rx) = mpsc::channel::<()>();
    service.store().set_on_write_enter(move || {
        queued_tx
            .send(())
            .expect("signal submit queued on task lock");
    });
    let svc_sub = Arc::clone(&service);
    let tb_sub = tb.clone();
    let root_sub = repo.path().to_path_buf();
    let req_thread = req.clone();
    let lock_res = std::thread::scope(|s| {
        let handle = s.spawn(move || {
            start_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for lock holder");
            svc_sub.submit_report(&worker_caller(ws, tb_sub, Some(&root_sub)), req_thread)
        });
        service
            .store()
            .with_serialized_read(|_| {
                start_tx.send(()).expect("start queued submit");
                queued_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("submit reached task lock");
                owner.mutate_tab("tab-qsubc", |t| {
                    t.workspace_console_tab_id = Some(new_console.to_owned());
                });
                Ok(())
            })
            .expect("hold task lock");
        handle.join().expect("join submit thread")
    });

    let mut failures = Vec::new();
    if lock_res.is_ok() {
        failures.push(
            "submit_report MUST reject after lock wait when workspace console changed".to_owned(),
        );
    }
    if service
        .store()
        .get_delivery("default", "d-qsubc-1")
        .expect("get delivery")
        .is_some()
    {
        failures.push("rejected submit MUST NOT persist d-qsubc-1".to_owned());
    }
    if service.store().has_idempotency_key("s-qsubc-1") {
        failures.push("rejected submit MUST NOT leave idempotency key s-qsubc-1".to_owned());
    }

    // Case B: restore original console, submit succeeds; switch console -> same-key retry rejected.
    owner.mutate_tab("tab-qsubc", |t| {
        t.workspace_console_tab_id = Some(old_console.to_owned());
    });
    if service
        .store()
        .get_delivery("default", "d-qsubc-1")
        .expect("get delivery")
        .is_none()
    {
        let _ = service
            .submit_report(
                &worker_caller(ws, tb.clone(), Some(repo.path())),
                req.clone(),
            )
            .expect("valid submit under original console");
    }
    owner.mutate_tab("tab-qsubc", |t| {
        t.workspace_console_tab_id = Some(new_console.to_owned());
    });
    if service
        .submit_report(&worker_caller(ws, tb, Some(repo.path())), req)
        .is_ok()
    {
        failures
            .push("same-key submit retry MUST reject after workspace console changed".to_owned());
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn submit_retry_rejects_when_both_owner_and_caller_advanced_input_seq() {
    let ws = "ws-fresh-seq";
    let console_id = "tab-console";
    let repo = TempDir::new("fresh-seq-repo");
    fs::set_permissions(repo.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/fresh-seq");
    let tb_seq5 = binding("tab-fs", AgentKind::Claude, 951, Some("conv-fs"), 1, 5);
    let mut tb_seq6 = tb_seq5.clone();
    tb_seq6.input_seq = 6;
    let tab = live_tab(ws, console_id, &tb_seq5, repo.path(), "feat/fresh-seq");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    );

    service
        .assign_task(
            &console_caller(ws, console_id),
            &worker_target(
                ws,
                &tb_seq5.tab_id,
                Some(tb_seq5.clone()),
                Some(repo.path()),
            ),
            AssignRequest {
                idempotency_key: "a-fs-1".to_owned(),
                task_id: "t-fs-1".to_owned(),
                assignment_id: "a-fs-1".to_owned(),
                worker_tab_id: "tab-fs".to_owned(),
                work_kind: WorkKind::CodeChange,
                summary: "assign at seq 5".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign");

    let req = SubmitReportRequest {
        idempotency_key: "s-fs-1".to_owned(),
        task_id: "t-fs-1".to_owned(),
        assignment_id: "a-fs-1".to_owned(),
        delivery_id: "d-fs-1".to_owned(),
        report_kind: ReportKind::Delivery,
        checked_revision: code_rev(repo.path(), "feat/fresh-seq", &sha),
        pr_hint: None,
        checks: vec![],
        evidence_refs: vec![],
        unverified_parts: vec![],
        summary: "delivery at seq 5".to_owned(),
        claimed_caller_tab_id: None,
        now_ms: 2_000,
    };

    let delivered = service
        .submit_report(
            &worker_caller(ws, tb_seq5.clone(), Some(repo.path())),
            req.clone(),
        )
        .expect("initial submit at seq 5");
    assert_eq!(delivered.binding.input_seq, 5);

    // Positive control: identical retry at seq 5 replays exact delivery.
    assert_eq!(
        service
            .submit_report(&worker_caller(ws, tb_seq5, Some(repo.path())), req.clone())
            .expect("retry at seq 5 replays"),
        delivered
    );

    // Both owner AND server-derived caller binding now report input_seq = 6.
    owner.mutate_tab("tab-fs", |t| {
        t.input_seq = 6;
    });
    let retry_seq6 = service.submit_report(&worker_caller(ws, tb_seq6, Some(repo.path())), req);
    assert!(
        retry_seq6.is_err(),
        "retry with both owner and caller at input_seq=6 MUST NOT replay seq=5 delivery, got {retry_seq6:?}"
    );
    let stored = service
        .store()
        .get_delivery("default", "d-fs-1")
        .expect("get delivery")
        .expect("delivery exists");
    assert_eq!(stored.binding.input_seq, 5);
    assert_eq!(
        service.get_task("default", "t-fs-1").expect("task").state,
        TaskState::Submitted
    );
}

#[test]
fn git_verify_rejects_nested_core_worktree_pointing_to_ancestor_b() {
    let dir = TempDir::new("nested-cwt-anc");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    // B is a clean git repo ignoring `work/`.
    let repo_b = dir.path().join("repo-b");
    let (base_sha, _) = init_repo_with_feature_branch(&repo_b, "feat/anc");
    fs::write(repo_b.join(".gitignore"), "work/\n").expect("write gitignore");
    git(&repo_b, &["add", ".gitignore"]);
    git(&repo_b, &["commit", "-m", "ignore work/"]);
    let sha_b = git(&repo_b, &["rev-parse", "HEAD"]);
    let readme_bytes = fs::read(repo_b.join("README.md")).expect("read README.md");
    let readme_sha = sha256_hex(&readme_bytes);

    // A = B/work has its own `.git` repo, same branch & HEAD, local `core.worktree = B`,
    // and a real untracked dirty file ignored by B.
    let repo_a = repo_b.join("work");
    let clone_out = Command::new("git")
        .args(["clone", "--branch", "feat/anc"])
        .arg(&repo_b)
        .arg(&repo_a)
        .output()
        .expect("clone B into B/work");
    assert!(clone_out.status.success(), "clone into B/work failed");
    git(
        &repo_a,
        &["update-ref", "refs/remotes/origin/main", &base_sha],
    );
    git(
        &repo_a,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    let canon_b = fs::canonicalize(&repo_b).expect("canon B");
    git(
        &repo_a,
        &["config", "core.worktree", &canon_b.to_string_lossy()],
    );
    fs::write(repo_a.join("wip.tmp"), "dirty A\n").expect("dirty A");

    // Preconditions: git -C A resolves to B and status looks completely clean.
    let toplevel = git(&repo_a, &["rev-parse", "--show-toplevel"]);
    assert_eq!(
        fs::canonicalize(toplevel).expect("canon toplevel"),
        canon_b,
        "git -C A rev-parse --show-toplevel must resolve to ancestor B"
    );
    assert!(
        git(
            &repo_a,
            &["status", "--porcelain=v1", "--untracked-files=all", "-z"],
        )
        .is_empty(),
        "redirected git -C A status looks clean"
    );

    let merged = MapPrVerifier::new(vec![(
        "feat/anc",
        PrLookupOutcome::Merged {
            pr_number: 97,
            head_oid: sha_b.clone(),
        },
    )]);

    // Positive control: legitimate clean linked git worktree (.git file, not symlink) passes.
    let wt_dir = dir.path().join("linked-wt");
    git(
        &repo_b,
        &[
            "worktree",
            "add",
            "-b",
            "feat/anc-wt",
            &wt_dir.to_string_lossy(),
            &sha_b,
        ],
    );
    let merged_wt = MapPrVerifier::new(vec![(
        "feat/anc-wt",
        PrLookupOutcome::Merged {
            pr_number: 98,
            head_oid: sha_b.clone(),
        },
    )]);
    assert!(verify_code_delivery(&wt_dir, "feat/anc-wt", &sha_b, None, &merged_wt).is_empty());
    assert!(verify_non_code_artifact(&wt_dir, Path::new("README.md"), &readme_sha).is_empty());

    // Negative: A = B/work MUST NOT pass code or non-code verification.
    let code_reasons = verify_code_delivery(&repo_a, "feat/anc", &sha_b, None, &merged);
    let art_reasons = verify_non_code_artifact(&repo_a, Path::new("README.md"), &readme_sha);
    let mut failures = Vec::new();
    if code_reasons.is_empty() {
        failures.push(
            "verify_code_delivery MUST reject A=B/work when core.worktree points to ancestor B"
                .to_owned(),
        );
    }
    if art_reasons.is_empty() {
        failures.push(
            "verify_non_code_artifact MUST reject A=B/work when core.worktree points to ancestor B"
                .to_owned(),
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn assign_rejects_regressing_generation_after_higher_generation_recorded() {
    let ws = "ws-regress-gen";
    let console_id = "tab-console";
    let repo = TempDir::new("regress-gen-repo");
    fs::set_permissions(repo.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let (_, _) = init_repo_with_feature_branch(repo.path(), "feat/regress-gen");
    let tb1 = binding("tab-rg", AgentKind::Agy, 952, Some("conv-rg"), 1, 5);
    let tb2 = binding("tab-rg", AgentKind::Agy, 952, Some("conv-rg"), 2, 5);
    let tab = live_tab(ws, console_id, &tb1, repo.path(), "feat/regress-gen");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let service = TaskReceiptService::new_with_live_resolver(
        MemoryStore::new(),
        Arc::clone(&owner) as Arc<dyn LiveTargetResolver>,
    );
    let console = console_caller(ws, console_id);

    // Assign gen 2 first while owner is still at active_task_generation = 1.
    service
        .assign_task(
            &console,
            &worker_target(ws, &tb2.tab_id, Some(tb2.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "a-rg-2".to_owned(),
                task_id: "t-rg-2".to_owned(),
                assignment_id: "a-rg-2".to_owned(),
                worker_tab_id: "tab-rg".to_owned(),
                work_kind: WorkKind::CodeChange,
                summary: "higher gen 2 task".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign gen 2");

    // Attempting to assign older gen 1 MUST NOT succeed or overwrite latest_task_for_tab.
    let stale_res = service.assign_task(
        &console,
        &worker_target(ws, &tb1.tab_id, Some(tb1.clone()), Some(repo.path())),
        AssignRequest {
            idempotency_key: "a-rg-1".to_owned(),
            task_id: "t-rg-1".to_owned(),
            assignment_id: "a-rg-1".to_owned(),
            worker_tab_id: "tab-rg".to_owned(),
            work_kind: WorkKind::CodeChange,
            summary: "regressing gen 1 task".to_owned(),
            claimed_caller_tab_id: None,
            now_ms: 2_000,
        },
    );
    assert!(
        stale_res.is_err(),
        "assign_task for gen 1 MUST reject after gen 2 is already recorded, got {stale_res:?}"
    );
    assert_eq!(
        service.get_task("default", "t-rg-1"),
        Err(ReceiptError::NotFound)
    );
    assert_eq!(
        service
            .store()
            .latest_task_for_tab("default", "tab-rg")
            .expect("latest task")
            .map(|t| t.task_id),
        Some("t-rg-2".to_owned()),
        "regressing gen 1 MUST NOT overwrite latest_task_for_tab"
    );
}

struct SnapshotThenMutateResolver {
    owner: Arc<FakeTerminalOwner>,
    on_first_lookup: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl SnapshotThenMutateResolver {
    fn new(owner: Arc<FakeTerminalOwner>) -> Self {
        Self {
            owner,
            on_first_lookup: Mutex::new(None),
        }
    }

    fn arm(&self, hook: impl FnOnce() + Send + 'static) {
        *self.on_first_lookup.lock().expect("hook lock") = Some(Box::new(hook));
    }
}

impl LiveTargetResolver for SnapshotThenMutateResolver {
    fn lookup_live_target(
        &self,
        profile_id: &str,
        workspace_key: &str,
        tab_id: &str,
    ) -> Option<LiveTargetState> {
        // First capture the real valid snapshot from owner.
        let captured = self
            .owner
            .lookup_live_target(profile_id, workspace_key, tab_id);
        let hook = self.on_first_lookup.lock().expect("hook lock").take();
        if let Some(cb) = hook {
            cb();
        }
        // Return the captured snapshot on that call; all subsequent calls read real latest state.
        captured
    }

    fn lock_live_target(&self) -> Result<Box<dyn LiveTargetGuard + '_>, ReceiptError> {
        self.owner.lock_live_target()
    }
}

#[test]
fn assign_rechecks_live_authority_before_commit_after_initial_lookup() {
    use std::sync::mpsc;
    use std::time::Duration;

    let ws = "ws-tx-assign";
    let old_console = "tab-console-old";
    let new_console = "tab-console-new";
    let repo = TempDir::new("tx-assign-repo");
    fs::set_permissions(repo.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let (_, _) = init_repo_with_feature_branch(repo.path(), "feat/tx-assign");
    let tb = binding("tab-txa", AgentKind::Claude, 971, Some("conv-txa"), 1, 5);
    let tab = live_tab(ws, old_console, &tb, repo.path(), "feat/tx-assign");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let resolver = Arc::new(SnapshotThenMutateResolver::new(Arc::clone(&owner)));
    let service = TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&resolver) as Arc<dyn LiveTargetResolver>,
    );

    // Positive control: hook runs without mutating authority -> assign succeeds.
    resolver.arm(|| {});
    service
        .assign_task(
            &console_caller(ws, old_console),
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "txa-ok".to_owned(),
                task_id: "t-txa-ok".to_owned(),
                assignment_id: "a-txa-ok".to_owned(),
                worker_tab_id: "tab-txa".to_owned(),
                work_kind: WorkKind::CodeChange,
                summary: "valid control assign".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("unchanged authority must allow assign");

    // Negative: console switches on real owner between initial lookup and commit.
    let mut tb2 = tb;
    tb2.task_generation = 2;
    let owner_mut = Arc::clone(&owner);
    resolver.arm(move || {
        let (done_tx, done_rx) = mpsc::channel::<()>();
        std::thread::scope(|s| {
            s.spawn(move || {
                owner_mut.mutate_tab("tab-txa", |t| {
                    t.workspace_console_tab_id = Some(new_console.to_owned());
                });
                done_tx.send(()).expect("signal owner mutated");
            });
            done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for owner mutation");
        });
    });

    let res = service.assign_task(
        &console_caller(ws, old_console),
        &worker_target(ws, &tb2.tab_id, Some(tb2.clone()), Some(repo.path())),
        AssignRequest {
            idempotency_key: "txa-race".to_owned(),
            task_id: "t-txa-race".to_owned(),
            assignment_id: "a-txa-race".to_owned(),
            worker_tab_id: "tab-txa".to_owned(),
            work_kind: WorkKind::CodeChange,
            summary: "assign committed after authority changed".to_owned(),
            claimed_caller_tab_id: None,
            now_ms: 2_000,
        },
    );
    assert!(
        res.is_err(),
        "assign_task MUST re-verify live authority before commit when console changed mid-tx"
    );
    assert_eq!(
        service.get_task("default", "t-txa-race"),
        Err(ReceiptError::NotFound)
    );
    assert!(!service.store().has_idempotency_key("txa-race"));
}

#[test]
fn submit_rechecks_live_authority_before_commit_after_initial_lookup() {
    use std::sync::mpsc;
    use std::time::Duration;

    let ws = "ws-tx-submit";
    let console_id = "tab-console";
    let repo = TempDir::new("tx-submit-repo");
    fs::set_permissions(repo.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/tx-submit");
    let tb = binding("tab-txs", AgentKind::Agy, 972, Some("conv-txs"), 1, 5);
    let tab = live_tab(ws, console_id, &tb, repo.path(), "feat/tx-submit");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let resolver = Arc::new(SnapshotThenMutateResolver::new(Arc::clone(&owner)));
    let service = TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&resolver) as Arc<dyn LiveTargetResolver>,
    );

    service
        .assign_task(
            &console_caller(ws, console_id),
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "txs-a".to_owned(),
                task_id: "t-txs".to_owned(),
                assignment_id: "a-txs".to_owned(),
                worker_tab_id: "tab-txs".to_owned(),
                work_kind: WorkKind::CodeChange,
                summary: "seed for submit pre-commit check".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign");

    // Advance input_seq on real owner between initial lookup and commit.
    let owner_mut = Arc::clone(&owner);
    resolver.arm(move || {
        let (done_tx, done_rx) = mpsc::channel::<()>();
        std::thread::scope(|s| {
            s.spawn(move || {
                owner_mut.mutate_tab("tab-txs", |t| {
                    t.input_seq = 6;
                });
                done_tx.send(()).expect("signal input_seq mutated");
            });
            done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for input_seq mutation");
        });
    });

    let res = service.submit_report(
        &worker_caller(ws, tb, Some(repo.path())),
        SubmitReportRequest {
            idempotency_key: "txs-s-race".to_owned(),
            task_id: "t-txs".to_owned(),
            assignment_id: "a-txs".to_owned(),
            delivery_id: "d-txs-race".to_owned(),
            report_kind: ReportKind::Delivery,
            checked_revision: code_rev(repo.path(), "feat/tx-submit", &sha),
            pr_hint: None,
            checks: vec![],
            evidence_refs: vec![],
            unverified_parts: vec![],
            summary: "submit committed after input_seq changed".to_owned(),
            claimed_caller_tab_id: None,
            now_ms: 2_000,
        },
    );
    assert!(
        res.is_err(),
        "submit_report MUST re-verify live input_seq before commit when owner changed mid-tx"
    );
    assert_eq!(
        service
            .store()
            .get_delivery("default", "d-txs-race")
            .expect("get delivery"),
        None
    );
    assert!(!service.store().has_idempotency_key("txs-s-race"));
}

#[test]
fn review_rechecks_live_authority_before_commit_after_initial_lookup() {
    use std::sync::mpsc;
    use std::time::Duration;

    let ws = "ws-tx-review";
    let console_id = "tab-console";
    let repo = TempDir::new("tx-review-repo");
    fs::set_permissions(repo.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/tx-review");
    let tb = binding("tab-txr", AgentKind::Codex, 973, Some("conv-txr-old"), 1, 5);
    let replacement = instance(AgentKind::Codex, 979, Some("conv-txr-new"));
    let tab = live_tab(ws, console_id, &tb, repo.path(), "feat/tx-review");
    let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
    let resolver = Arc::new(SnapshotThenMutateResolver::new(Arc::clone(&owner)));
    let service = TaskReceiptService::new_with_live_resolver(
        LockQueuedFakeStore::new(),
        Arc::clone(&resolver) as Arc<dyn LiveTargetResolver>,
    );

    service
        .assign_task(
            &console_caller(ws, console_id),
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "txr-a".to_owned(),
                task_id: "t-txr".to_owned(),
                assignment_id: "a-txr".to_owned(),
                worker_tab_id: "tab-txr".to_owned(),
                work_kind: WorkKind::CodeChange,
                summary: "seed for review pre-commit check".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign");
    let rev = code_rev(repo.path(), "feat/tx-review", &sha);
    let rev_key = rev.key();
    service
        .submit_report(
            &worker_caller(ws, tb, Some(repo.path())),
            SubmitReportRequest {
                idempotency_key: "txr-s".to_owned(),
                task_id: "t-txr".to_owned(),
                assignment_id: "a-txr".to_owned(),
                delivery_id: "d-txr".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: rev,
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "submitted".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2_000,
            },
        )
        .expect("submit");

    // Replace live instance on real owner between initial lookup and commit.
    let owner_mut = Arc::clone(&owner);
    resolver.arm(move || {
        let (done_tx, done_rx) = mpsc::channel::<()>();
        std::thread::scope(|s| {
            s.spawn(move || {
                owner_mut.mutate_tab("tab-txr", |t| {
                    t.live_instance = Some(replacement);
                });
                done_tx.send(()).expect("signal instance replaced");
            });
            done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wait for instance replacement");
        });
    });

    let res = service.review_delivery(
        &console_caller(ws, console_id),
        ReviewRequest {
            idempotency_key: "txr-r-race".to_owned(),
            decision_id: "dec-txr-race".to_owned(),
            task_id: "t-txr".to_owned(),
            assignment_id: "a-txr".to_owned(),
            delivery_id: "d-txr".to_owned(),
            reviewed_revision_key: rev_key,
            verdict: ReviewVerdict::Accept,
            reason_code: "ok".to_owned(),
            note: "review committed after instance replaced".to_owned(),
            current_workspace_console_tab_id: Some(console_id.to_owned()),
            claimed_caller_tab_id: None,
            now_ms: 3_000,
        },
    );
    assert!(
        res.is_err(),
        "review_delivery MUST re-verify live instance before commit when owner changed mid-tx"
    );
    assert_eq!(
        service
            .store()
            .get_decision("default", "dec-txr-race")
            .expect("get decision"),
        None
    );
    assert!(!service.store().has_idempotency_key("txr-r-race"));
}

#[test]
fn assign_submit_review_reject_mid_tx_input_seq_or_generation_drift_and_preserve_stable() {
    use std::sync::mpsc;
    use std::time::Duration;

    fn arm_tab_mutation(
        resolver: &SnapshotThenMutateResolver,
        owner: &Arc<FakeTerminalOwner>,
        tab_id: &'static str,
        mutate: impl FnOnce(&mut LiveTabSnapshot) + Send + 'static,
    ) {
        let owner_mut = Arc::clone(owner);
        resolver.arm(move || {
            let (done_tx, done_rx) = mpsc::channel::<()>();
            std::thread::scope(|s| {
                s.spawn(move || {
                    owner_mut.mutate_tab(tab_id, mutate);
                    done_tx.send(()).expect("signal mutated");
                });
                done_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("wait for mutation");
            });
        });
    }

    let ws = "ws-drift";
    let console_id = "tab-console";
    let repo = TempDir::new("drift-repo");
    fs::set_permissions(repo.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let (_, sha) = init_repo_with_feature_branch(repo.path(), "feat/drift");
    let rev = code_rev(repo.path(), "feat/drift", &sha);
    let rev_key = rev.key();
    let console = console_caller(ws, console_id);
    let mut failures = Vec::new();

    // 1. assign: mid-tx input_seq drift 5 -> 6.
    {
        let tb = binding("tab-dr-a", AgentKind::Claude, 981, Some("conv-dr-a"), 1, 5);
        let tab = live_tab(ws, console_id, &tb, repo.path(), "feat/drift");
        let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
        let resolver = Arc::new(SnapshotThenMutateResolver::new(Arc::clone(&owner)));
        let svc = TaskReceiptService::new_with_live_resolver(
            MemoryStore::new(),
            Arc::clone(&resolver) as Arc<dyn LiveTargetResolver>,
        );
        arm_tab_mutation(&resolver, &owner, "tab-dr-a", |t| t.input_seq = 6);
        let res = svc.assign_task(
            &console,
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "dr-a".to_owned(),
                task_id: "t-dr-a".to_owned(),
                assignment_id: "a-dr-a".to_owned(),
                worker_tab_id: "tab-dr-a".to_owned(),
                work_kind: WorkKind::CodeChange,
                summary: "assign mid-tx input_seq drift".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        );
        if res.is_ok() || svc.get_task("default", "t-dr-a").is_ok() {
            failures.push("assign MUST reject mid-tx input_seq drift 5->6".to_owned());
        }
    }

    // 2. submit: mid-tx active_task_generation drift 1 -> 2.
    {
        let tb = binding("tab-dr-s", AgentKind::Agy, 982, Some("conv-dr-s"), 1, 5);
        let tab = live_tab(ws, console_id, &tb, repo.path(), "feat/drift");
        let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
        let resolver = Arc::new(SnapshotThenMutateResolver::new(Arc::clone(&owner)));
        let svc = TaskReceiptService::new_with_live_resolver(
            MemoryStore::new(),
            Arc::clone(&resolver) as Arc<dyn LiveTargetResolver>,
        );
        svc.assign_task(
            &console,
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: "dr-sa".to_owned(),
                task_id: "t-dr-s".to_owned(),
                assignment_id: "a-dr-s".to_owned(),
                worker_tab_id: "tab-dr-s".to_owned(),
                work_kind: WorkKind::CodeChange,
                summary: "seed submit drift".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign");
        arm_tab_mutation(&resolver, &owner, "tab-dr-s", |t| {
            t.active_task_generation = 2;
        });
        let res = svc.submit_report(
            &worker_caller(ws, tb, Some(repo.path())),
            SubmitReportRequest {
                idempotency_key: "dr-s".to_owned(),
                task_id: "t-dr-s".to_owned(),
                assignment_id: "a-dr-s".to_owned(),
                delivery_id: "d-dr-s".to_owned(),
                report_kind: ReportKind::Delivery,
                checked_revision: rev.clone(),
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "submit mid-tx gen drift".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2_000,
            },
        );
        if res.is_ok()
            || svc
                .store()
                .get_delivery("default", "d-dr-s")
                .expect("get delivery")
                .is_some()
        {
            failures.push("submit MUST reject mid-tx active_task_generation drift 1->2".to_owned());
        }
    }

    // 3. review & review same-key retry: mid-tx input_seq drift or active_task_generation drift.
    for (label, mutate_kind) in [
        ("review-input-seq-drift", "input_seq"),
        ("review-generation-drift", "generation"),
    ] {
        let tab_id: &'static str = match mutate_kind {
            "input_seq" => "tab-dr-r-seq",
            _ => "tab-dr-r-gen",
        };
        let tb = binding(tab_id, AgentKind::Codex, 983, Some("conv-dr-r"), 1, 5);
        let tab = live_tab(ws, console_id, &tb, repo.path(), "feat/drift");
        let owner = Arc::new(FakeTerminalOwner::new(vec![tab], Vec::new()));
        let resolver = Arc::new(SnapshotThenMutateResolver::new(Arc::clone(&owner)));
        let svc = TaskReceiptService::new_with_live_resolver(
            MemoryStore::new(),
            Arc::clone(&resolver) as Arc<dyn LiveTargetResolver>,
        );
        svc.assign_task(
            &console,
            &worker_target(ws, &tb.tab_id, Some(tb.clone()), Some(repo.path())),
            AssignRequest {
                idempotency_key: format!("dr-ra-{mutate_kind}"),
                task_id: format!("t-dr-r-{mutate_kind}"),
                assignment_id: format!("a-dr-r-{mutate_kind}"),
                worker_tab_id: tab_id.to_owned(),
                work_kind: WorkKind::CodeChange,
                summary: "seed review drift".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 1_000,
            },
        )
        .expect("assign");
        svc.submit_report(
            &worker_caller(ws, tb, Some(repo.path())),
            SubmitReportRequest {
                idempotency_key: format!("dr-rs-{mutate_kind}"),
                task_id: format!("t-dr-r-{mutate_kind}"),
                assignment_id: format!("a-dr-r-{mutate_kind}"),
                delivery_id: format!("d-dr-r-{mutate_kind}"),
                report_kind: ReportKind::Delivery,
                checked_revision: rev.clone(),
                pr_hint: None,
                checks: vec![],
                evidence_refs: vec![],
                unverified_parts: vec![],
                summary: "submitted".to_owned(),
                claimed_caller_tab_id: None,
                now_ms: 2_000,
            },
        )
        .expect("submit");
        let r_req = ReviewRequest {
            idempotency_key: format!("dr-r-{mutate_kind}"),
            decision_id: format!("dec-dr-r-{mutate_kind}"),
            task_id: format!("t-dr-r-{mutate_kind}"),
            assignment_id: format!("a-dr-r-{mutate_kind}"),
            delivery_id: format!("d-dr-r-{mutate_kind}"),
            reviewed_revision_key: rev_key.clone(),
            verdict: ReviewVerdict::Accept,
            reason_code: "ok".to_owned(),
            note: "review drift".to_owned(),
            current_workspace_console_tab_id: Some(console_id.to_owned()),
            claimed_caller_tab_id: None,
            now_ms: 3_000,
        };
        arm_tab_mutation(&resolver, &owner, tab_id, move |t| match mutate_kind {
            "input_seq" => t.input_seq = 6,
            _ => t.active_task_generation = 2,
        });
        let res = svc.review_delivery(&console, r_req.clone());
        if res.is_ok()
            || svc
                .store()
                .get_decision("default", &r_req.decision_id)
                .expect("get decision")
                .is_some()
        {
            failures.push(format!("{label}: review MUST reject mid-tx drift"));
        }

        // Reset owner to original state, perform stable review (positive control), then drift on retry.
        owner.mutate_tab(tab_id, |t| {
            t.input_seq = 5;
            t.active_task_generation = 1;
        });
        if svc
            .store()
            .get_decision("default", &r_req.decision_id)
            .expect("get decision")
            .is_none()
        {
            svc.review_delivery(&console, r_req.clone())
                .expect("stable review control must succeed");
        }
        arm_tab_mutation(&resolver, &owner, tab_id, move |t| match mutate_kind {
            "input_seq" => t.input_seq = 6,
            _ => t.active_task_generation = 2,
        });
        if svc.review_delivery(&console, r_req).is_ok() {
            failures.push(format!(
                "{label}: same-key review retry MUST reject mid-tx drift"
            ));
        }
    }

    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn with_write_tx_checked_holds_owner_guard_through_commit_and_skips_recheck_on_err() {
    use std::sync::atomic::AtomicBool;

    struct NonCloneResult(u64);

    struct CommitHookStore {
        inner: MemoryStore,
        on_before_commit: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl CommitHookStore {
        fn new() -> Self {
            Self {
                inner: MemoryStore::new(),
                on_before_commit: Mutex::new(None),
            }
        }

        fn set_on_before_commit(&self, hook: impl FnOnce() + Send + 'static) {
            *self.on_before_commit.lock().expect("hook lock") = Some(Box::new(hook));
        }
    }

    impl ReceiptStore for CommitHookStore {
        fn health_check(&self) -> Result<(), ReceiptError> {
            self.inner.health_check()
        }
        fn validate_consistency(&self) -> Result<(), ReceiptError> {
            self.inner.validate_consistency()
        }
        fn read_consistent_snapshot(&self) -> Result<StoreSnapshot, ReceiptError> {
            self.inner.read_consistent_snapshot()
        }
        fn with_serialized_read<T, F>(&self, f: F) -> Result<T, ReceiptError>
        where
            F: FnOnce(&StoreSnapshot) -> Result<T, ReceiptError>,
        {
            self.inner.with_serialized_read(f)
        }
        fn with_write_tx<T, F>(&self, f: F) -> Result<T, ReceiptError>
        where
            F: FnOnce(&mut StoreSnapshot) -> Result<T, ReceiptError>,
        {
            let hook = self.on_before_commit.lock().expect("hook lock").take();
            self.inner.with_write_tx(|snap| {
                let value = f(snap)?;
                // Invoked strictly AFTER stage + recheck have returned, right BEFORE commit.
                if let Some(cb) = hook {
                    cb();
                }
                Ok(value)
            })
        }
        fn get_task(
            &self,
            profile_id: &str,
            task_id: &str,
        ) -> Result<Option<TaskRecord>, ReceiptError> {
            self.inner.get_task(profile_id, task_id)
        }
        fn get_delivery(
            &self,
            profile_id: &str,
            delivery_id: &str,
        ) -> Result<Option<DeliveryRecord>, ReceiptError> {
            self.inner.get_delivery(profile_id, delivery_id)
        }
        fn get_decision(
            &self,
            profile_id: &str,
            decision_id: &str,
        ) -> Result<Option<DecisionRecord>, ReceiptError> {
            self.inner.get_decision(profile_id, decision_id)
        }
        fn latest_task_for_tab(
            &self,
            profile_id: &str,
            tab_id: &str,
        ) -> Result<Option<TaskRecord>, ReceiptError> {
            self.inner.latest_task_for_tab(profile_id, tab_id)
        }
        fn tasks_for_tab(
            &self,
            profile_id: &str,
            tab_id: &str,
        ) -> Result<Vec<TaskRecord>, ReceiptError> {
            self.inner.tasks_for_tab(profile_id, tab_id)
        }
        fn list_tasks_for_workspace(
            &self,
            profile_id: &str,
            workspace_key: &str,
        ) -> Result<Vec<TaskRecord>, ReceiptError> {
            self.inner
                .list_tasks_for_workspace(profile_id, workspace_key)
        }
    }

    let store = CommitHookStore::new();
    let owner_mutex = Arc::new(Mutex::new(0u64));
    let held_during_commit = Arc::new(AtomicBool::new(false));
    let owner_check = Arc::clone(&owner_mutex);
    let held_flag = Arc::clone(&held_during_commit);
    store.set_on_before_commit(move || {
        // Real non-blocking check: guard MUST still be held right before commit finishes.
        held_flag.store(
            matches!(
                owner_check.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ),
            Ordering::SeqCst,
        );
    });

    let stage_calls = AtomicUsize::new(0);
    let result: NonCloneResult = store
        .with_write_tx_checked(
            |_snap| {
                stage_calls.fetch_add(1, Ordering::SeqCst);
                Ok((NonCloneResult(42), 7u64))
            },
            |ev| {
                assert_eq!(ev, 7u64);
                Ok(owner_mutex.lock().expect("owner lock"))
            },
        )
        .expect("checked tx succeeds");

    assert_eq!(result.0, 42);
    assert_eq!(stage_calls.load(Ordering::SeqCst), 1);
    assert!(
        held_during_commit.load(Ordering::SeqCst),
        "owner guard MUST remain held across commit inside with_write_tx_checked"
    );
    assert!(
        owner_mutex.try_lock().is_ok(),
        "owner guard MUST be released after with_write_tx_checked returns"
    );

    // Domain Err path: recheck MUST NOT be called, and store stays untouched.
    let err_stage_calls = AtomicUsize::new(0);
    let recheck_called = AtomicBool::new(false);
    let err_res: Result<NonCloneResult, ReceiptError> = store.with_write_tx_checked(
        |_snap| {
            err_stage_calls.fetch_add(1, Ordering::SeqCst);
            Err(ReceiptError::InvalidStateTransition)
        },
        |()| {
            recheck_called.store(true, Ordering::SeqCst);
            Ok(owner_mutex.lock().expect("owner lock"))
        },
    );
    assert_eq!(err_res.err(), Some(ReceiptError::InvalidStateTransition));
    assert_eq!(err_stage_calls.load(Ordering::SeqCst), 1);
    assert!(
        !recheck_called.load(Ordering::SeqCst),
        "recheck MUST NOT run when stage returns domain Err"
    );
    assert!(store
        .read_consistent_snapshot()
        .expect("snapshot")
        .tasks
        .is_empty());
}
