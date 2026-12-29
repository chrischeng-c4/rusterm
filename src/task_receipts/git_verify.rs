//! Isolated Git worktree, non-code artifact SHA-256, and PR/MR verification (#503).

use super::model::{validate_hex_digest, PrHint, PrProvider, RetentionReason};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrFailure {
    ToolMissing,
    SignedOut,
    Offline,
    Timeout,
    InvalidOutput,
    InvalidRemote,
    PaginationLimitExceeded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrLookupOutcome {
    Merged { pr_number: u64, head_oid: String },
    OpenOrDraft { pr_number: u64 },
    PendingReview { pr_number: u64 },
    NotFound,
    Failed(PrFailure),
}

/// Pluggable PR/MR lookup interface (stubbed in unit/integration tests).
pub trait PrVerifier {
    fn check_branch(
        &self,
        repo_root: &Path,
        branch: &str,
        hint: Option<&PrHint>,
    ) -> PrLookupOutcome;
}

/// Executes `gh` or `glab` directly with argv (never a shell) and safe flags.
#[derive(Clone, Debug)]
pub struct CliPrVerifier {
    pub gh_path: PathBuf,
    pub glab_path: PathBuf,
    pub search_path: Vec<PathBuf>,
    pub page_size: usize,
    pub max_pages: usize,
    pub timeout: std::time::Duration,
}

impl PrVerifier for CliPrVerifier {
    fn check_branch(
        &self,
        repo_root: &Path,
        branch: &str,
        hint: Option<&PrHint>,
    ) -> PrLookupOutcome {
        let provider = hint.map(|h| h.provider).unwrap_or(PrProvider::GitHub);
        let (bin, args): (&Path, Vec<String>) = match provider {
            PrProvider::GitHub => (
                &self.gh_path,
                vec![
                    "pr".to_owned(),
                    "list".to_owned(),
                    "--state=all".to_owned(),
                    format!("--head={branch}"),
                    "--limit=20".to_owned(),
                    "--json=number,state,isDraft,headRefOid,reviewDecision".to_owned(),
                ],
            ),
            PrProvider::GitLab => (
                &self.glab_path,
                vec![
                    "mr".to_owned(),
                    "list".to_owned(),
                    "--all".to_owned(),
                    format!("--source-branch={branch}"),
                    "--output=json".to_owned(),
                ],
            ),
        };

        let mut cmd = Command::new(bin);
        cmd.current_dir(repo_root)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_PAGER", "cat")
            .env("PAGER", "cat")
            .env("NO_COLOR", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0");

        if !self.search_path.is_empty() {
            if let Ok(joined) = std::env::join_paths(&self.search_path) {
                cmd.env("PATH", joined);
            }
        }

        let output = match cmd.output() {
            Ok(out) => out,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return PrLookupOutcome::Failed(PrFailure::ToolMissing);
            }
            Err(_) => return PrLookupOutcome::Failed(PrFailure::Offline),
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
            return if stderr.contains("auth")
                || stderr.contains("login")
                || stderr.contains("unauthenticated")
            {
                PrLookupOutcome::Failed(PrFailure::SignedOut)
            } else if stderr.contains("timeout") || stderr.contains("timed out") {
                PrLookupOutcome::Failed(PrFailure::Timeout)
            } else {
                PrLookupOutcome::Failed(PrFailure::Offline)
            };
        }

        let parsed: Value = match serde_json::from_slice(&output.stdout) {
            Ok(v) => v,
            Err(_) => return PrLookupOutcome::Failed(PrFailure::InvalidOutput),
        };
        let Some(entries) = parsed.as_array() else {
            return PrLookupOutcome::Failed(PrFailure::InvalidOutput);
        };
        if entries.is_empty() {
            return PrLookupOutcome::NotFound;
        }

        match provider {
            PrProvider::GitHub => parse_github_entries(entries),
            PrProvider::GitLab => parse_gitlab_entries(entries),
        }
    }
}

fn parse_github_entries(entries: &[Value]) -> PrLookupOutcome {
    for entry in entries {
        let state = entry
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        let is_draft = entry
            .get("isDraft")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let num = entry.get("number").and_then(Value::as_u64).unwrap_or(0);
        if state == "OPEN" || is_draft {
            return PrLookupOutcome::OpenOrDraft { pr_number: num };
        }
        let review = entry
            .get("reviewDecision")
            .and_then(Value::as_str)
            .unwrap_or("");
        if review == "REVIEW_REQUIRED" || review == "CHANGES_REQUESTED" {
            return PrLookupOutcome::PendingReview { pr_number: num };
        }
    }
    for entry in entries {
        let state = entry
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        if state == "MERGED" {
            let num = entry.get("number").and_then(Value::as_u64).unwrap_or(0);
            let head_oid = entry
                .get("headRefOid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if validate_hex_digest(&head_oid, None).is_err() {
                return PrLookupOutcome::Failed(PrFailure::InvalidOutput);
            }
            return PrLookupOutcome::Merged {
                pr_number: num,
                head_oid,
            };
        }
    }
    PrLookupOutcome::NotFound
}

fn parse_gitlab_entries(entries: &[Value]) -> PrLookupOutcome {
    for entry in entries {
        let state = entry
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let draft = entry.get("draft").and_then(Value::as_bool).unwrap_or(false);
        let num = entry.get("iid").and_then(Value::as_u64).unwrap_or(0);
        if state == "opened" || draft {
            return PrLookupOutcome::OpenOrDraft { pr_number: num };
        }
    }
    for entry in entries {
        let state = entry
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if state == "merged" {
            let num = entry.get("iid").and_then(Value::as_u64).unwrap_or(0);
            let head_oid = entry
                .get("sha")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if validate_hex_digest(&head_oid, None).is_err() {
                return PrLookupOutcome::Failed(PrFailure::InvalidOutput);
            }
            return PrLookupOutcome::Merged {
                pr_number: num,
                head_oid,
            };
        }
    }
    PrLookupOutcome::NotFound
}

fn run_git(repo_root: &Path, args: &[&str]) -> Result<std::process::Output, ()> {
    Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args([
            "--no-pager",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.quotepath=false",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .map_err(|_| ())
}

fn is_default_branch(repo_root: &Path, branch: &str) -> bool {
    if matches!(branch, "main" | "master") {
        return true;
    }
    if let Ok(out) = run_git(
        repo_root,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    ) {
        if out.status.success() {
            let target = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if let Some(name) = target.strip_prefix("refs/remotes/origin/") {
                return name == branch;
            }
        }
    }
    false
}

fn is_clean_worktree(repo_root: &Path) -> Result<bool, ()> {
    let out = run_git(repo_root, &["status", "--porcelain=v1", "-z"])?;
    if !out.status.success() {
        return Err(());
    }
    Ok(out.stdout.is_empty())
}

fn commit_contained_in_head_oid(repo_root: &Path, submitted_sha: &str, head_oid: &str) -> bool {
    if submitted_sha.eq_ignore_ascii_case(head_oid) {
        return true;
    }
    // Check if `head_oid` exists locally so we can verify squash/merge ancestry.
    let exists = run_git(
        repo_root,
        &["cat-file", "-e", &format!("{head_oid}^{{commit}}")],
    );
    if !matches!(exists, Ok(out) if out.status.success()) {
        return false;
    }
    let ancestor = run_git(
        repo_root,
        &["merge-base", "--is-ancestor", submitted_sha, head_oid],
    );
    matches!(ancestor, Ok(out) if out.status.success())
}

/// Independently verifies code change eligibility via local git and `pr_verifier`.
pub fn verify_code_delivery(
    repo_root: &Path,
    expected_branch: &str,
    submitted_sha: &str,
    pr_hint: Option<&PrHint>,
    pr_verifier: &dyn PrVerifier,
) -> Vec<RetentionReason> {
    let mut reasons = Vec::new();
    if validate_hex_digest(submitted_sha, None).is_err() {
        reasons.push(RetentionReason::UnknownIdentity);
        return reasons;
    }

    let branch_out = match run_git(repo_root, &["symbolic-ref", "--quiet", "--short", "HEAD"]) {
        Ok(out) => out,
        Err(_) => {
            reasons.push(RetentionReason::WorktreeCheckFailed);
            return reasons;
        }
    };
    if !branch_out.status.success() {
        reasons.push(RetentionReason::DetachedHead);
        return reasons;
    }
    let current_branch = String::from_utf8_lossy(&branch_out.stdout)
        .trim()
        .to_owned();
    if is_default_branch(repo_root, &current_branch) {
        reasons.push(RetentionReason::DefaultBranch);
    }
    if current_branch != expected_branch {
        reasons.push(RetentionReason::StaleInstance);
    }

    match is_clean_worktree(repo_root) {
        Ok(true) => {}
        Ok(false) => reasons.push(RetentionReason::DirtyWorktree),
        Err(()) => reasons.push(RetentionReason::WorktreeCheckFailed),
    }

    match run_git(repo_root, &["rev-parse", "HEAD"]) {
        Ok(out) if out.status.success() => {
            let head_sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !head_sha.eq_ignore_ascii_case(submitted_sha) {
                reasons.push(RetentionReason::NewCommitAfterReview);
            }
        }
        _ => reasons.push(RetentionReason::WorktreeCheckFailed),
    }

    match pr_verifier.check_branch(repo_root, &current_branch, pr_hint) {
        PrLookupOutcome::Merged { head_oid, .. } => {
            if !commit_contained_in_head_oid(repo_root, submitted_sha, &head_oid) {
                reasons.push(RetentionReason::RevisionNotInMergedPr);
            }
        }
        PrLookupOutcome::OpenOrDraft { .. }
        | PrLookupOutcome::PendingReview { .. }
        | PrLookupOutcome::NotFound => {
            reasons.push(RetentionReason::PrNotMerged);
        }
        PrLookupOutcome::Failed(_) => {
            reasons.push(RetentionReason::PrLookupFailed);
        }
    }

    reasons
}

fn sha256_file_hex(path: &Path) -> Result<String, ()> {
    let bytes = fs::read(path).map_err(|_| ())?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    Ok(out)
}

/// Independently verifies a saved non-code artifact exists inside `workspace_root`,
/// matches `expected_sha256`, and (when inside a git worktree) has a clean worktree.
pub fn verify_non_code_artifact(
    workspace_root: &Path,
    relative_path: &Path,
    expected_sha256: &str,
) -> Vec<RetentionReason> {
    let mut reasons = Vec::new();
    if validate_hex_digest(expected_sha256, Some(64)).is_err() {
        reasons.push(RetentionReason::ArtifactMissingOrUnverifiable);
        return reasons;
    }

    // Reject absolute paths and `..` traversal before touching disk.
    if relative_path.is_absolute()
        || relative_path
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        reasons.push(RetentionReason::ArtifactMissingOrUnverifiable);
        return reasons;
    }

    let Ok(canon_root) = fs::canonicalize(workspace_root) else {
        reasons.push(RetentionReason::ArtifactMissingOrUnverifiable);
        return reasons;
    };
    let candidate = canon_root.join(relative_path);
    let Ok(canon_file) = fs::canonicalize(&candidate) else {
        reasons.push(RetentionReason::ArtifactMissingOrUnverifiable);
        return reasons;
    };
    if !canon_file.starts_with(&canon_root) {
        reasons.push(RetentionReason::ArtifactMissingOrUnverifiable);
        return reasons;
    }
    let Ok(meta) = fs::metadata(&canon_file) else {
        reasons.push(RetentionReason::ArtifactMissingOrUnverifiable);
        return reasons;
    };
    if !meta.is_file() {
        reasons.push(RetentionReason::ArtifactMissingOrUnverifiable);
        return reasons;
    }

    match sha256_file_hex(&canon_file) {
        Ok(actual) if actual.eq_ignore_ascii_case(expected_sha256) => {}
        Ok(_) => reasons.push(RetentionReason::ArtifactHashMismatch),
        Err(()) => reasons.push(RetentionReason::ArtifactMissingOrUnverifiable),
    }

    // If inside a git worktree, also require clean status.
    if let Ok(inside) = run_git(&canon_root, &["rev-parse", "--is-inside-work-tree"]) {
        if inside.status.success() && String::from_utf8_lossy(&inside.stdout).trim() == "true" {
            match is_clean_worktree(&canon_root) {
                Ok(true) => {}
                Ok(false) => reasons.push(RetentionReason::DirtyWorktree),
                Err(()) => reasons.push(RetentionReason::WorktreeCheckFailed),
            }
        }
    }

    reasons
}
