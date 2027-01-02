//! What CI runs, and when the check `gate` passes (#317, docs/ci.md). The
//! decisions are in `scripts/ci-*.sh`, so they are tried here without GitHub.
//! What only GitHub can evaluate is compared with its exact text.

#[path = "support/home.rs"]
mod home;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// A folder of its own for one test, removed at the end.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rusterm-ci-runs-{}-{number}-{name}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=test", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false", "-c", "gc.auto=0"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", text(&output));
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

// ---- the files of a pull request ----

/// A repository with a `main` and a pull request that begins there.
struct Repo {
    dir: Scratch,
    base: String,
}

const START: [&str; 7] = [
    "README.md",
    "design/profiles.md",
    "docs/agent-context.md",
    "docs/hive.md",
    "docs/rename.md",
    "src/lib.rs",
    "src/long.rs",
];

impl Repo {
    fn new() -> Self {
        let dir = Scratch::new("files");
        git(&dir.0, &["init", "-q", "-b", "main"]);
        let mut repo = Self {
            dir,
            base: String::new(),
        };
        for file in START {
            repo.write(file, &format!("{file}\n").repeat(30));
        }
        repo.base = repo.commit("start");
        git(&repo.dir.0, &["switch", "-q", "-c", "work"]);
        repo
    }

    fn path(&self) -> &Path {
        &self.dir.0
    }

    fn write(&self, file: &str, body: &str) {
        let path = self.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn commit(&self, message: &str) -> String {
        git(self.path(), &["add", "-A"]);
        git(
            self.path(),
            &["commit", "-q", "--allow-empty", "-m", message],
        );
        self.head()
    }

    fn head(&self) -> String {
        git(self.path(), &["rev-parse", "HEAD"])
    }

    /// The answer for a pull request of the current commit into `main`.
    fn answer(&self) -> String {
        self.answer_with(&[])
    }

    fn answer_with(&self, changed: &[(&str, &str)]) -> String {
        let head = self.head();
        // The files as GitHub merges them.
        let tree = git(
            self.path(),
            &[
                "merge-tree",
                "--write-tree",
                "--allow-unrelated-histories",
                &self.base,
                &head,
            ],
        );
        self.at_merge(&tree, &[&self.base, &head], || {
            answer(self.path(), &head, changed)
        })
    }

    /// Runs `what` while a commit with these files and parents is checked out, as
    /// GitHub checks out the merge of a pull request with its base.
    fn at_merge<T>(&self, tree: &str, parents: &[&str], what: impl FnOnce() -> T) -> T {
        let mut args = vec!["commit-tree", tree, "-m", "merge"];
        for parent in parents {
            args.extend(["-p", parent]);
        }
        let merge = git(self.path(), &args);
        let branch = git(self.path(), &["symbolic-ref", "HEAD"]);
        git(self.path(), &["update-ref", "--no-deref", "HEAD", &merge]);
        let result = what();
        git(self.path(), &["symbolic-ref", "HEAD", &branch]);
        result
    }
}

/// Runs `scripts/ci-files.sh` in `dir`. It must not fail: it says "no" when it
/// cannot know, so that everything runs.
fn answer(dir: &Path, head: &str, changed: &[(&str, &str)]) -> String {
    let output = Command::new("/bin/bash")
        .arg(root().join("scripts/ci-files.sh"))
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CEILING_DIRECTORIES", std::env::temp_dir())
        .env("EVENT", "pull_request")
        .env("BASE_REF", "main")
        .env("HEAD_SHA", head)
        .envs(changed.iter().copied())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    // One line and nothing else: it goes into the outputs of the job.
    match String::from_utf8(output.stdout).unwrap().as_str() {
        "documents=yes\n" => "yes".to_owned(),
        "documents=no\n" => "no".to_owned(),
        other => panic!("not an answer: {other:?}"),
    }
}

#[test]
fn a_change_in_docs_and_design_is_only_documents() {
    let repo = Repo::new();
    repo.write("docs/hive.md", "new\n");
    repo.write("docs/more/new page.md", "new\n");
    repo.write("design/v9.9.9/Main.dc.html", "new\n");
    repo.commit("documents");
    assert_eq!(repo.answer(), "yes");
    fs::remove_file(repo.path().join("docs/hive.md")).unwrap();
    repo.commit("one is deleted");
    assert_eq!(repo.answer(), "yes");
    git(
        repo.path(),
        &["mv", "design/profiles.md", "docs/profiles.md"],
    );
    repo.commit("one moves");
    assert_eq!(repo.answer(), "yes");
}

#[test]
fn one_other_file_and_everything_runs() {
    let repo = Repo::new();
    for file in [
        "src/lib.rs",
        "src/docs/new.md",
        "README.md",
        "AGENTS.md",
        "docs",
        "docs.md",
        "documents/a.md",
        "my-docs/a.md",
        "designs/a.md",
        ".github/workflows/ci.yml",
        "plugin/docs/a.md",
        // The files that the code or a test reads.
        "docs/agent-context.md",
        "docs/agent-guide.md",
        "docs/agent-pipeline.md",
        "docs/rename.md",
        // It changes how git writes the files beside it.
        "docs/.gitattributes",
        "docs/.hidden/a.md",
        // Unusual names: no guess.
        "docs/a\nb.md",
        "docs/\"a\".md",
        "docs/\u{e9}.md",
        "docs/$(a).md",
        "docs/-a.md",
    ] {
        git(repo.path(), &["reset", "-q", "--hard", &repo.base]);
        repo.write("docs/new.md", "new\n");
        if file == "docs" {
            fs::remove_dir_all(repo.path().join("docs")).unwrap();
        }
        repo.write(file, "changed\n");
        repo.commit("a document and more");
        assert_eq!(repo.answer(), "no", "{file:?}");
    }
}

/// A link can lead to the code, and what reads all files may stop at a link to a
/// folder or at a submodule. Only regular files are documents.
#[test]
fn a_link_and_a_submodule_are_no_documents() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let mut repo = Repo::new();
    let page = repo.path().join("docs/hive.md");
    let link = repo.path().join("docs/link");

    for target in ["../src", "hive.md", "nowhere"] {
        git(repo.path(), &["reset", "-q", "--hard", &repo.base]);
        symlink(target, &link).unwrap();
        repo.commit("a link");
        assert_eq!(repo.answer(), "no", "{target}");
    }

