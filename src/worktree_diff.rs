//! Lock-free Git status and change counts for a session's working tree.
//!
//! Inspecting never creates or contends on `.git/index.lock` while an agent
//! runs git commands in the same worktree, and git runs without external
//! helpers: the folder can be written by others, so nothing that its own
//! configuration names is started.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Base reference for the change counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiffBase {
    #[default]
    Head,
    MergeBase,
}

/// File change classification in the working tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileStatus {
    Modified,
    Added,
    Deleted,
    Untracked,
}

/// One changed file, with its added and deleted line counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub status: FileStatus,
    pub additions: usize,
    pub deletions: usize,
}

/// Lock-free change counts for one session worktree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorktreeDiff {
    pub base: DiffBase,
    pub files: Vec<ChangedFile>,
    pub total_additions: usize,
    pub total_deletions: usize,
}

/// Why there is no count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CountError {
    /// The folder is gone, or git has no working tree there.
    NoRepository,
    /// A step failed or was too slow, so nothing is known about the changes.
    Failed(String),
}

impl From<String> for CountError {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

/// How long [`inspect`] may take, all its `git` calls together.
pub const TIME_LIMIT: Duration = Duration::from_secs(10);

pub(crate) const GIT: &str = "/usr/bin/git";

/// The most output of one `git` call that is read.
const MOST_OUTPUT: u64 = 8 * 1024 * 1024;

/// An untracked file that is larger is counted as a file, not by its lines.
const MOST_FILE: u64 = 1024 * 1024;

/// What git said, and what it ended with. There is no code after a signal.
struct Answer {
    code: Option<i32>,
    out: String,
    err: String,
}

type Reader = std::thread::JoinHandle<std::io::Result<Vec<u8>>>;

/// Reads a pipe on a thread, so that git never waits for a reader. More than
/// [`MOST_OUTPUT`] is an error: a part of the output gives a wrong count.
fn read_all(pipe: impl Read + Send + 'static) -> Reader {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.take(MOST_OUTPUT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MOST_OUTPUT {
            return Err(ErrorKind::FileTooLarge.into());
        }
        Ok(bytes)
    })
}

/// Configuration for `git`, as keys and values.
type Overrides = Vec<(String, &'static str)>;

/// A folder to read without any program that its own configuration names.
struct Repo<'a> {
    /// The program to run, so that a test can have its own.
    git: &'a Path,
    dir: &'a Path,
    deadline: Instant,
    /// Configuration that switches the filters of the repository off.
    overrides: Overrides,
}

impl<'a> Repo<'a> {
    /// Also says whether the working tree can be outside of `dir`.
    fn open(git: &'a Path, dir: &'a Path, limit: Duration) -> Result<(Self, bool), String> {
        let mut repo = Self {
            git,
            dir,
            deadline: Instant::now() + limit,
            overrides: Vec::new(),
        };
        let (overrides, moved) = repo.read_config()?;
        repo.overrides = overrides;
        Ok((repo, moved))
    }

    /// A filter that the configuration of the repository defines runs when
    /// `git diff` reads a file, so each one is set to nothing. A filter of
    /// the user's own configuration stays as it is. It is read for each count:
    /// the configuration can change at any time.
    ///
    /// Also says whether `core.worktree` is set, which can put the working
    /// tree outside of the folder.
    fn read_config(&self) -> Result<(Overrides, bool), String> {
        let args = [
            "config",
            "--includes",
            "--show-scope",
            "--name-only",
            "-z",
            "--get-regexp",
            "^(filter\\.|core\\.worktree$)",
        ];
        // `git config` ends with 1 when nothing matches.
        let listed = self.output(&args, &[0, 1])?;
        let mut names = BTreeSet::new();
        let mut moved = false;
        let mut fields = listed.split('\0');
        while let (Some(scope), Some(key)) = (fields.next(), fields.next()) {
            moved |= key == "core.worktree";
            if !matches!(scope, "local" | "worktree") {
                continue;
            }
            let inner = key.strip_prefix("filter.").and_then(|k| k.rsplit_once('.'));
            if let Some((name, _)) = inner {
                names.insert(name.to_owned());
            }
        }
        let off = names
            .into_iter()
            .flat_map(|name| {
                [
                    ("clean", ""),
                    ("smudge", ""),
                    ("process", ""),
                    ("required", "false"),
                ]
                .map(|(key, value)| (format!("filter.{name}.{key}"), value))
            })
            .collect();
        Ok((off, moved))
    }

