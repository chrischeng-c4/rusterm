//! Isolated Git worktree, non-code artifact SHA-256, and PR/MR verification (#503).

use super::model::{validate_hex_digest, PrHint, PrProvider, RetentionReason};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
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
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

enum CmdError {
    NotFound,
    Timeout,
    SpawnFailed,
}

fn set_nonblocking(fd: libc::c_int) -> Result<(), CmdError> {
    // SAFETY: `fd` is a live pipe fd owned by `ChildStdout`/`ChildStderr`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(CmdError::SpawnFailed);
    }
    // SAFETY: preserves existing descriptor flags and only sets `O_NONBLOCK`.
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(CmdError::SpawnFailed);
    }
    Ok(())
}

enum DrainResult {
    Progress,
    Timeout,
    Error,
}

fn drain_nonblocking<R: Read>(
    pipe: &mut Option<R>,
    out: &mut Vec<u8>,
    deadline: Instant,
) -> DrainResult {
    let Some(reader) = pipe.as_mut() else {
        return DrainResult::Progress;
    };
    let mut buf = [0u8; 4096];
    // Bound reads per turn so continuous output cannot starve the other pipe or deadline.
    for _ in 0..8 {
        if Instant::now() >= deadline {
            return DrainResult::Timeout;
        }
        match reader.read(&mut buf) {
            Ok(0) => {
                *pipe = None;
                return DrainResult::Progress;
            }
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(err) if err.kind() == ErrorKind::WouldBlock => return DrainResult::Progress,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return DrainResult::Error,
        }
    }
    DrainResult::Progress
}

fn run_command_with_timeout(mut cmd: Command, timeout: Duration) -> Result<CmdOutput, CmdError> {
    let deadline = Instant::now() + timeout;
    if Instant::now() >= deadline {
        return Err(CmdError::Timeout);
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) if err.kind() == ErrorKind::NotFound => return Err(CmdError::NotFound),
        Err(_) => return Err(CmdError::SpawnFailed),
    };

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    if let Some(ref p) = stdout_pipe {
        if set_nonblocking(p.as_raw_fd()).is_err() {
            drop(stdout_pipe);
            drop(stderr_pipe);
            let _ = child.kill();
            let _ = child.wait();
            return Err(CmdError::SpawnFailed);
        }
    }
    if let Some(ref p) = stderr_pipe {
        if set_nonblocking(p.as_raw_fd()).is_err() {
            drop(stdout_pipe);
            drop(stderr_pipe);
            let _ = child.kill();
            let _ = child.wait();
            return Err(CmdError::SpawnFailed);
        }
    }

    if Instant::now() >= deadline {
        drop(stdout_pipe);
        drop(stderr_pipe);
        let _ = child.kill();
        let _ = child.wait();
        return Err(CmdError::Timeout);
    }

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_status: Option<ExitStatus> = None;

    loop {
        if Instant::now() >= deadline {
            drop(stdout_pipe);
            drop(stderr_pipe);
            if exit_status.is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
            return Err(CmdError::Timeout);
        }

        match drain_nonblocking(&mut stdout_pipe, &mut stdout, deadline) {
            DrainResult::Progress => {}
            DrainResult::Timeout => {
                drop(stdout_pipe);
                drop(stderr_pipe);
                if exit_status.is_none() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                return Err(CmdError::Timeout);
            }
            DrainResult::Error => {
                drop(stdout_pipe);
                drop(stderr_pipe);
                if exit_status.is_none() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                return Err(CmdError::SpawnFailed);
            }
        }

        match drain_nonblocking(&mut stderr_pipe, &mut stderr, deadline) {
            DrainResult::Progress => {}
            DrainResult::Timeout => {
                drop(stdout_pipe);
                drop(stderr_pipe);
                if exit_status.is_none() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                return Err(CmdError::Timeout);
            }
            DrainResult::Error => {
                drop(stdout_pipe);
                drop(stderr_pipe);
                if exit_status.is_none() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                return Err(CmdError::SpawnFailed);
            }
        }

        if exit_status.is_none() {
            match child.try_wait() {
                Ok(Some(st)) => exit_status = Some(st),
                Ok(None) => {}
                Err(_) => {
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(CmdError::SpawnFailed);
                }
            }
        }

        if let Some(st) = exit_status {
            if stdout_pipe.is_none() && stderr_pipe.is_none() {
                if Instant::now() >= deadline {
                    return Err(CmdError::Timeout);
                }
                return Ok(CmdOutput {
                    success: st.success(),
                    code: st.code(),
                    stdout,
                    stderr,
                });
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            // Synchronously close both pipe read ends so any grandchild writer sees EPIPE.
            drop(stdout_pipe);
            drop(stderr_pipe);
            if exit_status.is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
            return Err(CmdError::Timeout);
        }

        let wait_ms = remaining.as_millis().clamp(1, 10) as libc::c_int;
        let mut fds = [libc::pollfd {
            fd: -1,
            events: libc::POLLIN,
            revents: 0,
        }; 2];
        let mut nfds = 0usize;
        if let Some(ref p) = stdout_pipe {
            fds[nfds].fd = p.as_raw_fd();
            nfds += 1;
        }
        if let Some(ref p) = stderr_pipe {
            fds[nfds].fd = p.as_raw_fd();
            nfds += 1;
        }

        if nfds > 0 {
            // SAFETY: `fds[..nfds]` contains live open pipe fds owned by this function.
            let _ = unsafe { libc::poll(fds.as_mut_ptr(), nfds as libc::nfds_t, wait_ms) };
            if Instant::now() >= deadline {
                drop(stdout_pipe);
                drop(stderr_pipe);
                if exit_status.is_none() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                return Err(CmdError::Timeout);
            }
        } else {
            thread::sleep(Duration::from_millis(wait_ms as u64));
        }
    }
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
    host: String,
    repo_path: String,
}

