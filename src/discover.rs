//! Zero-spawn workspace structure discovery and sibling git worktree helpers.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::git_head;

/// Maximum bytes read from `.git`, `commondir`, or `gitdir` metadata files.
const READ_LIMIT: u64 = 4096;

/// Folders directly under `$HOME` that macOS guards with TCC prompts.
const GUARDED: [&str; 7] = [
    "desktop",
    "documents",
    "downloads",
    "library",
    "movies",
    "music",
    "pictures",
];

/// Structural discovery result for a workspace root directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Discovery {
    /// `"repo"`, `"group"`, or `"folder"`.
    pub kind: String,
    /// Canonicalized root path (or original path if canonicalization fails).
    pub root: PathBuf,
    /// Main checkout and linked worktrees when `kind == "repo"`.
    pub worktrees: Vec<WorktreeEntry>,
    /// Direct child git repositories when `kind == "group"`.
    pub repos: Vec<RepoEntry>,
}

/// One git worktree (main checkout or linked worktree) belonging to a repo workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeEntry {
    pub name: String,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub is_main: bool,
    pub open_session_ids: Vec<u64>,
}

/// One direct child git repository inside a group workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoEntry {
    pub name: String,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub open_session_ids: Vec<u64>,
}

/// Fast zero-spawn classification of `root` as `"repo"`, `"group"`, or `"folder"`.
pub fn workspace_kind(root: &Path) -> &'static str {
    let root_canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    if has_dot_git(&root_canon) {
        return "repo";
    }
    let home = resolved_home();
    let Ok(entries) = fs::read_dir(&root_canon) else {
        return "folder";
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().into_string().ok() else {
            continue;
        };
        if name.starts_with('.') || name.contains(char::is_control) {
            continue;
        }
        if let Some(child_path) = accessible_child_dir(&entry, home.as_deref()) {
            if has_dot_git(&child_path) {
                return "group";
            }
        }
    }
    "folder"
}

/// Zero-spawn workspace structure discovery.
///
/// - If `root/.git` exists (directory or worktree file): `kind = "repo"`,
///   listing the main checkout and all linked git worktrees discovered from
///   `<common_git_dir>/worktrees/*/gitdir`.
/// - Else if one or more direct non-hidden subdirectories contain `.git`:
///   `kind = "group"`, listing each child repo with its path and branch.
/// - Else: `kind = "folder"`.
pub fn discover_workspace(root: &Path) -> Discovery {
    let root_canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    if let Some((main_checkout, common_git_dir)) = resolve_repo_dirs(&root_canon) {
        let worktrees = discover_worktrees(&root_canon, main_checkout.as_deref(), &common_git_dir);
        return Discovery {
            kind: "repo".to_owned(),
            root: root_canon,
            worktrees,
            repos: Vec::new(),
        };
    }

    let home = resolved_home();
    let mut repos = Vec::new();
    if let Ok(entries) = fs::read_dir(&root_canon) {
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') || name.contains(char::is_control) {
                continue;
            }
            let Some(child_path) = accessible_child_dir(&entry, home.as_deref()) else {
                continue;
            };
            if has_dot_git(&child_path) {
                let canon = fs::canonicalize(&child_path).unwrap_or(child_path);
                let branch = git_head::branch_for(&canon);
                repos.push(RepoEntry {
                    name,
                    path: canon,
                    branch,
                    open_session_ids: Vec::new(),
                });
            }
        }
    }
    repos.sort_by(|a, b| (a.name.to_lowercase(), &a.name).cmp(&(b.name.to_lowercase(), &b.name)));

    if !repos.is_empty() {
        Discovery {
            kind: "group".to_owned(),
            root: root_canon,
            worktrees: Vec::new(),
            repos,
        }
    } else {
        Discovery {
            kind: "folder".to_owned(),
            root: root_canon,
            worktrees: Vec::new(),
            repos: Vec::new(),
        }
    }
}

/// Where new worktrees are placed relative to the primary checkout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorktreeLayout {
    #[default]
    Grouped,
    Alongside,
}

impl WorktreeLayout {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "grouped" => Ok(Self::Grouped),
            "alongside" => Ok(Self::Alongside),
            _ => Err("worktree_layout must be grouped or alongside".into()),
        }
    }
}

