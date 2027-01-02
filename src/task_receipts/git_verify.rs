//! Isolated Git worktree, non-code artifact SHA-256, and PR/MR verification (#503).

use super::model::{validate_hex_digest, PrHint, PrProvider, RetentionReason};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_API_PAGE_SIZE: usize = 100;
pub const MAX_API_PAGES: usize = 20;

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

/// Executes `gh` or `glab` directly with argv (never a shell), full pagination,
/// exact repo/branch/non-fork verification, and a real wall-clock timeout.
#[derive(Clone, Debug)]
pub struct CliPrVerifier {
    pub gh_path: PathBuf,
    pub glab_path: PathBuf,
    pub search_path: Vec<PathBuf>,
    pub page_size: usize,
    pub max_pages: usize,
    pub timeout: Duration,
}

struct CmdOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

enum CmdError {
    NotFound,
    Timeout,
    SpawnFailed,
}

fn run_command_with_timeout(mut cmd: Command, timeout: Duration) -> Result<CmdOutput, CmdError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) if err.kind() == ErrorKind::NotFound => return Err(CmdError::NotFound),
        Err(_) => return Err(CmdError::SpawnFailed),
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = stdout_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = stderr_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    // Detach reader threads so a grandchild holding pipes open cannot defeat timeout.
                    drop(out_reader);
                    drop(err_reader);
                    return Err(CmdError::Timeout);
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CmdError::SpawnFailed);
            }
        }
    };

    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    Ok(CmdOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedRemote {
    provider: PrProvider,
    repo_path: String,
}

fn parse_remote_url(raw: &str) -> Option<ParsedRemote> {
    let trimmed = raw.trim();
    let (host, path) = if let Some(rest) = trimmed.strip_prefix("https://") {
        let after_auth = rest.rsplit_once('@').map(|(_, h)| h).unwrap_or(rest);
        after_auth.split_once('/')?
    } else if let Some(rest) = trimmed.strip_prefix("ssh://") {
        let after_auth = rest.rsplit_once('@').map(|(_, h)| h).unwrap_or(rest);
        after_auth.split_once('/')?
    } else {
        let rest = trimmed.strip_prefix("git@")?;
        rest.split_once(':')?
    };

    let host = host.split(':').next()?.to_ascii_lowercase();
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    if path.is_empty() || !path.contains('/') {
        return None;
    }

    let provider = if host == "github.com" {
        PrProvider::GitHub
    } else {
        PrProvider::GitLab
    };
    Some(ParsedRemote {
        provider,
        repo_path: path.to_owned(),
    })
}

fn resolve_remote(
    repo_root: &Path,
    branch: &str,
    hint: Option<&PrHint>,
) -> Result<ParsedRemote, PrFailure> {
    let branch_remote_key = format!("branch.{branch}.remote");
    let remote_name = run_git(repo_root, &["config", "--get", &branch_remote_key])
        .ok()
        .filter(|o| o.success)
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "origin".to_owned());

    let url_key = format!("remote.{remote_name}.url");
    let out =
        run_git(repo_root, &["config", "--get", &url_key]).map_err(|_| PrFailure::InvalidRemote)?;
    if !out.success {
        return Err(PrFailure::InvalidRemote);
    }
    let url = String::from_utf8_lossy(&out.stdout);
    let parsed = parse_remote_url(&url).ok_or(PrFailure::InvalidRemote)?;
    if let Some(h) = hint {
        if h.provider != parsed.provider {
            return Err(PrFailure::InvalidRemote);
        }
    }
    Ok(parsed)
}

