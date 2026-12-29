//! Isolated Git worktree, non-code artifact SHA-256, and PR/MR verification (#503).

use super::model::{PrHint, RetentionReason};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrFailure {
    ToolMissing,
    SignedOut,
    Offline,
    Timeout,
    InvalidOutput,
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
    fn check_branch(&self, repo_root: &Path, branch: &str, hint: Option<&PrHint>) -> PrLookupOutcome;
}

/// Executes `gh` or `glab` directly with argv (never a shell) and safe flags.
#[derive(Clone, Debug)]
pub struct CliPrVerifier {
    pub gh_path: PathBuf,
    pub glab_path: PathBuf,
    pub search_path: Vec<PathBuf>,
}

impl PrVerifier for CliPrVerifier {
    fn check_branch(
        &self,
        _repo_root: &Path,
        _branch: &str,
        _hint: Option<&PrHint>,
    ) -> PrLookupOutcome {
        unimplemented!("batch 1 TDD stub: CliPrVerifier::check_branch")
    }
}

/// Independently verifies code change eligibility via local git and `pr_verifier`.
pub fn verify_code_delivery(
    _repo_root: &Path,
    _expected_branch: &str,
    _submitted_sha: &str,
    _pr_hint: Option<&PrHint>,
    _pr_verifier: &dyn PrVerifier,
) -> Vec<RetentionReason> {
    unimplemented!("batch 1 TDD stub: verify_code_delivery")
}

/// Independently verifies a saved non-code artifact exists inside `workspace_root`,
/// matches `expected_sha256`, and (when inside a git worktree) has a clean worktree.
pub fn verify_non_code_artifact(
    _workspace_root: &Path,
    _relative_path: &Path,
    _expected_sha256: &str,
) -> Vec<RetentionReason> {
    unimplemented!("batch 1 TDD stub: verify_non_code_artifact")
}