    git(repo.path(), &["reset", "-q", "--hard", &repo.base]);
    fs::remove_file(&page).unwrap();
    symlink("../src/lib.rs", &page).unwrap();
    let linked = repo.commit("a document becomes a link");
    assert_eq!(repo.answer(), "no");
    // And back: one side is a link.
    let start = std::mem::replace(&mut repo.base, linked);
    fs::remove_file(&page).unwrap();
    repo.write("docs/hive.md", "a page again\n");
    repo.commit("the link becomes a document");
    assert_eq!(repo.answer(), "no");
    repo.base = start;

    git(repo.path(), &["reset", "-q", "--hard", &repo.base]);
    let entry = format!("160000,{},docs/other", repo.base);
    git(
        repo.path(),
        &["update-index", "--add", "--cacheinfo", &entry],
    );
    git(repo.path(), &["commit", "-q", "-m", "a submodule"]);
    assert_eq!(repo.answer(), "no", "a submodule");

    // A page that can be executed is still a regular file.
    git(repo.path(), &["reset", "-q", "--hard", &repo.base]);
    fs::set_permissions(&page, fs::Permissions::from_mode(0o755)).unwrap();
    repo.commit("another mode");
    assert_eq!(repo.answer(), "yes");
}

/// The branch changes a document that `main` has moved into the code. Git
/// follows the move, so the merge changes the code.
#[test]
fn a_document_that_main_has_moved_into_the_code_counts() {
    for (to, wanted) in [
        ("src/hive.md", "no"),
        ("docs/agent-guide.md", "no"),
        ("docs/bees.md", "yes"),
    ] {
        let mut repo = Repo::new();
        let page = fs::read_to_string(repo.path().join("docs/hive.md")).unwrap();
        repo.write("docs/hive.md", &format!("{page}one more line\n"));
        repo.commit("a document");
        assert_eq!(repo.answer(), "yes");
        git(repo.path(), &["switch", "-q", "main"]);
        git(repo.path(), &["mv", "docs/hive.md", to]);
        repo.base = repo.commit("main moves it");
        git(repo.path(), &["switch", "-q", "work"]);
        assert_eq!(repo.answer(), wanted, "{to}");
    }
}

/// `main` already has the change of the code that the branch makes. The merge
/// then changes only a document, but the pull request does not.
#[test]
fn a_change_of_the_code_that_main_has_already_counts() {
    let mut repo = Repo::new();
    repo.write("docs/hive.md", "new\n");
    repo.write("src/lib.rs", "the same change\n");
    repo.commit("a document and code");
    git(repo.path(), &["switch", "-q", "main"]);
    repo.write("src/lib.rs", "the same change\n");
    repo.base = repo.commit("the code alone");
    git(repo.path(), &["switch", "-q", "work"]);
    let merged = git(repo.path(), &["merge-tree", "--write-tree", "main", "work"]);
    let changed = git(repo.path(), &["diff", "--name-only", "main", &merged]);
    assert_eq!(changed, "docs/hive.md");
    assert_eq!(repo.answer(), "no");
}

/// On macOS both names are one file, so this replaces what the code reads.
#[test]
fn a_name_that_differs_only_in_case_is_the_file_that_the_code_reads() {
    let repo = Repo::new();
    // The file system of the test may not know two such names, git does.
    let body = repo.path().join("body");
    fs::write(&body, "other\n").unwrap();
    let blob = git(
        repo.path(),
        &["hash-object", "-w", "--", body.to_str().unwrap()],
    );
    let entry = format!("100644,{blob},docs/Agent-Context.md");
    git(
        repo.path(),
        &["update-index", "--add", "--cacheinfo", &entry],
    );
    git(repo.path(), &["commit", "-q", "-m", "case"]);
    let tree = git(repo.path(), &["ls-tree", "-r", "--name-only", "HEAD"]);
    assert!(tree.contains("docs/Agent-Context.md"), "{tree}");
    assert_eq!(repo.answer(), "no");
}

#[test]
fn a_file_that_moves_counts_in_both_places() {
    for (from, to) in [
        ("src/long.rs", "docs/long.md"),
        ("docs/hive.md", "src/hive.md"),
        ("docs/rename.md", "docs/renamed.md"),
        ("docs/hive.md", "hive.md"),
    ] {
        let repo = Repo::new();
        git(repo.path(), &["config", "diff.renames", "copies"]);
        git(repo.path(), &["mv", from, to]);
        repo.commit("a move");
        assert_eq!(repo.answer(), "no", "{from} -> {to}");
    }
}

#[test]
fn a_deleted_file_counts() {
    for file in ["src/lib.rs", "docs/agent-context.md"] {
        let repo = Repo::new();
        fs::remove_file(repo.path().join(file)).unwrap();
        repo.write("docs/hive.md", "new\n");
        repo.commit("a deletion");
        assert_eq!(repo.answer(), "no", "{file}");
    }
}

#[test]
fn many_files_are_all_looked_at() {
    let repo = Repo::new();
    for number in 0..4000 {
        repo.write(&format!("docs/many/page-{number}.md"), "new\n");
    }
    repo.commit("many documents");
    assert_eq!(repo.answer(), "yes");
    repo.write("src/z.rs", "new\n");
    repo.commit("the last one is code");
    assert_eq!(repo.answer(), "no");
}

#[test]
fn what_changed_on_main_meanwhile_does_not_count() {
    let mut repo = Repo::new();
    repo.write("docs/hive.md", "new\n");
    repo.commit("a document");
    git(repo.path(), &["switch", "-q", "main"]);
    repo.write("src/lib.rs", "main goes on\n");
    repo.base = repo.commit("main goes on");
    git(repo.path(), &["switch", "-q", "work"]);
    assert_eq!(repo.answer(), "yes");
    // Nor does it when the branch takes it over.
    git(repo.path(), &["merge", "-q", "--no-edit", "main"]);
    assert_eq!(repo.answer(), "yes");
    // But a change in that merge does.
    repo.write("src/lib.rs", "changed in the merge\n");
    git(repo.path(), &["add", "-A"]);
    git(repo.path(), &["commit", "-q", "--amend", "--no-edit"]);
    assert_eq!(repo.answer(), "no");
}