/// The name and the layout that a workspace on `folder` starts with
/// (`docs/worktree-layout.md`). It reads only the path.
pub fn workspace_defaults(folder: &Path) -> (String, WorktreeLayout) {
    let base = folder
        .file_name()
        .unwrap_or(folder.as_os_str())
        .to_string_lossy()
        .replace(char::is_control, "?");
    let name = if base.is_empty() { "~".to_owned() } else { base };
    (name, WorktreeLayout::Grouped)
}

/// The preview and creation paths must agree even from a linked checkout.
pub fn worktree_target(
    repo_root: &Path,
    name: &str,
    layout: WorktreeLayout,
) -> Result<(PathBuf, PathBuf), String> {
    validate_worktree_name(name)?;
    let canon_input = fs::canonicalize(repo_root).map_err(|err| {
        format!(
            "repository path {} is not accessible: {err}",
            repo_root.display()
        )
    })?;
    let checkout_root = find_checkout_root(&canon_input)
        .ok_or_else(|| format!("{} is not inside a git repository", canon_input.display()))?;
    let base_repo = match resolve_repo_dirs(&checkout_root) {
        Some((Some(main), _)) => main,
        Some((None, _)) => checkout_root,
        None => {
            return Err(format!("{} is not a git repository", canon_input.display()));
        }
    };

    let parent = base_repo
        .parent()
        .ok_or_else(|| format!("repository {} has no parent directory", base_repo.display()))?;
    let repo_name = base_repo
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("invalid repository directory name: {}", base_repo.display()))?;

    let root = match layout {
        WorktreeLayout::Grouped => parent.join(format!("{repo_name}-wt")),
        WorktreeLayout::Alongside => parent.to_owned(),
    };
    Ok((base_repo, root.join(name)))
}

pub fn ensure_sibling_worktree(
    repo_root: &Path,
    name: &str,
    branch: Option<&str>,
    base: Option<&str>,
) -> Result<PathBuf, String> {
    ensure_worktree(repo_root, name, branch, base, WorktreeLayout::Grouped)
}

pub fn ensure_worktree(
    repo_root: &Path,
    name: &str,
    branch: Option<&str>,
    base: Option<&str>,
    layout: WorktreeLayout,
) -> Result<PathBuf, String> {
    if let Some(br) = branch {
        validate_git_ref("branch", br)?;
    }
    if let Some(b) = base {
        validate_git_ref("base", b)?;
    }
    let (base_repo, wt_path) = worktree_target(repo_root, name, layout)?;
    let wt_parent = wt_path.parent().expect("a worktree has a parent");
    if wt_parent.is_symlink() || wt_path.is_symlink() {
        return Err("Refusing to follow a symlink at the worktree destination".into());
    }
    if wt_path.try_exists().map_err(|e| e.to_string())? {
        let valid = discover_workspace(&base_repo)
            .worktrees
            .into_iter()
            .any(|w| {
                !w.is_main
                    && w.path == wt_path
                    && branch.is_none_or(|b| w.branch.as_deref() == Some(b))
            });
        if valid
            && resolve_repo_dirs(&wt_path).is_some_and(|(_, common)| {
                Some(common) == resolve_repo_dirs(&base_repo).map(|(_, c)| c)
            })
        {
            return Ok(wt_path);
        }
        return Err(format!("target path {} already exists and is not a git worktree of this repository with the requested branch",wt_path.display()));
    }

    fs::create_dir_all(wt_parent).map_err(|err| {
        format!(
            "failed to create worktree directory {}: {err}",
            wt_parent.display()
        )
    })?;

    let target_branch = branch.unwrap_or(name);
    let local_branch_exists = Command::new("git")
        .arg("-C")
        .arg(&base_repo)
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{target_branch}"),
        ])
        .status()
        .map_err(|err| format!("failed to run git show-ref: {err}"))?
        .success();

    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(&base_repo).args(["worktree", "add"]);
    if local_branch_exists {
        cmd.arg("--").arg(&wt_path).arg(target_branch);
    } else {
        cmd.arg("-b").arg(target_branch).arg("--").arg(&wt_path);
        if let Some(base_ref) = base {
            cmd.arg(base_ref);
        }
    }

    let output = cmd
        .output()
        .map_err(|err| format!("failed to run git worktree add: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        return Err(format!("git worktree add failed: {detail}"));
    }

    fs::canonicalize(&wt_path).map_err(|err| {
        format!(
            "worktree created at {} but could not be canonicalized: {err}",
            wt_path.display()
        )
    })
}