    /// `git` with no lock, no pager, no prompt, no hook, no monitor, no
    /// transport and no input.
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(self.git);
        cmd.arg("-C")
            .arg(self.dir)
            .args(["--no-pager", "--no-optional-locks"])
            .args(["-c", "core.fsmonitor=false"])
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_PAGER", "cat")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "none")
            // `is_work_tree` reads a message of git.
            .env("LC_ALL", "C")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_EXTERNAL_DIFF")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped());
        // By environment and not by `-c`, so that a `=` in a name is kept.
        cmd.env("GIT_CONFIG_COUNT", self.overrides.len().to_string());
        for (index, (key, value)) in self.overrides.iter().enumerate() {
            cmd.env(format!("GIT_CONFIG_KEY_{index}"), key)
                .env(format!("GIT_CONFIG_VALUE_{index}"), value);
        }
        cmd
    }

    fn is_late(&self) -> bool {
        Instant::now() >= self.deadline
    }

    /// Runs git to its end, whatever it ends with. Its messages go to
    /// `messages`.
    fn ask(&self, args: &[&str], messages: Stdio) -> Result<Answer, String> {
        let failed = || format!("git {} failed", args.join(" "));
        let late = || format!("git {} took too long", args.join(" "));
        if self.is_late() {
            return Err(late());
        }
        let mut child = self
            .command(args)
            .stderr(messages)
            .spawn()
            .map_err(|e| format!("failed to run git: {e}"))?;
        let out = read_all(child.stdout.take().ok_or_else(failed)?);
        let err = child.stderr.take().map(read_all);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if !self.is_late() => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(late());
                }
            }
        };
        let text = |reader: Reader| match reader.join() {
            Ok(Ok(bytes)) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
            _ => Err(failed()),
        };
        Ok(Answer {
            code: status.code(),
            out: text(out)?,
            err: err.map_or(Ok(String::new()), text)?,
        })
    }

    fn output(&self, args: &[&str], ok: &[i32]) -> Result<String, String> {
        let answer = self.ask(args, Stdio::null())?;
        if answer.code.is_some_and(|code| ok.contains(&code)) {
            Ok(answer.out)
        } else {
            Err(format!("git {} failed", args.join(" ")))
        }
    }

    fn run(&self, args: &[&str]) -> Result<String, String> {
        self.output(args, &[0])
    }

    /// The kind and the lines of each tracked file that differs from `base`.
    fn diff(&self, base: &str) -> Result<String, String> {
        self.run(&[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=dirty",
            "-M",
            "--raw",
            "--numstat",
            "-z",
            base,
            "--",
        ])
    }

    /// The new files, or [`CountError::NoRepository`] where there is no
    /// working tree. git is asked whether there is one only when listing them
    /// failed, or when the answer of the list cannot be trusted (`moved`).
    fn untracked(&self, moved: bool) -> Result<String, CountError> {
        if moved && !self.is_work_tree()? {
            return Err(CountError::NoRepository);
        }
        match self.run(&["ls-files", "--others", "--exclude-standard", "-z"]) {
            Ok(listed) => Ok(listed),
            Err(_) if !moved && !self.is_work_tree()? => Err(CountError::NoRepository),
            Err(why) => Err(why.into()),
        }
    }

    /// Whether git has a working tree here. Only its own word that there is no
    /// repository counts as a no.
    fn is_work_tree(&self) -> Result<bool, String> {
        let answer = self.ask(&["rev-parse", "--is-inside-work-tree"], Stdio::piped())?;
        if answer.code == Some(0) {
            Ok(answer.out.trim() == "true")
        } else if answer.err.contains("not a git repository") {
            Ok(false)
        } else {
            Err(format!("git rev-parse failed: {}", answer.err.trim()))
        }
    }

    /// Whether `HEAD` is a branch without a commit. `rev-parse` finds no commit
    /// for a branch that is damaged too, but `symbolic-ref` fails there.
    fn has_no_commit(&self) -> Result<bool, String> {
        let head = self.ask(&["rev-parse", "--verify", "--quiet", "HEAD"], Stdio::null())?;
        match head.code {
            Some(0) => Ok(false),
            Some(1) => self.run(&["symbolic-ref", "--quiet", "HEAD"]).map(|_| true),
            _ => Err("git rev-parse HEAD failed".to_owned()),
        }
    }

    /// The lines of an untracked file. A link, a pipe and a large file have
    /// none. After the time limit nothing is read.
    fn lines_of(&self, path: &str) -> Result<usize, String> {
        if self.is_late() {
            return Err("reading the new files took too long".to_owned());
        }
        let file = self.dir.join(path);
        let small = std::fs::symlink_metadata(&file)
            .is_ok_and(|meta| meta.is_file() && meta.len() <= MOST_FILE);
        if !small {
            return Ok(0);
        }
        Ok(std::fs::read_to_string(file).map_or(0, |text| text.lines().count()))
    }

    /// The untracked files that `ls-files` listed.
    fn new_files(&self, listed: &str) -> Result<Vec<ChangedFile>, String> {
        listed
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(|path| {
                Ok(ChangedFile {
                    path: path.to_owned(),
                    status: FileStatus::Untracked,
                    additions: self.lines_of(path)?,
                    deletions: 0,
                })
            })
            .collect()
    }
}