impl CliPrVerifier {
    fn invoke_cli_json(
        &self,
        bin: &Path,
        repo_root: &Path,
        args: &[String],
        deadline: Instant,
    ) -> Result<Value, PrFailure> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(PrFailure::Timeout);
        }

        let mut cmd = Command::new(bin);
        cmd.current_dir(repo_root)
            .args(args)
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

        let output = match run_command_with_timeout(cmd, remaining) {
            Ok(out) => out,
            Err(CmdError::NotFound) => return Err(PrFailure::ToolMissing),
            Err(CmdError::Timeout) => return Err(PrFailure::Timeout),
            Err(CmdError::SpawnFailed) => return Err(PrFailure::Offline),
        };

        if !output.success {
            let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
            return Err(
                if stderr.contains("auth")
                    || stderr.contains("login")
                    || stderr.contains("unauthenticated")
                {
                    PrFailure::SignedOut
                } else if stderr.contains("timeout") || stderr.contains("timed out") {
                    PrFailure::Timeout
                } else {
                    PrFailure::Offline
                },
            );
        }

        serde_json::from_slice(&output.stdout).map_err(|_| PrFailure::InvalidOutput)
    }

    fn resolve_gitlab_project_id(
        &self,
        repo_root: &Path,
        expected_repo_path: &str,
        deadline: Instant,
    ) -> Result<u64, PrFailure> {
        let args = vec![
            "api".to_owned(),
            format!("projects/{}", percent_encode(expected_repo_path)),
        ];
        let meta = self.invoke_cli_json(&self.glab_path, repo_root, &args, deadline)?;
        let Some(obj) = meta.as_object() else {
            return Err(PrFailure::InvalidOutput);
        };
        let path_with_ns = obj
            .get("path_with_namespace")
            .and_then(Value::as_str)
            .ok_or(PrFailure::InvalidOutput)?;
        if !path_with_ns.eq_ignore_ascii_case(expected_repo_path) {
            return Err(PrFailure::InvalidRemote);
        }
        let id = obj
            .get("id")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0)
            .ok_or(PrFailure::InvalidOutput)?;
        Ok(id)
    }
}

impl PrVerifier for CliPrVerifier {
    fn check_branch(
        &self,
        repo_root: &Path,
        branch: &str,
        hint: Option<&PrHint>,
    ) -> PrLookupOutcome {
        if self.page_size == 0 || self.max_pages == 0 {
            return PrLookupOutcome::Failed(PrFailure::PaginationLimitExceeded);
        }
        let remote = match resolve_remote(repo_root, branch, hint) {
            Ok(r) => r,
            Err(err) => return PrLookupOutcome::Failed(err),
        };
        let page_size = self.page_size.min(MAX_API_PAGE_SIZE);
        let max_pages = self.max_pages.min(MAX_API_PAGES);
        let max_total_entries = page_size.saturating_mul(max_pages);
        let timeout = if self.timeout.is_zero() {
            DEFAULT_GIT_TIMEOUT
        } else {
            self.timeout
        };
        let deadline = Instant::now() + timeout;

        let gitlab_project_id = match remote.provider {
            PrProvider::GitHub => None,
            PrProvider::GitLab => {
                match self.resolve_gitlab_project_id(repo_root, &remote.repo_path, deadline) {
                    Ok(id) => Some(id),
                    Err(err) => return PrLookupOutcome::Failed(err),
                }
            }
        };

        let mut all_entries: Vec<Value> = Vec::new();
        for page in 1..=max_pages {
            let (bin, args): (&Path, Vec<String>) = match remote.provider {
                PrProvider::GitHub => (
                    &self.gh_path,
                    vec![
                        "api".to_owned(),
                        format!(
                            "repos/{}/pulls?state=all&per_page={page_size}&page={page}",
                            remote.repo_path
                        ),
                    ],
                ),
                PrProvider::GitLab => {
                    let project_id = gitlab_project_id.expect("resolved gitlab project id");
                    (
                        &self.glab_path,
                        vec![
                            "api".to_owned(),
                            format!(
                                "projects/{project_id}/merge_requests?state=all&source_branch={}&per_page={page_size}&page={page}",
                                percent_encode(branch)
                            ),
                        ],
                    )
                }
            };

            let parsed = match self.invoke_cli_json(bin, repo_root, &args, deadline) {
                Ok(v) => v,
                Err(err) => return PrLookupOutcome::Failed(err),
            };
            let Some(page_entries) = parsed.as_array() else {
                return PrLookupOutcome::Failed(PrFailure::InvalidOutput);
            };
            let count = page_entries.len();
            if all_entries.len().saturating_add(count) > max_total_entries {
                return PrLookupOutcome::Failed(PrFailure::PaginationLimitExceeded);
            }
            all_entries.extend(page_entries.iter().cloned());
            if count < page_size {
                return match remote.provider {
                    PrProvider::GitHub => {
                        parse_github_entries(&all_entries, &remote.repo_path, branch)
                    }
                    PrProvider::GitLab => {
                        let project_id = gitlab_project_id.expect("resolved gitlab project id");
                        parse_gitlab_entries(&all_entries, project_id, branch)
                    }
                };
            }
        }

        // Reached `max_pages` while last page was still full -> fail-closed.
        PrLookupOutcome::Failed(PrFailure::PaginationLimitExceeded)
    }
}