pub(crate) fn validate_worktree_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("worktree name must not be empty".to_owned());
    }
    if name.starts_with('-') {
        return Err(format!("worktree name must not start with '-': {name:?}"));
    }
    if name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.contains(char::is_control)
    {
        return Err(format!("invalid worktree name: {name:?}"));
    }
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(format!(
            "worktree name must be a single path component: {name:?}"
        )),
    }
}

pub(crate) fn validate_git_ref(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if value.starts_with('-') {
        return Err(format!("{label} must not start with '-': {value:?}"));
    }
    if value.contains('\0') || value.contains(char::is_control) {
        return Err(format!("invalid {label}: {value:?}"));
    }
    Ok(())
}

fn has_dot_git(dir: &Path) -> bool {
    fs::symlink_metadata(dir.join(".git")).is_ok()
}

fn find_checkout_root(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        if has_dot_git(dir) {
            return Some(dir.to_path_buf());
        }
        current = dir.parent();
    }
    None
}

fn read_small(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut buf = String::new();
    file.take(READ_LIMIT).read_to_string(&mut buf).ok()?;
    Some(buf)
}

/// Resolves `(main_checkout, common_git_dir)` if `dir` has a `.git` entry
/// (either a normal `.git/` directory or a linked worktree `.git` file).
fn resolve_repo_dirs(dir: &Path) -> Option<(Option<PathBuf>, PathBuf)> {
    let dot_git = dir.join(".git");
    let meta = fs::symlink_metadata(&dot_git).ok()?;
    if meta.is_dir() {
        let common = fs::canonicalize(&dot_git).unwrap_or(dot_git);
        return Some((Some(dir.to_path_buf()), common));
    }
    if meta.is_file() {
        let text = read_small(&dot_git)?;
        let raw_gitdir = text
            .lines()
            .find_map(|line| line.strip_prefix("gitdir:").map(str::trim))
            .filter(|s| !s.is_empty())?;
        let gitdir_path = Path::new(raw_gitdir);
        let gitdir = if gitdir_path.is_absolute() {
            gitdir_path.to_path_buf()
        } else {
            dir.join(gitdir_path)
        };
        let gitdir = fs::canonicalize(&gitdir).unwrap_or(gitdir);

        let common_git_dir = if let Some(commondir_text) = read_small(&gitdir.join("commondir")) {
            let trimmed = commondir_text.lines().next().unwrap_or("").trim();
            if !trimmed.is_empty() {
                let p = Path::new(trimmed);
                let resolved = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    gitdir.join(p)
                };
                fs::canonicalize(&resolved).unwrap_or(resolved)
            } else {
                fallback_common_git_dir(&gitdir)
            }
        } else {
            fallback_common_git_dir(&gitdir)
        };

        let main_checkout = if common_git_dir.file_name().and_then(|s| s.to_str()) == Some(".git") {
            common_git_dir
                .parent()
                .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
        } else {
            None
        };
        return Some((main_checkout, common_git_dir));
    }
    None
}

fn fallback_common_git_dir(gitdir: &Path) -> PathBuf {
    if let Some(parent) = gitdir.parent() {
        if parent.file_name().and_then(|s| s.to_str()) == Some("worktrees") {
            if let Some(common) = parent.parent() {
                return fs::canonicalize(common).unwrap_or_else(|_| common.to_path_buf());
            }
        }
    }
    gitdir.to_path_buf()
}