fn is_valid_remote_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 || !host.contains('.') {
        return false;
    }
    if host.starts_with('.') || host.ends_with('.') || host.starts_with('-') || host.ends_with('-')
    {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn parse_host_and_port(authority: &str, default_port: u16) -> Option<String> {
    if authority.is_empty() || authority.contains('[') || authority.contains(']') {
        return None;
    }
    let host_part = if let Some((h, p)) = authority.split_once(':') {
        if p.is_empty() || p.contains(':') || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let port: u16 = p.parse().ok()?;
        if port != default_port {
            return None;
        }
        h
    } else {
        authority
    };
    let host = host_part.to_ascii_lowercase();
    if !is_valid_remote_host(&host) {
        return None;
    }
    Some(host)
}

fn is_valid_repo_path(path: &str) -> bool {
    if path.is_empty() || !path.contains('/') {
        return false;
    }
    if path.starts_with('/') || path.ends_with('/') {
        return false;
    }
    path.split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn parse_remote_url(raw: &str, hint: Option<&PrHint>) -> Option<ParsedRemote> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.contains('\\')
    {
        return None;
    }

    let (host, path) = if let Some(rest) = trimmed.strip_prefix("https://") {
        let (raw_auth, raw_path) = rest.split_once('/')?;
        let authority = if let Some((userinfo, h)) = raw_auth.split_once('@') {
            if userinfo.is_empty() || h.contains('@') {
                return None;
            }
            h
        } else {
            raw_auth
        };
        (parse_host_and_port(authority, 443)?, raw_path)
    } else if let Some(rest) = trimmed.strip_prefix("ssh://") {
        let (raw_auth, raw_path) = rest.split_once('/')?;
        let authority = if let Some((userinfo, h)) = raw_auth.split_once('@') {
            if userinfo.is_empty() || h.contains('@') {
                return None;
            }
            h
        } else {
            raw_auth
        };
        (parse_host_and_port(authority, 22)?, raw_path)
    } else {
        if trimmed.contains("://") {
            return None;
        }
        let rest = trimmed.strip_prefix("git@")?;
        let (raw_host, raw_path) = rest.split_once(':')?;
        if raw_host.contains('/') || raw_host.contains(':') || raw_host.contains('@') {
            return None;
        }
        let h = raw_host.to_ascii_lowercase();
        if !is_valid_remote_host(&h) {
            return None;
        }
        (h, raw_path)
    };

    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if !is_valid_repo_path(path) {
        return None;
    }

    let provider = if host == "github.com" {
        PrProvider::GitHub
    } else if host == "gitlab.com" {
        PrProvider::GitLab
    } else if matches!(hint, Some(h) if h.provider == PrProvider::GitLab) {
        // Explicit GitLab hint only selects provider routing; actual remote host,
        // repo path, project ID, branch, and non-fork status are strictly verified.
        PrProvider::GitLab
    } else {
        return None;
    };
    Some(ParsedRemote {
        provider,
        host,
        repo_path: path.to_owned(),
    })
}

fn resolve_branch_remote(repo_root: &Path, branch: &str) -> Result<String, ()> {
    let branch_remote_key = format!("branch.{branch}.remote");
    let remote_name = match run_git(repo_root, &["config", "--get", &branch_remote_key]) {
        Ok(o) if o.success => {
            let name = String::from_utf8_lossy(&o.stdout).trim().to_owned();
            if name.is_empty() {
                return Err(());
            }
            name
        }
        Ok(o) if o.code == Some(1) && o.stdout.is_empty() && o.stderr.is_empty() => {
            "origin".to_owned()
        }
        _ => return Err(()),
    };
    if remote_name.starts_with('-')
        || remote_name
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(());
    }
    Ok(remote_name)
}