#[test]
fn a_doubt_means_that_everything_runs() {
    let repo = Repo::new();
    assert_eq!(repo.answer(), "no", "no commit at all");
    repo.commit("empty");
    assert_eq!(repo.answer(), "no", "no changed file");
    repo.write("docs/hive.md", "new\n");
    repo.commit("a document");
    assert_eq!(repo.answer(), "yes");

    let unknown = "0123456789012345678901234567890123456789";
    let head = repo.head();
    for (name, value) in [
        ("HEAD_SHA", ""),
        ("HEAD_SHA", unknown),
        ("HEAD_SHA", &head[..12]),
        ("HEAD_SHA", "HEAD^2"),
        ("HEAD_SHA", "--help"),
        // The base in the place of the pull request.
        ("HEAD_SHA", &repo.base),
        // Only a pull request into `main`. Any other base can change to `main`
        // later, and the result of the check stays with the commit.
        ("BASE_REF", ""),
        ("BASE_REF", "feat/other"),
        ("BASE_REF", "main2"),
        ("BASE_REF", "refs/heads/main"),
        // A run on `main` and a run by hand always test everything.
        ("EVENT", ""),
        ("EVENT", "push"),
        ("EVENT", "workflow_dispatch"),
        ("EVENT", "pull_request_target"),
        // No git at all.
        ("PATH", "/nowhere"),
    ] {
        assert_eq!(repo.answer_with(&[(name, value)]), "no", "{name}={value}");
    }
    // What is checked out is not the merge of this pull request.
    for parents in [
        &[head.as_str()][..],
        &[&repo.base],
        &[&head, &repo.base],
        &[&repo.base, &head, unknown_parent(&repo).as_str()],
    ] {
        let said = repo.at_merge("HEAD^{tree}", parents, || answer(repo.path(), &head, &[]));
        assert_eq!(said, "no", "{parents:?}");
    }
    assert_eq!(answer(repo.path(), &head, &[]), "no", "the head itself");
    let nowhere = Scratch::new("no-repo");
    assert_eq!(answer(&nowhere.0, &head, &[]), "no");
}

/// A third commit, for a merge that has one parent too many.
fn unknown_parent(repo: &Repo) -> String {
    git(
        repo.path(),
        &["commit-tree", "HEAD^{tree}", "-m", "a third one"],
    )
}

/// The branch took `main` over and dropped its change. Compared with an older
/// `main` only a document changes, but the merge would take the change of
/// `main` back. So the base is the one of the merge, and not one that the event
/// names: that can be older.
#[test]
fn a_change_of_main_that_the_branch_drops_counts() {
    let mut repo = Repo::new();
    git(repo.path(), &["switch", "-q", "main"]);
    repo.write("src/lib.rs", "main goes on\n");
    let old = std::mem::take(&mut repo.base);
    repo.base = repo.commit("main goes on");
    git(repo.path(), &["switch", "-q", "work"]);
    git(
        repo.path(),
        &["merge", "-q", "--no-edit", "-s", "ours", "main"],
    );
    repo.write("docs/hive.md", "new\n");
    repo.commit("a document");
    assert_eq!(repo.answer(), "no");
    assert_eq!(repo.answer_with(&[("BASE_SHA", &old)]), "no");
}

#[test]
fn no_or_two_merge_bases_mean_that_everything_runs() {
    let repo = Repo::new();
    git(repo.path(), &["switch", "-q", "--orphan", "alone"]);
    repo.write("docs/alone.md", "new\n");
    repo.commit("no common commit");
    assert_eq!(repo.answer(), "no");

    // Two branches that each took over the other: two merge bases.
    let mut repo = Repo::new();
    repo.write("docs/one.md", "new\n");
    let ours = repo.commit("ours");
    git(repo.path(), &["switch", "-q", "main"]);
    repo.write("docs/two.md", "new\n");
    let theirs = repo.commit("theirs");
    git(repo.path(), &["merge", "-q", "--no-edit", &ours]);
    repo.base = repo.head();
    git(repo.path(), &["switch", "-q", "work"]);
    git(repo.path(), &["merge", "-q", "--no-edit", &theirs]);
    repo.write("docs/three.md", "new\n");
    repo.commit("go on");
    let bases = git(repo.path(), &["merge-base", "--all", &repo.base, "HEAD"]);
    assert_eq!(bases.lines().count(), 2, "{bases}");
    assert_eq!(repo.answer(), "no");
}

#[test]
fn a_checkout_without_the_history_means_that_everything_runs() {
    let mut repo = Repo::new();
    repo.write("docs/hive.md", "new\n");
    let head = repo.commit("a document");
    git(repo.path(), &["switch", "-q", "main"]);
    repo.base = repo.commit("main goes on");
    git(repo.path(), &["switch", "-q", "work"]);
    assert_eq!(repo.answer(), "yes");
    git(
        repo.path(),
        &["merge", "-q", "--no-edit", "--no-ff", "main"],
    );
    let copy = Scratch::new("shallow");
    let from = format!("file://{}", repo.path().display());
    git(
        &copy.0,
        &[
            "clone",
            "-q",
            "--depth",
            "2",
            "--no-single-branch",
            &from,
            ".",
        ],
    );
    // The two parents are there, and what they have in common is not.
    let parents = git(&copy.0, &["rev-list", "--parents", "-n1", "HEAD"]);
    assert!(parents.ends_with(&format!(" {head} {}", repo.base)));
    let merge = git(
        &copy.0,
        &[
            "commit-tree",
            "HEAD^{tree}",
            "-m",
            "merge",
            "-p",
            &repo.base,
            "-p",
            &head,
        ],
    );
    git(&copy.0, &["update-ref", "--no-deref", "HEAD", &merge]);
    assert_eq!(answer(&copy.0, &head, &[]), "no");
}

// ---- the documents that the code reads ----