fn discover_worktrees(
    root_canon: &Path,
    main_checkout: Option<&Path>,
    common_git_dir: &Path,
) -> Vec<WorktreeEntry> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();

    if let Some(main_path) = main_checkout {
        let canon = fs::canonicalize(main_path).unwrap_or_else(|_| main_path.to_path_buf());
        if canon.is_dir() && seen.insert(canon.clone()) {
            let name = dir_label(&canon);
            let branch = git_head::branch_for(&canon);
            result.push(WorktreeEntry {
                name,
                path: canon,
                branch,
                is_main: true,
                open_session_ids: Vec::new(),
            });
        }
    }

    let mut linked = Vec::new();
    let worktrees_dir = common_git_dir.join("worktrees");
    if let Ok(entries) = fs::read_dir(&worktrees_dir) {
        for entry in entries.flatten() {
            let entry_path = entry.path();
            let Some(gitdir_text) = read_small(&entry_path.join("gitdir")) else {
                continue;
            };
            let raw = gitdir_text.lines().next().unwrap_or("").trim();
            if raw.is_empty() {
                continue;
            }
            let dot_git_path = {
                let p = Path::new(raw);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    entry_path.join(p)
                }
            };
            let Some(wt_dir) = dot_git_path.parent() else {
                continue;
            };
            let Ok(canon) = fs::canonicalize(wt_dir) else {
                continue;
            };
            if !canon.is_dir() || !seen.insert(canon.clone()) {
                continue;
            }
            let name = dir_label(&canon);
            let branch = git_head::branch_for(&canon);
            linked.push(WorktreeEntry {
                name,
                path: canon,
                branch,
                is_main: false,
                open_session_ids: Vec::new(),
            });
        }
    }
    linked.sort_by(|a, b| (a.name.to_lowercase(), &a.name).cmp(&(b.name.to_lowercase(), &b.name)));
    result.extend(linked);

    // Ensure the inspected root itself appears if it wasn't registered under `worktrees/`.
    if seen.insert(root_canon.to_path_buf()) {
        let name = dir_label(root_canon);
        let branch = git_head::branch_for(root_canon);
        result.push(WorktreeEntry {
            name,
            path: root_canon.to_path_buf(),
            branch,
            is_main: main_checkout.is_none(),
            open_session_ids: Vec::new(),
        });
    }

    result
}

fn dir_label(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .replace(char::is_control, "?")
}

fn resolved_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| fs::canonicalize(&h).unwrap_or_else(|_| PathBuf::from(h)))
}

/// Returns the child directory path if `entry` is an accessible, non-guarded directory.
fn accessible_child_dir(entry: &fs::DirEntry, home: Option<&Path>) -> Option<PathBuf> {
    let kind = entry.file_type().ok()?;
    let path = entry.path();
    if kind.is_dir() {
        if is_guarded(&path, home) {
            return None;
        }
        Some(path)
    } else if kind.is_symlink() {
        let target = fs::canonicalize(&path).ok()?;
        if !target.is_dir() || is_guarded(&target, home) {
            return None;
        }
        Some(target)
    } else {
        None
    }
}