fn resolve_base(repo: &Repo, base: DiffBase) -> String {
    match base {
        DiffBase::Head => "HEAD".to_owned(),
        DiffBase::MergeBase => {
            for target in ["main", "master"] {
                if let Ok(sha) = repo.run(&["merge-base", "HEAD", target]) {
                    let trimmed = sha.trim();
                    if !trimmed.is_empty() {
                        return trimmed.to_owned();
                    }
                }
            }
            "HEAD".to_owned()
        }
    }
}

/// The files of `git diff --raw --numstat -z`, by their path: first an entry
/// `:<modes and ids> <status>` for each file, then `<added> <deleted>` for
/// each. After a status of a rename or a copy come two paths, the old and the
/// new one; in the lines, an empty path says the same. The new one counts.
fn tracked_files(diff: &str) -> BTreeMap<String, ChangedFile> {
    let mut files = BTreeMap::new();
    let mut fields = diff.split('\0');
    while let Some(field) = fields.next() {
        let (path, status, lines) = if let Some(entry) = field.strip_prefix(':') {
            let code = entry
                .rsplit(' ')
                .next()
                .and_then(|code| code.chars().next());
            if matches!(code, Some('R' | 'C')) {
                fields.next();
            }
            let status = match code {
                Some('A') => FileStatus::Added,
                Some('D') => FileStatus::Deleted,
                _ => FileStatus::Modified,
            };
            (fields.next(), Some(status), None)
        } else {
            let mut parts = field.splitn(3, '\t');
            let (Some(added), Some(deleted), Some(path)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let path = if path.is_empty() {
                fields.next();
                fields.next()
            } else {
                Some(path)
            };
            // `-` stands for the lines of a binary file.
            let count = |number: &str| number.parse::<usize>().unwrap_or(0);
            (path, None, Some((count(added), count(deleted))))
        };
        let Some(path) = path else {
            continue;
        };
        let file = files.entry(path.to_owned()).or_insert_with(|| ChangedFile {
            path: path.to_owned(),
            status: FileStatus::Modified,
            additions: 0,
            deletions: 0,
        });
        if let Some(status) = status {
            file.status = status;
        }
        if let Some((additions, deletions)) = lines {
            (file.additions, file.deletions) = (additions, deletions);
        }
    }
    files
}

/// Counts the changed files and lines of the worktree at `dir` without
/// acquiring `.git/index.lock`. There is a count only when every step worked.
pub fn inspect(dir: &Path, base: DiffBase) -> Result<WorktreeDiff, CountError> {
    inspect_within(dir, base, TIME_LIMIT)
}

/// [`inspect`] that gives up after `limit`.
pub fn inspect_within(
    dir: &Path,
    base: DiffBase,
    limit: Duration,
) -> Result<WorktreeDiff, CountError> {
    inspect_by(Path::new(GIT), dir, base, limit)
}

/// [`inspect_within`] with another program for `git`.
pub(crate) fn inspect_by(
    git: &Path,
    dir: &Path,
    base: DiffBase,
    limit: Duration,
) -> Result<WorktreeDiff, CountError> {
    if std::fs::metadata(dir).is_err_and(|e| e.kind() == ErrorKind::NotFound) {
        return Err(CountError::NoRepository);
    }
    let (repo, moved) = Repo::open(git, dir, limit)?;
    // First, because it also tells whether there is a repository.
    let untracked = repo.untracked(moved)?;

    // Tracked changes against `base_ref` (works even when index.lock is held).
    let base_ref = resolve_base(&repo, base);
    let diff = match repo.diff(&base_ref) {
        Ok(diff) => diff,
        // Without a commit there is nothing to compare with, only new files.
        // It is asked only now: on a busy Mac each start of git can take
        // seconds.
        Err(_) if repo.has_no_commit()? => String::new(),
        Err(why) => return Err(why.into()),
    };
    let mut file_map = tracked_files(&diff);
    for file in repo.new_files(&untracked)? {
        file_map.entry(file.path.clone()).or_insert(file);
    }

    let files: Vec<ChangedFile> = file_map.into_values().collect();
    let total_additions = files.iter().map(|f| f.additions).sum();
    let total_deletions = files.iter().map(|f| f.deletions).sum();

    Ok(WorktreeDiff {
        base,
        files,
        total_additions,
        total_deletions,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// Long enough for a busy Mac, where one start of git took 19 seconds.
    pub(crate) const PLENTY: Duration = Duration::from_secs(300);

    /// The steps that a count is made of, by a word of their arguments.
    const STEPS: [&str; 2] = ["--raw", "ls-files"];

    /// A folder of one test, with programs that stand in for `git`. None of
    /// them reads the configuration of the user.
    pub(crate) struct Scratch(pub PathBuf);

    impl Scratch {
        pub(crate) fn new(tag: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let next = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!("rusterm-count-{tag}-{}-{next}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            std::fs::create_dir_all(dir.join("home")).unwrap();
            Self(std::fs::canonicalize(dir).unwrap())
        }

        /// The real `git`, but `action` runs in the shell first.
        fn program(&self, name: &str, action: &str) -> PathBuf {
            let file = self.0.join(name);
            let home = self.0.join("home");
            let script = format!(
                "#!/bin/sh\nunset XDG_CONFIG_HOME\nexport HOME='{}' \
                 GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1\n{action}\n\
                 exec /usr/bin/git \"$@\"\n",
                home.display()
            );
            std::fs::write(&file, script).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
            file
        }

        /// The first start of a new program is slow on a Mac, so each test has
        /// only one of these.
        pub(crate) fn git(&self) -> PathBuf {
            let file = self.0.join("git");
            if file.exists() {
                return file;
            }
            self.program("git", "")
        }

        /// A `git` that does `action` in the step that `word` names, and the
        /// file that is there once it was asked for that step.
        fn git_with(&self, word: &str, action: &str) -> (PathBuf, PathBuf) {
            let asked = self.0.join(format!("asked{word}"));
            let action = format!(
                "case \"$*\" in *{word}*) : > '{}'; {action};; esac",
                asked.display()
            );
            (self.program(&format!("git{word}"), &action), asked)
        }

        pub(crate) fn run(&self, repo: &Path, args: &[&str]) {
            let done = Command::new(GIT)
                .arg("-C")
                .arg(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .env("HOME", self.0.join("home"))
                .env_remove("XDG_CONFIG_HOME")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git runs");
            assert!(done.status.success(), "git {args:?}: {done:?}");
        }

        /// A repository without a commit, on the branch `main`.
        pub(crate) fn empty_repo(&self, name: &str) -> PathBuf {
            let repo = self.0.join(name);
            std::fs::create_dir_all(&repo).unwrap();
            self.run(&repo, &["init", "-q", "-b", "main"]);
            repo
        }

        /// A repository whose count is 2 files, +3 -1.
        pub(crate) fn changed_repo(&self, name: &str) -> PathBuf {
            let repo = self.empty_repo(name);
            std::fs::write(repo.join("a.txt"), "one\ntwo\n").unwrap();
            self.run(&repo, &["add", "."]);
            self.run(&repo, &["commit", "-qm", "first"]);
            std::fs::write(repo.join("a.txt"), "one\nthree\nfour\n").unwrap();
            std::fs::write(repo.join("new.txt"), "new\n").unwrap();
            repo
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The count of `repo`: files, added lines, deleted lines.
    fn counted(scratch: &Scratch, repo: &Path) -> (usize, usize, usize) {
        let diff = inspect_by(&scratch.git(), repo, DiffBase::Head, PLENTY).unwrap();
        (diff.files.len(), diff.total_additions, diff.total_deletions)
    }

    /// A repository with one commit of a file of four lines.
    fn committed(scratch: &Scratch, name: &str) -> PathBuf {
        let repo = scratch.empty_repo("repo");
        std::fs::write(repo.join(name), "one\ntwo\nthree\nfour\n").unwrap();
        scratch.run(&repo, &["add", "."]);
        scratch.run(&repo, &["commit", "-qm", "first"]);
        repo
    }

    #[test]
    fn a_renamed_file_is_one_file() {
        let scratch = Scratch::new("renamed");
        let repo = committed(&scratch, "old.txt");
        std::fs::create_dir(repo.join("src")).unwrap();
        scratch.run(&repo, &["mv", "old.txt", "src/new.txt"]);
        assert_eq!(counted(&scratch, &repo), (1, 0, 0));
    }

    #[test]
    fn a_renamed_and_changed_file_is_one_file_with_its_own_lines() {
        let scratch = Scratch::new("renamed-changed");
        let repo = committed(&scratch, "old.txt");
        scratch.run(&repo, &["mv", "old.txt", "新.txt"]);
        std::fs::write(repo.join("新.txt"), "one\ntwo\nthree\nfive\nsix\n").unwrap();
        scratch.run(&repo, &["add", "."]);
        // Also when the configuration says that renames are not looked for.
        scratch.run(&repo, &["config", "diff.renames", "false"]);
        assert_eq!(counted(&scratch, &repo), (1, 2, 1));
    }

    #[test]
    fn the_lines_of_a_new_file_count_for_every_name() {
        let scratch = Scratch::new("names");
        let repo = committed(&scratch, "a.txt");
        let names = [
            "中文.txt",
            "with space.txt",
            "with\ttab",
            "with\"quote",
            "with\nbreak",
        ];
        for name in names {
            std::fs::write(repo.join(name), "one\ntwo\n").unwrap();
        }
        assert_eq!(counted(&scratch, &repo), (5, 10, 0));
    }

    #[test]
    fn a_tracked_file_with_an_unusual_name_counts_its_lines() {
        let scratch = Scratch::new("tracked-names");
        let repo = committed(&scratch, "中\t文.txt");
        std::fs::write(repo.join("中\t文.txt"), "one\n").unwrap();
        assert_eq!(counted(&scratch, &repo), (1, 0, 3));
    }

    /// The arguments of each start of git for one count.
    fn starts(scratch: &Scratch, repo: &Path) -> Vec<String> {
        let log = scratch.0.join("starts");
        let _ = std::fs::remove_file(&log);
        let git = scratch.program("git-log", &format!("echo \"$*\" >> '{}'", log.display()));
        inspect_by(&git, repo, DiffBase::Head, PLENTY).unwrap();
        let logged = std::fs::read_to_string(&log).unwrap();
        logged.lines().map(str::to_owned).collect()
    }

    #[test]
    fn a_count_starts_git_three_times() {
        let scratch = Scratch::new("three");
        let repo = scratch.changed_repo("repo");
        let starts = starts(&scratch, &repo);
        assert_eq!(starts.len(), 3, "{starts:#?}");
        for (start, word) in starts.iter().zip([" config ", " ls-files ", " diff "]) {
            assert!(start.contains(word), "{starts:#?}");
        }
    }

    /// Whether the folder has no working tree can then not be told from what
    /// `ls-files` does, so it is asked for.
    #[test]
    fn a_working_tree_that_is_elsewhere_is_no_repository() {
        let scratch = Scratch::new("elsewhere");
        let repo = scratch.changed_repo("repo");
        let other = scratch.0.join("other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("o.txt"), "o\n").unwrap();
        scratch.run(&repo, &["config", "core.worktree", other.to_str().unwrap()]);
        let count = inspect_by(&scratch.git(), &repo, DiffBase::Head, PLENTY);
        assert_eq!(count, Err(CountError::NoRepository));
    }

    #[test]
    fn a_working_tree_that_the_configuration_names_is_counted() {
        let scratch = Scratch::new("named");
        let repo = scratch.changed_repo("repo");
        scratch.run(&repo, &["config", "core.worktree", repo.to_str().unwrap()]);
        assert_eq!(counted(&scratch, &repo), (2, 3, 1));
    }

    #[test]
    fn a_folder_without_a_working_tree_is_no_repository() {
        let scratch = Scratch::new("no-tree");
        let repo = scratch.changed_repo("repo");
        let bare = scratch.0.join("bare");
        std::fs::create_dir(&bare).unwrap();
        scratch.run(&bare, &["init", "-q", "--bare"]);
        for folder in [bare, repo.join(".git")] {
            let count = inspect_by(&scratch.git(), &folder, DiffBase::Head, PLENTY);
            assert_eq!(count, Err(CountError::NoRepository), "{folder:?}");
        }
    }

    /// For example for a broken folder inside the repository.
    #[test]
    fn a_step_that_finds_no_repository_inside_one_is_a_failure() {
        let scratch = Scratch::new("inside");
        let repo = scratch.changed_repo("repo");
        let says = "echo 'fatal: not a git repository' >&2; exit 128";
        let (git, asked) = scratch.git_with("ls-files", says);
        let count = inspect_by(&git, &repo, DiffBase::Head, PLENTY);
        assert!(asked.exists());
        assert!(matches!(count, Err(CountError::Failed(_))), "{count:?}");
    }

    /// What one count costs, in starts of git and in their processor time, for
    /// a small and a larger repository. Run it alone, with a `HOME` of its own:
    ///
    /// ```text
    /// env HOME=$(mktemp -d) cargo test --release --lib cost_of_one_count -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "a measurement, not a test"]
    fn cost_of_one_count() {
        const ROUNDS: u32 = 20;
        let processor = || {
            // SAFETY: the pointer is to a `rusage` of this function.
            let usage = unsafe {
                let mut usage: libc::rusage = std::mem::zeroed();
                libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage);
                usage
            };
            let time = |t: libc::timeval| t.tv_sec as f64 * 1e3 + t.tv_usec as f64 / 1e3;
            time(usage.ru_utime) + time(usage.ru_stime)
        };
        for files in [30, 1500] {
            let scratch = Scratch::new("cost");
            let repo = scratch.empty_repo("repo");
            for n in 0..files {
                let dir = repo.join(format!("d{}", n % 30));
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join(format!("f{n}.txt")), "one\ntwo\nthree\n").unwrap();
            }
            scratch.run(&repo, &["add", "."]);
            scratch.run(&repo, &["commit", "-qm", "first"]);
            for n in 0..5 {
                std::fs::write(repo.join(format!("d{n}/f{n}.txt")), "other\n").unwrap();
                std::fs::write(repo.join(format!("new{n}.txt")), "new\n").unwrap();
            }
            let log = scratch.0.join("starts");
            let git = scratch.program("git-log", &format!("echo >> '{}'", log.display()));
            inspect_by(&git, &repo, DiffBase::Head, PLENTY).unwrap();
            let starts = std::fs::read_to_string(&log).unwrap().lines().count();
            // Once before the clock: the first start of a program is slower.
            inspect(&repo, DiffBase::Head).unwrap();
            let (before, clock) = (processor(), Instant::now());
            for _ in 0..ROUNDS {
                inspect(&repo, DiffBase::Head).unwrap();
            }
            let processor = (processor() - before) / f64::from(ROUNDS);
            let taken = clock.elapsed().as_secs_f64() * 1e3 / f64::from(ROUNDS);
            println!(
                "{files} files: {starts} starts of git, \
                 {processor:.1} ms of processor, {taken:.1} ms for one count"
            );
        }
    }

    #[test]
    fn a_step_that_fails_is_an_error_and_not_a_count() {
        let scratch = Scratch::new("fails");
        let repo = scratch.changed_repo("repo");
        let good = inspect_by(&scratch.git(), &repo, DiffBase::Head, PLENTY).unwrap();
        assert_eq!(good.files.len(), 2);
        assert_eq!((good.total_additions, good.total_deletions), (3, 1));

        for step in STEPS {
            let (git, asked) = scratch.git_with(step, "exit 1");
            let count = inspect_by(&git, &repo, DiffBase::Head, PLENTY);
            assert!(asked.exists(), "{step} was not asked for");
            assert!(count.is_err(), "{step} failed, and yet: {count:?}");
        }
    }

    #[test]
    fn a_step_that_says_too_much_is_an_error_and_not_a_part_of_the_count() {
        let scratch = Scratch::new("much");
        let repo = scratch.changed_repo("repo");
        // One byte more than is read, and git itself ends well.
        let much = format!("head -c {} /dev/zero; exit 0", MOST_OUTPUT + 1);
        let (git, asked) = scratch.git_with("ls-files", &much);
        let count = inspect_by(&git, &repo, DiffBase::Head, PLENTY);
        assert!(asked.exists());
        assert!(count.is_err());
    }

    #[test]
    fn a_step_that_is_too_slow_is_an_error_and_not_a_count() {
        let scratch = Scratch::new("slow");
        let repo = scratch.changed_repo("repo");
        for step in STEPS {
            let asked = scratch.0.join(format!("asked{step}"));
            // The other steps are answered at once, without the real git.
            let answers = format!(
                "case \"$*\" in\n*{step}*) : > '{}'; exec sleep 300;;\n\
                 *--is-inside-work-tree*) echo true;;\nesac\nexit 0",
                asked.display()
            );
            let git = scratch.program(&format!("git{step}"), &answers);
            // On a busy Mac the steps before this one can use up the time, so
            // there is more of it until the slow step is reached.
            for seconds in [1, 4, 16, 64] {
                let limit = Duration::from_secs(seconds);
                let count = inspect_by(&git, &repo, DiffBase::Head, limit);
                assert!(count.is_err(), "{step} is too slow, and yet: {count:?}");
                if asked.exists() {
                    break;
                }
            }
            assert!(asked.exists(), "{step} was not asked for");
        }
    }

    #[test]
    fn new_files_are_not_counted_after_the_time_limit() {
        let scratch = Scratch::new("late");
        std::fs::write(scratch.0.join("new.txt"), "one\ntwo\n").unwrap();
        let git = scratch.git();
        let mut repo = Repo {
            git: &git,
            dir: &scratch.0,
            deadline: Instant::now() + PLENTY,
            overrides: Vec::new(),
        };
        let files = repo.new_files("new.txt\0").expect("there is time");
        assert_eq!(files[0].additions, 2);

        repo.deadline = Instant::now();
        let files = repo.new_files("new.txt\0");
        assert!(files.is_err(), "the time is over, and yet: {files:?}");
    }

    #[test]
    fn a_repository_without_a_commit_counts_its_new_files() {
        let scratch = Scratch::new("no-commit");
        let repo = scratch.empty_repo("repo");
        std::fs::write(repo.join("new.txt"), "one\ntwo\n").unwrap();

        let count = inspect_by(&scratch.git(), &repo, DiffBase::Head, PLENTY).unwrap();

        assert_eq!(count.files.len(), 1);
        assert_eq!((count.total_additions, count.total_deletions), (2, 0));
    }

    #[test]
    fn a_branch_that_cannot_be_read_is_not_a_repository_without_a_commit() {
        let scratch = Scratch::new("bad-branch");
        let repo = scratch.changed_repo("repo");
        std::fs::write(repo.join(".git/refs/heads/main"), "").unwrap();

        let count = inspect_by(&scratch.git(), &repo, DiffBase::Head, PLENTY);

        assert!(count.is_err(), "{count:?}");
    }

    #[test]
    fn a_time_limit_that_is_over_ends_the_count() {
        let dir = std::env::temp_dir();
        assert!(inspect_within(&dir, DiffBase::Head, Duration::ZERO).is_err());
    }

    #[test]
    fn inspect_rejects_a_non_git_dir_even_with_untracked_files() {
        let dir = std::env::temp_dir().join(format!("hg-wd-cov-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert!(inspect(&dir, DiffBase::Head).is_err());

        // An untracked file in a non-git folder is still not a checkout.
        std::fs::write(dir.join("new.txt"), "hello\nworld\n").unwrap();
        assert!(inspect(&dir, DiffBase::Head).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