/// The documents that count as code, from the script itself.
fn read_by_code() -> BTreeSet<String> {
    let output = Command::new("/bin/bash")
        .arg(root().join("scripts/ci-files.sh"))
        .arg("--read-by-code")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Lines of the code that name `docs` or `design` and read no document of this
/// repository: the file and a part of the line. Add a line here only when that
/// is so. For a document that is read, extend the list in `scripts/ci-files.sh`.
const READS_NO_DOCUMENT: &[(&str, &str)] = &[
    (
        ".github/workflows/ci.yml",
        "name: \"linux: fmt, names, docs\"",
    ),
    ("scripts/licenses.py", "Rusterm.app (docs/bundled-rush.md)"),
    ("src/discover.rs", "create_dir_all(root.join(\"docs\"))"),
    ("src/discover.rs", "\"repo/feat/docs\""),
    ("src/lib.rs", "(\"/repos/main/docs\", \"docs\"),"),
    ("src/links.rs", "https://example.com/docs/"),
    ("src/sample.rs", "~/dev/design-system/docs"),
    ("src/update_cli.rs", "the steps in docs/rush-upgrade.md."),
    ("tests/control.rs", "main.join(\"docs\")"),
    ("tests/control.rs", "(&inside, \"docs\", \"alongside\")"),
    ("tests/profile_roles.rs", "\"needs design\""),
    ("tests/workspace.rs", "create_dir(picked.join(\"docs\"))"),
    ("tests/workspace.rs", "{expected_folder}/docs"),
];

/// Files that name many documents and are not searched.
const NOT_SEARCHED: [&str; 5] = [
    // The list itself.
    "scripts/ci-files.sh",
    "tests/ci_runs.rs",
    // It reads every document, and so it runs for each change
    // (`scripts/ci-names.sh`).
    "tests/names.rs",
    // It checks docs/README.md and links/anchors (`scripts/ci-docs.sh`).
    "scripts/ci-docs.sh",
    "tests/docs_index.rs",
];

/// The paths in `line` that begin with the folder `docs` or `design`, also
/// inside a longer path. The name of the folder alone is one too.
fn documents_in(line: &str) -> Vec<String> {
    let part = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
    let mut found = Vec::new();
    for folder in ["docs", "design"] {
        for (at, _) in line.match_indices(folder) {
            let rest = &line[at + folder.len()..];
            let whole = !line[..at].ends_with(part)
                && (rest.is_empty() || rest.starts_with(['/', '"', '\'', '`', ')']));
            if whole {
                let path: String = line[at..]
                    .chars()
                    .take_while(|&c| part(c) || c == '/')
                    .collect();
                found.push(path.trim_end_matches('.').to_owned());
            }
        }
    }
    found
}

/// Each line that names a document, in every tracked file that is no document
/// itself, so that a new folder is not left out. Whole-line comments do not count.
fn lines_that_name_a_document() -> Vec<(String, usize, String)> {
    let files = git(root(), &["ls-files"]);
    let mut found = Vec::new();
    for file in files.lines() {
        let document =
            file.starts_with("docs/") || file.starts_with("design/") || file.ends_with(".md");
        if document || NOT_SEARCHED.contains(&file) {
            continue;
        }
        let Ok(text) = fs::read_to_string(root().join(file)) else {
            continue;
        };
        for (at, line) in text.lines().enumerate() {
            let line = line.trim();
            let comment = if file.ends_with(".rs") { "//" } else { "#" };
            if !line.starts_with(comment) && !documents_in(line).is_empty() {
                found.push((file.to_owned(), at + 1, line.to_owned()));
            }
        }
    }
    found
}

#[test]
fn the_search_finds_a_document_in_a_line() {
    for (line, wanted) in [
        ("include_str!(\"../docs/a-b.md\")", "docs/a-b.md"),
        ("root.join(\"docs\").join(name)", "docs"),
        ("for file in docs/*.md", "docs/"),
        ("cat \"$root/docs/$name\"", "docs/"),
        ("read_dir('design')", "design"),
        (
            "root.join(\"design/v1/canvas.json\")",
            "design/v1/canvas.json",
        ),
    ] {
        assert_eq!(documents_in(line), [wanted], "{line}");
    }
    for line in ["let design = 1;", "\"checkout-docs/\"", "\"docs-2/a\""] {
        assert!(documents_in(line).is_empty(), "{line}");
    }
}

#[test]
fn every_document_that_the_code_reads_counts_as_code() {
    let list = read_by_code();
    let mut used: BTreeMap<&(&str, &str), u32> =
        READS_NO_DOCUMENT.iter().map(|entry| (entry, 0)).collect();
    let mut named = BTreeSet::new();
    let mut wrong = Vec::new();
    for (file, at, line) in lines_that_name_a_document() {
        let mut rest = line.clone();
        for entry in READS_NO_DOCUMENT {
            if entry.0 == file && rest.contains(entry.1) {
                rest = rest.replace(entry.1, "");
                *used.get_mut(entry).unwrap() += 1;
            }
        }
        for document in documents_in(&rest) {
            if list.contains(&document) {
                named.insert(document);
            } else {
                wrong.push(format!("{file}:{at}: {document}: {line}"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "These lines name a document. If the code or a test reads it, add it to \
         the list in scripts/ci-files.sh, so that a change of it runs the tests. \
         If not, add the line to READS_NO_DOCUMENT.\n{}",
        wrong.join("\n")
    );
    let unused: Vec<_> = used.iter().filter(|(_, &times)| times == 0).collect();
    assert!(unused.is_empty(), "no such line any more: {unused:?}");
    assert_eq!(named, list, "the list has a document that no code reads");
    for document in &list {
        assert!(root().join(document).is_file(), "{document}");
    }
}

// ---- a run on main whose content a pull request has tested ----

/// A `gh` that answers `gh api <path>` from a file of the test, and fails for a
/// path that has none, as for an error of GitHub.
const FAKE_GH: &str = r##"#!/bin/bash
[[ $# == 2 && "$1" == api ]] || exit 2
name="${2//[^A-Za-z0-9]/_}"
echo "$2" >> "$FAKE_GH/asked"
cat "$FAKE_GH/$name" 2>/dev/null
"##;

const PR_HEAD: &str = "1111111111111111111111111111111111111111";
const HERE: &str = "o/r";

/// A push to `main` with one commit, and what GitHub says about it.
struct Pushed {
    repo: Repo,
    gh: Scratch,
    before: String,
    sha: String,
}

/// What the script reads, as GitHub would say it when all is well.
struct Said {
    pulls: serde_json::Value,
    artifacts: serde_json::Value,
    run: serde_json::Value,
    jobs: serde_json::Value,
}

impl Pushed {
    fn new(changed: &str) -> Self {
        let repo = Repo::new();
        git(repo.path(), &["switch", "-q", "main"]);
        let before = repo.head();
        repo.write(changed, "new\n");
        let sha = repo.commit("the merge");
        let gh = Scratch::new("gh");
        let tool = gh.0.join("gh");
        fs::write(&tool, FAKE_GH).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            repo,
            gh,
            before,
            sha,
        }
    }

    fn good(&self) -> Said {
        let job = |name: &str| serde_json::json!({"name": name, "conclusion": "success"});
        Said {
            pulls: serde_json::json!([{
                "merged_at": "2026-12-28T00:00:00Z",
                "merge_commit_sha": self.sha,
                "base": {"ref": "main"},
                "head": {"sha": PR_HEAD, "repo": {"full_name": HERE}},
            }]),
            artifacts: serde_json::json!({"artifacts": [{
                "expired": false,
                "workflow_run": {"id": 77, "head_sha": PR_HEAD},
            }]}),
            run: serde_json::json!({
                "path": ".github/workflows/ci.yml",
                "event": "pull_request",
                "head_sha": PR_HEAD,
                "head_repository": {"full_name": HERE},
            }),
            jobs: serde_json::json!({"jobs": [
                job("lint: clippy"),
                job("test: workspace (1 of 2)"),
                job("test: workspace (2 of 2)"),
                job("gate"),
            ]}),
        }
    }

    /// The run that `main` relies on, or nothing: then everything runs.
    fn answer(&self, said: &Said, changed: &[(&str, &str)]) -> String {
        let tree = git(self.repo.path(), &["rev-parse", "HEAD^{tree}"]);
        for (path, value) in [
            (
                format!("repos/{HERE}/commits/{}/pulls", self.sha),
                &said.pulls,
            ),
            (
                format!("repos/{HERE}/actions/artifacts?name=tested-tree-{tree}&per_page=100"),
                &said.artifacts,
            ),
            (format!("repos/{HERE}/actions/runs/77"), &said.run),
            (
                format!("repos/{HERE}/actions/runs/77/jobs?per_page=100"),
                &said.jobs,
            ),
        ] {
            let name: String = path
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            let file = self.gh.0.join(name);
            if value.is_null() {
                let _ = fs::remove_file(file);
            } else {
                fs::write(file, value.to_string()).unwrap();
            }
        }
        let path = format!(
            "{}:{}",
            self.gh.0.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let output = Command::new("/bin/bash")
            .arg(root().join("scripts/ci-tested.sh"))
            .current_dir(self.repo.path())
            .env("PATH", path)
            .env("FAKE_GH", &self.gh.0)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("EVENT", "push")
            .env("REPO", HERE)
            .env("SHA", &self.sha)
            .env("BEFORE", &self.before)
            .envs(changed.iter().copied())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", text(&output));
        let out = String::from_utf8(output.stdout).unwrap();
        let why = String::from_utf8_lossy(&output.stderr);
        let run = out
            .strip_prefix("tested=")
            .and_then(|rest| rest.strip_suffix('\n'))
            .unwrap_or_else(|| panic!("not an answer: {out:?}"));
        assert!(!why.trim().is_empty(), "the log has no reason");
        run.to_owned()
    }
}

#[test]
fn main_relies_on_the_run_that_tested_the_same_content() {
    let pushed = Pushed::new("src/lib.rs");
    assert_eq!(pushed.answer(&pushed.good(), &[]), "77");
}

#[test]
fn any_doubt_about_the_pull_request_or_its_run_runs_everything() {
    let pushed = Pushed::new("src/lib.rs");
    type Change = fn(&mut Said);
    let changes: [(&str, Change); 20] = [
        ("GitHub does not answer: pulls", |s| {
            s.pulls = serde_json::Value::Null
        }),
        ("no pull request", |s| s.pulls = serde_json::json!([])),
        ("not merged", |s| {
            s.pulls[0]["merged_at"] = serde_json::Value::Null
        }),
        ("another merge", |s| {
            s.pulls[0]["merge_commit_sha"] = "2".repeat(40).into()
        }),
        ("not into main", |s| {
            s.pulls[0]["base"]["ref"] = "other".into()
        }),
        ("a fork", |s| {
            s.pulls[0]["head"]["repo"]["full_name"] = "f/r".into()
        }),
        ("no answer: artifacts", |s| {
            s.artifacts = serde_json::Value::Null
        }),
        ("no run with this tree", |s| {
            s.artifacts["artifacts"] = serde_json::json!([])
        }),
        ("an old record", |s| {
            s.artifacts["artifacts"][0]["expired"] = true.into()
        }),
        ("a run of another head", |s| {
            s.artifacts["artifacts"][0]["workflow_run"]["head_sha"] = "3".repeat(40).into()
        }),
        ("no answer: run", |s| s.run = serde_json::Value::Null),
        ("another workflow", |s| {
            s.run["path"] = ".github/workflows/x.yml".into()
        }),
        ("a run by hand", |s| {
            s.run["event"] = "workflow_dispatch".into()
        }),
        ("a run of a fork", |s| {
            s.run["head_repository"]["full_name"] = "f/r".into()
        }),
        ("no answer: jobs", |s| s.jobs = serde_json::Value::Null),
        ("clippy skipped", |s| {
            s.jobs["jobs"][0]["conclusion"] = "skipped".into()
        }),
        ("a part failed", |s| {
            s.jobs["jobs"][1]["conclusion"] = "failure".into()
        }),
        ("a part is missing", |s| {
            s.jobs["jobs"].as_array_mut().unwrap().remove(2);
        }),
        ("the run of a draft", |s| {
            s.jobs["jobs"][3]["name"] = "gate (draft)".into()
        }),
        ("gate not done", |s| {
            s.jobs["jobs"][3]["conclusion"] = serde_json::Value::Null
        }),
    ];
    for (what, change) in changes {
        let mut said = pushed.good();
        change(&mut said);
        assert_eq!(pushed.answer(&said, &[]), "", "{what}");
    }
}

#[test]
fn only_a_push_that_leaves_the_build_cache_as_it_is_may_be_skipped() {
    let pushed = Pushed::new("src/lib.rs");
    let good = pushed.good();
    let unknown = "4".repeat(40);
    for (name, value) in [
        ("EVENT", "pull_request"),
        ("EVENT", "workflow_dispatch"),
        ("REPO", ""),
        ("SHA", unknown.as_str()),
        ("BEFORE", ""),
        ("BEFORE", unknown.as_str()),
        ("BEFORE", "0000000000000000000000000000000000000000"),
    ] {
        assert_eq!(pushed.answer(&good, &[(name, value)]), "", "{name}={value}");
    }
    for file in [
        "Cargo.lock",
        "Cargo.toml",
        "rust-toolchain.toml",
        ".cargo/config.toml",
        ".github/workflows/ci.yml",
    ] {
        let pushed = Pushed::new(file);
        assert_eq!(pushed.answer(&pushed.good(), &[]), "", "{file}");
    }
}

/// The record is only a help for later: without one, `main` tests again.
#[test]
fn without_a_record_everything_runs() {
    let pushed = Pushed::new("src/lib.rs");
    let mut said = pushed.good();
    said.artifacts = serde_json::json!({"total_count": 0, "artifacts": []});
    assert_eq!(pushed.answer(&said, &[]), "");
}

/// So a record that cannot be uploaded makes neither `files` nor `gate` red:
/// it has a job of its own, which no job waits for.
#[test]
fn a_record_that_fails_stops_nothing() {
    let all = workflow("ci.yml");
    let record = job(&all, "record");
    for line in [
        "    if: github.event_name == 'pull_request' && !github.event.pull_request.draft\n",
        "    runs-on: ubuntu-latest\n",
        "          name: tested-tree-${{ steps.tree.outputs.tree }}\n",
        "          overwrite: true\n",
        "        if: failure()\n",
        "        run: echo \"no record, so main tests this content again\"\n",
    ] {
        assert!(record.contains(line), "{line}");
    }
    for line in all.lines().filter(|line| line.starts_with("    needs:")) {
        assert!(!line.contains("record"), "{line}");
    }
    assert!(!job(&all, "files").contains("upload-artifact"));
}

/// The record is made where the run checks out, and the skip needs both the
/// record and the jobs of that run.
#[test]
fn the_workflow_records_the_tested_tree_and_asks_for_it_on_main() {
    let all = workflow("ci.yml");
    let files = job(&all, "files");
    for line in [
        "      tested: ${{ steps.tested.outputs.tested }}\n",
        "    permissions:\n      contents: read\n      actions: read\n      pull-requests: read\n",
        "        id: tested\n",
        "          BEFORE: ${{ github.event.before }}\n",
        "        run: ./scripts/ci-tested.sh >> \"$GITHUB_OUTPUT\"\n",
    ] {
        assert!(files.contains(line), "{line}");
    }
    let gate = job(&all, "gate");
    assert!(gate.contains("          TESTED: ${{ needs.files.outputs.tested }}\n"));
    // The names that the script looks for are the names of the jobs.
    let script = fs::read_to_string(root().join("scripts/ci-tested.sh")).unwrap();
    assert!(job(&all, "lint").contains("    name: \"lint: clippy\"\n"));
    assert!(job(&all, "test-workspace")
        .contains("    name: \"test: workspace (${{ matrix.part }} of 2)\"\n"));
    for name in [
        "lint: clippy",
        "test: workspace (1 of 2)",
        "test: workspace (2 of 2)",
    ] {
        assert!(script.contains(name), "{name}");
    }
}

/// `dmg` starts for the scripts that it uses, and not for those of CI.
#[test]
fn every_script_of_the_dmg_starts_its_workflow() {
    let all = workflow("dmg.yml");
    let paths: BTreeSet<&str> = all
        .lines()
        .filter_map(|line| line.strip_prefix("      - scripts/"))
        .collect();
    assert!(!paths.iter().any(|path| path.contains('*')), "{paths:?}");
    // Each script that the workflow calls, and each that those call or read.
    let scripts: Vec<String> = fs::read_dir(root().join("scripts"))
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    let named = |text: &str| -> Vec<String> {
        let code = text.lines().filter(|line| {
            let line = line.trim_start();
            !line.starts_with('#') && !line.starts_with("echo")
        });
        code.flat_map(|line| {
            scripts.iter().filter(move |name| {
                [
                    "./scripts/",
                    "$SCRIPT_DIR/",
                    "$root/scripts/",
                    "$(dirname \"$0\")/",
                ]
                .iter()
                .any(|from| line.contains(&format!("{from}{name}")))
            })
        })
        .cloned()
        .collect()
    };
    let mut used: BTreeSet<String> = BTreeSet::new();
    let mut next = named(&all);
    while let Some(name) = next.pop() {
        if used.insert(name.clone()) {
            let path = root().join("scripts").join(&name);
            next.extend(named(&fs::read_to_string(path).unwrap_or_default()));
        }
    }
    assert!(used.len() >= 9, "{used:?}");
    let used: BTreeSet<&str> = used.iter().map(String::as_str).collect();
    assert_eq!(paths, used);
}

// ---- the gate ----

const EVENTS: [&str; 4] = ["pull_request", "push", "workflow_dispatch", ""];
const DRAFTS: [&str; 3] = ["true", "false", ""];
const ANSWERS: [&str; 4] = ["yes", "no", "", "Yes"];
const RESULTS: [&str; 5] = ["success", "failure", "cancelled", "skipped", ""];

/// The rule of docs/ci.md, written a second time on purpose.
fn should_pass(facts: [&str; 8]) -> bool {
    let [event, draft, documents, linux, files, lint, tests, tested] = facts;
    if linux != "success" || files != "success" {
        return false;
    }
    let ran = lint == "success" && tests == "success";
    let good = |result: &str| result == "success" || result == "skipped";
    let may_skip = event == "pull_request" && (draft == "true" || documents == "yes")
        || event == "push" && !tested.is_empty();
    ran || (may_skip && good(lint) && good(tests))
}

#[test]
fn the_gate_is_right_for_every_combination() {
    // All in one shell: a process for each of the 30000 would take minutes.
    let quoted = |values: &[&str]| {
        let all: Vec<_> = values.iter().map(|value| format!("'{value}'")).collect();
        all.join(" ")
    };
    let results = quoted(&RESULTS);
    let script = format!(
        "source \"$1\" || exit 9
        for EVENT in {}; do for DRAFT in {}; do for DOCUMENTS in {}; do
        for LINUX in {results}; do for FILES in {results}; do
        for LINT in {results}; do for TESTS in {results}; do for TESTED in '' 77; do
            if gate_passes; then word=pass; else word=fail; fi
            echo \"$EVENT,$DRAFT,$DOCUMENTS,$LINUX,$FILES,$LINT,$TESTS,$TESTED,$word\"
        done; done; done; done; done; done; done; done",
        quoted(&EVENTS),
        quoted(&DRAFTS),
        quoted(&ANSWERS),
    );
    let output = Command::new("/bin/bash")
        .args(["-c", &script, "test"])
        .arg(root().join("scripts/ci-gate.sh"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let mut seen = 0;
    let mut passed = 0;
    for line in String::from_utf8(output.stdout).unwrap().lines() {
        let parts: Vec<&str> = line.split(',').collect();
        let facts: [&str; 8] = parts[..8].try_into().unwrap();
        let wanted = if should_pass(facts) { "pass" } else { "fail" };
        assert_eq!(parts[8], wanted, "{facts:?}");
        seen += 1;
        passed += u32::from(wanted == "pass");
    }
    assert_eq!(seen, 4 * 3 * 4 * 5 * 5 * 5 * 5 * 2);
    // Everything succeeded: 4 * 3 * 4. A draft with each answer: 3 more ways of
    // skipping. No draft (`false` or no value) and "yes": the same 3.
    // All of that for both values of TESTED, and a push that relies on a run:
    // 3 * 4 ways of the other facts, with the same 3 more ways of skipping.
    assert_eq!(passed, 2 * (48 + 4 * 3 + 2 * 3) + 3 * 4 * 3);
}

/// The script as the workflow starts it.
fn gate(facts: &[(&str, &str)]) -> Output {
    let mut command = Command::new(root().join("scripts/ci-gate.sh"));
    for name in [
        "EVENT",
        "DRAFT",
        "DOCUMENTS",
        "LINUX",
        "FILES",
        "LINT",
        "TESTS",
        "TESTED",
    ] {
        command.env_remove(name);
    }
    command.envs(facts.iter().copied()).output().unwrap()
}

#[test]
fn the_gate_fails_by_its_exit_code_and_says_every_result() {
    let good = [
        ("EVENT", "pull_request"),
        ("DRAFT", "false"),
        ("DOCUMENTS", "no"),
        ("LINUX", "success"),
        ("FILES", "success"),
        ("LINT", "success"),
        ("TESTS", "success"),
    ];
    let output = gate(&good);
    assert!(output.status.success(), "{}", text(&output));
    for (name, value) in [
        ("LINUX", "failure"),
        ("FILES", "failure"),
        ("LINT", "skipped"),
        ("TESTS", "cancelled"),
        ("TESTS", "skipped"),
    ] {
        let mut facts = good.to_vec();
        facts.push((name, value));
        let output = gate(&facts);
        assert!(!output.status.success(), "{name}={value}");
        assert!(text(&output).contains(value), "{}", text(&output));
    }
    // Nothing is known: the names in the workflow and here do not agree.
    assert!(!gate(&[]).status.success());
}

// ---- the search for the old name ----

/// The search runs without Cargo and without the crate, and finds the old name
/// in a document.
#[test]
fn the_old_name_in_a_document_is_found_without_the_crate() {
    let copy = Scratch::new("names");
    let files = git(root(), &["ls-files", "-z"]);
    for file in files.split_terminator('\0') {
        let to = copy.0.join(file);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::copy(root().join(file), to).unwrap();
    }
    git(&copy.0, &["init", "-q", "-b", "main"]);
    git(&copy.0, &["add", "-A"]);
    let search = || {
        Command::new(copy.0.join("scripts/ci-names.sh"))
            .current_dir("/")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap()
    };
    let output = search();
    assert!(output.status.success(), "{}", text(&output));

    // A page of its own: a real one that is read here would count as code.
    let page = copy.0.join("docs/a-new-page.md");
    // In two parts, or this file would have the old name itself.
    fs::write(&page, format!("Open {}{}.\n", "Han", "gar")).unwrap();
    git(&copy.0, &["add", "-A"]);
    let output = search();
    assert!(!output.status.success(), "{}", text(&output));
    assert!(
        text(&output).contains("docs/a-new-page.md:1:"),
        "{}",
        text(&output)
    );
}

// ---- the workflows ----

fn workflow(name: &str) -> String {
    fs::read_to_string(root().join(".github/workflows").join(name)).unwrap()
}

/// The text of one job, up to the next key at the same depth.
fn job<'a>(all: &'a str, name: &str) -> &'a str {
    let start = all
        .find(&format!("\n  {name}:\n"))
        .unwrap_or_else(|| panic!("no job {name}"))
        + 1;
    let rest = &all[start..];
    let mut end = 0;
    for (index, line) in rest.split_inclusive('\n').enumerate() {
        let key = line.starts_with("  ") && !line.starts_with("   ") && !line.starts_with("  #");
        if index > 0 && key {
            break;
        }
        end += line.len();
    }
    &rest[..end]
}

#[test]
fn a_draft_that_becomes_ready_starts_both_workflows() {
    let kinds = "    types: [opened, synchronize, reopened, ready_for_review]\n";
    for name in ["ci.yml", "dmg.yml"] {
        let all = workflow(name);
        assert_eq!(all.matches(kinds).count(), 1, "{name}");
        assert_eq!(all.matches("types:").count(), 1, "{name}");
        assert!(all.contains("\n  workflow_dispatch:\n"), "{name}");
    }
    let all = workflow("ci.yml");
    assert!(all.contains("\n  push:\n    branches: [main]\n"));
    // A filter on the files would leave a pull request without `gate` for ever.
    assert!(!all.contains("paths"), "ci.yml has a filter on the files");
    assert!(!all.contains("pull_request_target"));
}

#[test]
fn a_new_run_replaces_only_a_run_of_the_same_kind() {
    let all = workflow("ci.yml");
    assert!(all.contains(
        "\nconcurrency:\n  group: ci-${{ github.event_name }}-${{ github.ref }}\n  \
         cancel-in-progress: ${{ github.event_name == 'pull_request' }}\n"
    ));
    assert_eq!(all.matches("concurrency:").count(), 1);
}

/// `github.event.pull_request.draft == false` alone would be wrong: without a
/// pull request it is null, and GitHub says that null equals false.
#[test]
fn only_a_push_and_a_ready_pull_request_report_gate() {
    let all = workflow("ci.yml");
    let gate = job(&all, "gate");
    let name = concat!(
        "    name: ${{ (github.event_name == 'push' || ",
        "(github.event_name == 'pull_request' && !github.event.pull_request.draft)) && 'gate' || ",
        "github.event_name == 'pull_request' && 'gate (draft)' || 'gate (by hand)' }}\n"
    );
    assert!(gate.contains(name), "{gate}");
    assert_eq!(gate.matches("\n    name:").count(), 1);
    assert!(gate.contains("\n    if: always()\n"), "{gate}");
    assert_eq!(gate.matches("\n    if:").count(), 1);
    // No other job may have that name.
    let named: Vec<_> = all
        .lines()
        .filter(|line| line.starts_with("    name:") && line.contains("gate"))
        .collect();
    assert_eq!(named.len(), 1, "{named:?}");
    assert!(!workflow("dmg.yml").contains("gate"));
}

#[test]
fn the_gate_hears_every_result() {
    let all = workflow("ci.yml");
    let gate = job(&all, "gate");
    for line in [
        "    needs: [linux, files, lint, test-workspace]\n",
        "          EVENT: ${{ github.event_name }}\n",
        "          DRAFT: ${{ github.event.pull_request.draft }}\n",
        "          DOCUMENTS: ${{ needs.files.outputs.documents }}\n",
        "          LINUX: ${{ needs.linux.result }}\n",
        "          FILES: ${{ needs.files.result }}\n",
        "          LINT: ${{ needs.lint.result }}\n",
        "          TESTS: ${{ needs.test-workspace.result }}\n",
        "        run: ./scripts/ci-gate.sh\n",
    ] {
        assert!(gate.contains(line), "{line}");
    }
    assert!(!all.contains("continue-on-error"));
}

#[test]
fn the_macos_jobs_run_only_when_they_are_needed() {
    let all = workflow("ci.yml");
    // `!cancelled()`: when the look at the files fails, everything runs.
    let lint = concat!(
        "    if: ${{ !cancelled() && needs.linux.result == 'success' && ",
        "!(github.event_name == 'pull_request' && github.event.pull_request.draft) && ",
        "needs.files.outputs.documents != 'yes' && needs.files.outputs.tested == '' }}\n"
    );
    assert!(job(&all, "lint").contains(lint));
    assert!(job(&all, "lint").contains("    needs: [linux, files]\n"));
    // The tests run beside clippy, not after it (#487), and under the same
    // condition: a red `linux` job still starts no macOS job.
    let tests = job(&all, "test-workspace");
    assert!(tests.contains("    needs: [linux, files]\n"));
    assert!(tests.contains(lint));
    for name in ["linux", "files", "gate"] {
        let job = job(&all, name);
        assert!(job.contains("    runs-on: ubuntu-latest\n"), "{name}");
    }
    for name in ["linux", "files"] {
        // They run for every event: `gate` needs both to succeed.
        assert!(!job(&all, name).contains("\n    if:"), "{name}");
    }
    assert_eq!(all.matches("runs-on: macos-26").count(), 2);
    // With the job `record`.
    assert_eq!(all.matches("runs-on:").count(), 6);

    let all = workflow("dmg.yml");
    assert!(job(&all, "dmg").contains(
        "    if: github.event_name != 'pull_request' || !github.event.pull_request.draft\n"
    ));
}

#[test]
fn the_linux_jobs_do_what_the_documents_say() {
    let all = workflow("ci.yml");
    let linux = job(&all, "linux");
    assert!(linux.contains("run: cargo fmt --all -- --check\n"));
    assert!(linux.contains("run: ./scripts/ci-names.sh\n"));
    assert!(linux.contains("run: ./scripts/ci-docs.sh\n"));
    let files = job(&all, "files");
    for line in [
        "      documents: ${{ steps.files.outputs.documents }}\n",
        "          fetch-depth: 0\n",
        "        id: files\n",
        "          EVENT: ${{ github.event_name }}\n",
        "          BASE_REF: ${{ github.event.pull_request.base.ref }}\n",
        "          HEAD_SHA: ${{ github.event.pull_request.head.sha }}\n",
        "        run: ./scripts/ci-files.sh >> \"$GITHUB_OUTPUT\"\n",
    ] {
        assert!(files.contains(line), "{line}");
    }
    // The merge itself is checked out, and the base comes from it.
    assert!(!files.contains("ref:") && !files.contains("base.sha"));
}

/// A cache of a pull request has the key of the one of `main`, and GitHub
/// throws entries away when all of them together pass 10 GB (#487).
#[test]
fn only_a_run_on_main_saves_the_build_cache() {
    let all = workflow("ci.yml");
    let save = "          save-if: ${{ github.ref == 'refs/heads/main' }}\n";
    for name in ["lint", "test-workspace"] {
        assert!(job(&all, name).contains(save), "{name}");
    }
}

/// Line tables keep the file and the line in a backtrace, and the build has
/// less to write (#487).
#[test]
fn the_tests_are_built_with_line_tables_only() {
    let all = workflow("ci.yml");
    assert!(job(&all, "test-workspace")
        .contains("\n    env:\n      CARGO_PROFILE_TEST_DEBUG: line-tables-only\n"));
}

#[test]
fn ci_only_reads_and_no_value_goes_into_a_shell_line() {
    let all = workflow("ci.yml");
    assert!(all.contains("\npermissions:\n  contents: read\n"));
    // The job `files` also reads runs and pull requests.
    assert_eq!(all.matches("permissions:").count(), 2);
    assert!(!all.contains("write-all") && !all.contains(": write"));
    assert!(!all.contains("secrets."));
    let mut uses = 0;
    for line in all.lines() {
        if let Some((_, action)) = line.split_once("uses: ") {
            uses += 1;
            let commit = action.split_once('@').expect("a version").1;
            let commit = commit.split_whitespace().next().unwrap();
            assert!(
                commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()),
                "not pinned: {line}"
            );
        }
        if line.contains("${{") {
            let key = line.trim_start().split(':').next().unwrap();
            // The part of the tests is a number from this file.
            let part = line == "      - run: ./scripts/test-part.sh ${{ matrix.part }}";
            let value = [
                "group",
                "cancel-in-progress",
                "name",
                "if",
                "documents",
                "save-if",
                "tested",
            ]
            .contains(&key)
                || key.bytes().all(|b| b.is_ascii_uppercase() || b == b'_');
            assert!(part || value, "an expression outside a plain value: {line}");
        }
    }
    assert!(uses >= 6);
}