fn is_guarded(folder: &Path, home: Option<&Path>) -> bool {
    let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    let folder = lower(folder);
    if folder.parent() == Some(Path::new("/volumes")) {
        return true;
    }
    let Some(home) = home else {
        return false;
    };
    let Ok(rest) = folder.strip_prefix(lower(home)) else {
        return false;
    };
    let Some(first) = rest
        .components()
        .next()
        .and_then(|c| c.as_os_str().to_str())
    else {
        return false;
    };
    let depth = rest.components().count();
    GUARDED.contains(&first) && (depth == 1 || first == "library")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn scratch(name: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rusterm-discover-{name}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo(dir: &Path, branch: &str) {
        fs::create_dir_all(dir).unwrap();
        run_git(dir, &["init", "-b", branch]);
        fs::write(dir.join("README.md"), "hello\n").unwrap();
        run_git(dir, &["add", "README.md"]);
        run_git(
            dir,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );
    }

    #[test]
    fn discovers_plain_folder() {
        let root = scratch("folder");
        fs::create_dir_all(root.join("notes")).unwrap();
        fs::write(root.join("file.txt"), "hi").unwrap();

        let d = discover_workspace(&root);
        assert_eq!(d.kind, "folder");
        assert_eq!(d.root, root);
        assert!(d.worktrees.is_empty());
        assert!(d.repos.is_empty());
        assert_eq!(workspace_kind(&root), "folder");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn discovers_group_with_child_git_repos() {
        let root = scratch("group");
        init_repo(&root.join("beta-api"), "main");
        init_repo(&root.join("Alpha-web"), "develop");
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::create_dir_all(root.join(".hidden/.git")).unwrap();

        let d = discover_workspace(&root);
        assert_eq!(d.kind, "group");
        assert_eq!(workspace_kind(&root), "group");
        assert!(d.worktrees.is_empty());
        assert_eq!(d.repos.len(), 2);
        assert_eq!(d.repos[0].name, "Alpha-web");
        assert_eq!(d.repos[0].branch.as_deref(), Some("develop"));
        assert_eq!(d.repos[1].name, "beta-api");
        assert_eq!(d.repos[1].branch.as_deref(), Some("main"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn discovers_single_repo_and_sibling_worktree_from_both_main_and_worktree() {
        let base = scratch("repo-wt");
        let repo = base.join("sample-chain-platform");
        init_repo(&repo, "main");

        let wt = ensure_sibling_worktree(&repo, "m3-inventory", None, None).unwrap();
        assert_eq!(wt, base.join("sample-chain-platform-wt/m3-inventory"));
        assert!(wt.join(".git").is_file());

        // Idempotent second call returns the same path without error.
        let wt2 = ensure_sibling_worktree(&repo, "m3-inventory", None, None).unwrap();
        assert_eq!(wt2, wt);

        // Discovery from main checkout finds both main and linked worktree.
        let from_main = discover_workspace(&repo);
        assert_eq!(from_main.kind, "repo");
        assert_eq!(workspace_kind(&repo), "repo");
        assert_eq!(from_main.worktrees.len(), 2);
        assert_eq!(from_main.worktrees[0].path, repo);
        assert!(from_main.worktrees[0].is_main);
        assert_eq!(from_main.worktrees[0].branch.as_deref(), Some("main"));
        assert_eq!(from_main.worktrees[1].path, wt);
        assert!(!from_main.worktrees[1].is_main);
        assert_eq!(
            from_main.worktrees[1].branch.as_deref(),
            Some("m3-inventory")
        );

        // Discovery from the linked worktree itself also finds both!
        let from_wt = discover_workspace(&wt);
        assert_eq!(from_wt.kind, "repo");
        assert_eq!(from_wt.worktrees.len(), 2);
        assert_eq!(from_wt.worktrees[0].path, repo);
        assert!(from_wt.worktrees[0].is_main);
        assert_eq!(from_wt.worktrees[1].path, wt);
        assert!(!from_wt.worktrees[1].is_main);

        // Creating a second worktree from an existing local branch checks it out cleanly.
        run_git(&repo, &["branch", "feat/existing-br"]);
        let wt_existing =
            ensure_sibling_worktree(&repo, "existing-wt", Some("feat/existing-br"), None).unwrap();
        assert_eq!(
            git_head::branch_for(&wt_existing).as_deref(),
            Some("feat/existing-br")
        );

        // Creating a third worktree while passing a linked worktree as repo_root
        // still creates a sibling under `<main>-wt/<name>`.
        let wt_from_wt =
            ensure_sibling_worktree(&wt, "from-wt", Some("feat/from-wt"), Some("main")).unwrap();
        assert_eq!(wt_from_wt, base.join("sample-chain-platform-wt/from-wt"));
        assert_eq!(
            git_head::branch_for(&wt_from_wt).as_deref(),
            Some("feat/from-wt")
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn alongside_preserves_main_and_rejects_other_repositories() {
        let base = scratch("alongside");
        let repo = base.join("main");
        init_repo(&repo, "main");
        let add = |path: &Path, name: &str, br| {
            ensure_worktree(path, name, br, None, WorktreeLayout::Alongside)
        };
        let wt = add(&repo, "wt-probe", None).unwrap();
        assert_eq!(wt, base.join("wt-probe"));
        assert_eq!(add(&wt, "second", None).unwrap(), base.join("second"));
        assert_eq!(add(&repo, "wt-probe", None).unwrap(), wt);
        assert!(add(&repo, "wt-probe", Some("wrong")).is_err());
        assert!(add(&repo, "main", None).is_err());
        init_repo(&base.join("other"), "main");
        assert!(add(&repo, "other", None).is_err());
        std::os::unix::fs::symlink(&wt, base.join("alias")).unwrap();
        assert!(add(&repo, "alias", None).is_err());
        assert!(!base.join("main-wt").exists());
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn rejects_invalid_worktree_names() {
        let base = scratch("invalid-wt");
        let repo = base.join("repo");
        init_repo(&repo, "main");

        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "-flag",
            "bad\0name",
            "bad\nname",
        ] {
            assert!(
                ensure_sibling_worktree(&repo, bad, None, None).is_err(),
                "expected error for {bad:?}"
            );
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn discover_edge_cases_guarded_symlinks_and_worktree_errors() {
        // fallback_common_git_dir resolves `<common>/worktrees/<name>` back to `<common>`.
        let base = scratch("edge");
        let common = base.join("repo.git");
        let wt_gitdir = common.join("worktrees/feat-a");
        fs::create_dir_all(&wt_gitdir).unwrap();
        assert_eq!(
            fallback_common_git_dir(&wt_gitdir),
            fs::canonicalize(&common).unwrap()
        );
        assert_eq!(fallback_common_git_dir(&common), common);

        // is_guarded checks `/Volumes/*` and `~/Library/...`, `~/Desktop`.
        let fake_home = Path::new("/Users/tester");
        assert!(is_guarded(Path::new("/Volumes/External"), Some(fake_home)));
        assert!(is_guarded(
            Path::new("/Users/tester/Library/Caches"),
            Some(fake_home)
        ));
        assert!(is_guarded(
            Path::new("/Users/tester/Desktop"),
            Some(fake_home)
        ));
        assert!(!is_guarded(
            Path::new("/Users/tester/Desktop/subdir"),
            Some(fake_home)
        ));
        assert!(!is_guarded(Path::new("/tmp/foo"), None));
        assert!(!is_guarded(fake_home, Some(fake_home)));

        // Symlink child pointing to a git repo inside a group folder is discovered.
        let group = base.join("grp");
        let real_repo = base.join("target-repo");
        fs::create_dir_all(&group).unwrap();
        init_repo(&real_repo, "main");
        std::os::unix::fs::symlink(&real_repo, group.join("linked-repo")).unwrap();
        let file_target = base.join("plain-file");
        fs::write(&file_target, "hi").unwrap();
        std::os::unix::fs::symlink(&file_target, group.join("linked-file")).unwrap();
        let ws = discover_workspace(&group);
        assert_eq!(ws.kind, "group");
        assert_eq!(ws.repos.len(), 1);
        assert_eq!(workspace_kind(&base.join("does-not-exist")), "folder");

        // ensure_sibling_worktree error paths: missing path, non-git dir,
        // existing non-worktree target, invalid git ref, and invalid base ref.
        assert!(ensure_sibling_worktree(&base.join("missing"), "wt", None, None).is_err());
        let plain = base.join("plain-dir");
        fs::create_dir_all(&plain).unwrap();
        assert!(ensure_sibling_worktree(&plain, "wt", None, None).is_err());

        let repo = base.join("err-repo");
        init_repo(&repo, "main");
        let wt_parent = base.join("err-repo-wt");
        fs::create_dir_all(wt_parent.join("occupied")).unwrap();
        assert!(ensure_sibling_worktree(&repo, "occupied", None, None)
            .unwrap_err()
            .contains("not a git worktree"));
        assert!(ensure_sibling_worktree(&repo, "wt2", Some("-badref"), None).is_err());
        assert!(
            ensure_sibling_worktree(&repo, "wt2", None, Some("nonexistent-base-ref"))
                .unwrap_err()
                .contains("git worktree add failed")
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_folder_named_main_takes_the_name_of_its_parent_and_alongside() {
        use WorktreeLayout::{Alongside, Grouped};
        let d = |p: &str| workspace_defaults(Path::new(p));
        assert_eq!(d("/r/rusterm/main"), ("rusterm".to_owned(), Alongside));
        assert_eq!(d("/r/rusterm/main/"), ("rusterm".to_owned(), Alongside));
        // Any other folder keeps its name and `grouped`.
        assert_eq!(d("/r/rusterm/other"), ("other".to_owned(), Grouped));
        assert_eq!(d("/r/rusterm/Main"), ("Main".to_owned(), Grouped));
        assert_eq!(d("/r/rusterm/main2"), ("main2".to_owned(), Grouped));
        assert_eq!(d("/r/main/sub"), ("sub".to_owned(), Grouped));
        // `main` with no named parent has nothing to take.
        assert_eq!(d("/main"), ("main".to_owned(), Grouped));
        assert_eq!(d("main"), ("main".to_owned(), Grouped));
        // The root and an empty path give `~` or the root as today.
        assert_eq!(d("/"), ("/".to_owned(), Grouped));
        assert_eq!(d("").0, "~");
        // Control characters are replaced.
        assert_eq!(d("/r/a\nb/main").0, "a?b");
    }
}