fn resolve_remote(
    repo_root: &Path,
    branch: &str,
    hint: Option<&PrHint>,
) -> Result<ParsedRemote, PrFailure> {
    let remote_name =
        resolve_branch_remote(repo_root, branch).map_err(|_| PrFailure::InvalidRemote)?;

    // `git remote get-url -- <name>` returns the first effective fetch URL with `insteadOf`
    // applied, while `--` prevents remote names from being parsed as options.
    let out = run_git(repo_root, &["remote", "get-url", "--", &remote_name])
        .map_err(|_| PrFailure::InvalidRemote)?;
    if !out.success {
        return Err(PrFailure::InvalidRemote);
    }
    let url = String::from_utf8_lossy(&out.stdout);
    let parsed = parse_remote_url(&url, hint).ok_or(PrFailure::InvalidRemote)?;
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
        host: &str,
        expected_repo_path: &str,
        deadline: Instant,
    ) -> Result<u64, PrFailure> {
        let args = vec![
            "api".to_owned(),
            "--hostname".to_owned(),
            host.to_owned(),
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
                match self.resolve_gitlab_project_id(
                    repo_root,
                    &remote.host,
                    &remote.repo_path,
                    deadline,
                ) {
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
                        "--hostname".to_owned(),
                        remote.host.clone(),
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
                            "--hostname".to_owned(),
                            remote.host.clone(),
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

fn strip_redirecting_git_env(cmd: &mut Command) {
    // Strip repo/worktree/index/discovery/config-injection variables on the child ONLY,
    // preserving the target repository's own local config (such as `url.<base>.insteadOf`).
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_PREFIX",
        "GIT_SUPER_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_NAMESPACE",
        "GIT_GRAFT_FILE",
        "GIT_REPLACE_REF_BASE",
        "GIT_CEILING_DIRECTORIES",
        "GIT_DISCOVERY_ACROSS_FILESYSTEM",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
    ] {
        cmd.env_remove(key);
    }
    for (k, _) in std::env::vars_os() {
        if let Some(name) = k.to_str() {
            if name.starts_with("GIT_CONFIG_KEY_") || name.starts_with("GIT_CONFIG_VALUE_") {
                cmd.env_remove(&k);
            }
        }
    }
}

fn run_git(repo_root: &Path, args: &[&str]) -> Result<CmdOutput, CmdError> {
    let mut cmd = Command::new("git");
    strip_redirecting_git_env(&mut cmd);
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
    let Ok(remote_name) = resolve_branch_remote(repo_root, branch) else {
        return DefaultBranchCheck::Unknown;
    };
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

    match verify_worktree_toplevel_contains(repo_root) {
        Ok(Some(_)) => {}
        Ok(None) | Err(()) => {
            reasons.push(RetentionReason::WorktreeCheckFailed);
            return reasons;
        }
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
        DefaultBranchCheck::Unknown => {
            reasons.push(RetentionReason::WorktreeCheckFailed);
            return reasons;
        }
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

    // Check git worktree status fail-closed across the artifact's parent directory and every
    // ancestor up to filesystem root (catching symlinked, bare, broken, or unreadable `.git`
    // entries both inside and above `canon_root`), and enforce component-wise worktree
    // containment on every detected Git repository.
    let mut checked_root = false;
    let mut check_dir = canon_file.parent();
    while let Some(dir) = check_dir {
        let dot_git = dir.join(".git");
        match fs::symlink_metadata(&dot_git) {
            Ok(meta) if meta.file_type().is_symlink() => {
                push_unique_reason(&mut reasons, RetentionReason::WorktreeCheckFailed);
                if dir == canon_root {
                    checked_root = true;
                }
            }
            Ok(_) => {
                check_git_worktree_for_dir(dir, &mut reasons);
                if dir == canon_root {
                    checked_root = true;
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(_) => {
                push_unique_reason(&mut reasons, RetentionReason::WorktreeCheckFailed);
            }
        }
        if dir == canon_root {
            break;
        }
        check_dir = dir.parent();
    }
    if !checked_root {
        check_git_worktree_for_dir(&canon_root, &mut reasons);
    }

    reasons
}

fn push_unique_reason(reasons: &mut Vec<RetentionReason>, reason: RetentionReason) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

fn find_nearest_dot_git_parent(start: &Path) -> Result<Option<PathBuf>, ()> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        match fs::symlink_metadata(&dot_git) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(()),
            Ok(_) => return Ok(Some(dir.to_path_buf())),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err(()),
        }
        cur = dir.parent();
    }
    Ok(None)
}

fn verify_worktree_toplevel_contains(dir: &Path) -> Result<Option<PathBuf>, ()> {
    let canon_dir = fs::canonicalize(dir).map_err(|_| ())?;
    let nearest_dot_git_dir = find_nearest_dot_git_parent(&canon_dir)?;

    let inside = run_git(&canon_dir, &["rev-parse", "--is-inside-work-tree"]).map_err(|_| ())?;
    if !inside.success {
        let stderr = String::from_utf8_lossy(&inside.stderr).to_ascii_lowercase();
        if nearest_dot_git_dir.is_none()
            && inside.code == Some(128)
            && stderr.starts_with("fatal: not a git repository")
        {
            return Ok(None);
        }
        return Err(());
    }
    if String::from_utf8_lossy(&inside.stdout).trim() != "true" {
        return Err(());
    }

    let top_out = run_git(&canon_dir, &["rev-parse", "--show-toplevel"]).map_err(|_| ())?;
    if !top_out.success {
        return Err(());
    }
    let top_raw = String::from_utf8_lossy(&top_out.stdout).trim().to_owned();
    if top_raw.is_empty() {
        return Err(());
    }
    let canon_top = fs::canonicalize(top_raw).map_err(|_| ())?;
    // Require both component-wise containment AND exact match with the nearest `.git`
    // marker's canonical parent so `core.worktree` cannot redirect A=B/work -> ancestor B.
    let Some(expected_top) = nearest_dot_git_dir else {
        return Err(());
    };
    if !canon_dir.starts_with(&canon_top) || canon_top != expected_top {
        return Err(());
    }
    Ok(Some(canon_top))
}

fn check_git_worktree_for_dir(dir: &Path, reasons: &mut Vec<RetentionReason>) {
    match verify_worktree_toplevel_contains(dir) {
        Ok(Some(_)) => match is_clean_worktree(dir) {
            Ok(true) => {}
            Ok(false) => push_unique_reason(reasons, RetentionReason::DirtyWorktree),
            Err(()) => push_unique_reason(reasons, RetentionReason::WorktreeCheckFailed),
        },
        Ok(None) => {}
        Err(()) => push_unique_reason(reasons, RetentionReason::WorktreeCheckFailed),
    }
}