fn parse_github_entries(entries: &[Value], expected_repo: &str, branch: &str) -> PrLookupOutcome {
    let mut matching = Vec::new();
    for entry in entries {
        let base_repo = entry
            .get("base")
            .and_then(|b| b.get("repo"))
            .and_then(|r| r.get("full_name"))
            .and_then(Value::as_str);
        let head_repo = entry
            .get("head")
            .and_then(|h| h.get("repo"))
            .and_then(|r| r.get("full_name"))
            .and_then(Value::as_str);
        let head_ref = entry
            .get("head")
            .and_then(|h| h.get("ref"))
            .and_then(Value::as_str);

        // Require exact repo match, exact branch match, and same-repo non-fork source.
        if base_repo.is_some_and(|r| r.eq_ignore_ascii_case(expected_repo))
            && head_repo.is_some_and(|r| r.eq_ignore_ascii_case(expected_repo))
            && head_ref == Some(branch)
        {
            matching.push(entry);
        }
    }

    if matching.is_empty() {
        return PrLookupOutcome::NotFound;
    }

    for entry in &matching {
        let state = entry
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let draft = entry.get("draft").and_then(Value::as_bool).unwrap_or(false);
        let num = entry.get("number").and_then(Value::as_u64).unwrap_or(0);
        if state == "open" || draft {
            return PrLookupOutcome::OpenOrDraft { pr_number: num };
        }
    }

    for entry in &matching {
        let state = entry
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let merged_at = entry.get("merged_at").and_then(Value::as_str);
        if state == "merged" || merged_at.is_some_and(|s| !s.is_empty()) {
            let num = entry.get("number").and_then(Value::as_u64).unwrap_or(0);
            let head_oid = entry
                .get("head")
                .and_then(|h| h.get("sha"))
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

fn parse_gitlab_entries(
    entries: &[Value],
    expected_project_id: u64,
    branch: &str,
) -> PrLookupOutcome {
    let mut matching = Vec::new();
    for entry in entries {
        let source_branch = entry.get("source_branch").and_then(Value::as_str);
        let src_id = entry.get("source_project_id").and_then(Value::as_u64);
        let dst_id = entry.get("target_project_id").and_then(Value::as_u64);
        // Require exact branch match and non-fork same-project source matching actual project ID.
        if source_branch == Some(branch)
            && src_id == Some(expected_project_id)
            && dst_id == Some(expected_project_id)
        {
            matching.push(entry);
        }
    }

    if matching.is_empty() {
        return PrLookupOutcome::NotFound;
    }

    for entry in &matching {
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

    for entry in &matching {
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

fn run_git(repo_root: &Path, args: &[&str]) -> Result<CmdOutput, CmdError> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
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
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0");
    run_command_with_timeout(cmd, DEFAULT_GIT_TIMEOUT)
}

enum DefaultBranchCheck {
    IsDefault,
    NotDefault,
    Unknown,
}

fn check_default_branch(repo_root: &Path, branch: &str) -> DefaultBranchCheck {
    if matches!(branch, "main" | "master") {
        return DefaultBranchCheck::IsDefault;
    }
    let remote_key = format!("branch.{branch}.remote");
    let remote_name = run_git(repo_root, &["config", "--get", &remote_key])
        .ok()
        .filter(|o| o.success)
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "origin".to_owned());
    let head_ref = format!("refs/remotes/{remote_name}/HEAD");
    let prefix = format!("refs/remotes/{remote_name}/");

    let Ok(out) = run_git(repo_root, &["symbolic-ref", "--quiet", &head_ref]) else {
        return DefaultBranchCheck::Unknown;
    };
    if !out.success {
        return DefaultBranchCheck::Unknown;
    }
    let target = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let Some(name) = target.strip_prefix(&prefix) else {
        return DefaultBranchCheck::Unknown;
    };
    if name.is_empty() {
        DefaultBranchCheck::Unknown
    } else if name == branch {
        DefaultBranchCheck::IsDefault
    } else {
        DefaultBranchCheck::NotDefault
    }
}

fn is_clean_worktree(repo_root: &Path) -> Result<bool, ()> {
    let out = run_git(
        repo_root,
        &["status", "--porcelain=v1", "--untracked-files=all", "-z"],
    )
    .map_err(|_| ())?;
    if !out.success {
        return Err(());
    }
    Ok(out.stdout.is_empty())
}

fn commit_contained_in_head_oid(repo_root: &Path, submitted_sha: &str, head_oid: &str) -> bool {
    if submitted_sha.eq_ignore_ascii_case(head_oid) {
        return true;
    }
    let exists = run_git(
        repo_root,
        &["cat-file", "-e", &format!("{head_oid}^{{commit}}")],
    );
    if !matches!(exists, Ok(out) if out.success) {
        return false;
    }
    let ancestor = run_git(
        repo_root,
        &["merge-base", "--is-ancestor", submitted_sha, head_oid],
    );
    matches!(ancestor, Ok(out) if out.success)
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
    if !branch_out.success {
        reasons.push(RetentionReason::DetachedHead);
        return reasons;
    }
    let current_branch = String::from_utf8_lossy(&branch_out.stdout)
        .trim()
        .to_owned();
    match check_default_branch(repo_root, &current_branch) {
        DefaultBranchCheck::IsDefault => reasons.push(RetentionReason::DefaultBranch),
        DefaultBranchCheck::Unknown => reasons.push(RetentionReason::WorktreeCheckFailed),
        DefaultBranchCheck::NotDefault => {}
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
        Ok(out) if out.success => {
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
/// matches `expected_sha256`, and (when inside or near a git worktree) has a clean worktree.
/// Any git check error fails closed (`WorktreeCheckFailed`) and is never treated as clean.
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

    // Check git worktree status fail-closed: only a confirmed "not a git repository" skips status.
    let has_dot_git = fs::symlink_metadata(canon_root.join(".git")).is_ok();
    match run_git(&canon_root, &["rev-parse", "--is-inside-work-tree"]) {
        Ok(inside) if inside.success => {
            if String::from_utf8_lossy(&inside.stdout).trim() == "true" {
                match is_clean_worktree(&canon_root) {
                    Ok(true) => {}
                    Ok(false) => reasons.push(RetentionReason::DirtyWorktree),
                    Err(()) => reasons.push(RetentionReason::WorktreeCheckFailed),
                }
            }
        }
        Ok(inside) => {
            let stderr = String::from_utf8_lossy(&inside.stderr).to_ascii_lowercase();
            let definitely_no_repo = !has_dot_git && stderr.contains("not a git repository");
            if !definitely_no_repo {
                reasons.push(RetentionReason::WorktreeCheckFailed);
            }
        }
        Err(_) => reasons.push(RetentionReason::WorktreeCheckFailed),
    }

    reasons
}
