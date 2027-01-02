//! Tests for `scripts/check-local.sh` (#552).
//! Uses real `git` in a temporary directory and stand-ins for `cargo`, `gh`,
//! and `rustc` on `PATH`. No test talks to GitHub or reads the real `gh` auth.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rusterm-check-local-{}-{number}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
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
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        output_text(&output)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn write_exec(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

const FAKE_RUSTC: &str = r#"#!/bin/bash
if [[ "${1:-}" == "--version" ]]; then
    echo "rustc ${FAKE_RUSTC_VERSION:-1.99.1} (000000000 2026-10-13)"
    exit 0
fi
exit 0
"#;

const FAKE_CARGO: &str = r#"#!/bin/bash
echo "$*" >> "$FAKE_CARGO_LOG"
if [[ -n "${FAKE_CARGO_HOOK:-}" ]]; then
    /bin/bash -c "$FAKE_CARGO_HOOK"
fi
args="$*"
case "$args" in
    "fmt --all -- --check")
        [[ "${FAKE_FAIL_FMT:-0}" == "1" ]] && exit 1
        exit 0
        ;;
    "clippy --workspace --all-targets --locked -- -D warnings")
        [[ "${FAKE_FAIL_CLIPPY:-0}" == "1" ]] && exit 101
        exit 0
        ;;
    "clippy --workspace --all-targets --features devtools --locked -- -D warnings")
        [[ "${FAKE_FAIL_CLIPPY_DEVTOOLS:-0}" == "1" ]] && exit 101
        exit 0
        ;;
    "test --workspace --locked --no-fail-fast --test "*)
        target="${args##*--test }"
        count_file="$FAKE_STATE_DIR/retry-$target"
        if [[ -n "${FAKE_CARGO_NOISE:-}" ]]; then
            echo "$FAKE_CARGO_NOISE"
        fi
        if [[ " ${FAKE_FAIL_TWICE:-} " == *" $target "* ]]; then
            echo "test broken_$target ... FAILED"
            echo "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
            exit 101
        fi
        if [[ " ${FAKE_CRASH_TARGET:-} " == *" $target "* ]]; then
            echo "fatal runtime error: aborting"
            exit 134
        fi
        if [[ " ${FAKE_SECRET_FAIL:-} " == *" $target "* ]]; then
            echo "test /Users/${USER:-alice}/secret_${target} ... FAILED"
            echo "path=/Users/${USER:-alice}/work host=$(hostname)"
            echo "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
            exit 101
        fi
        echo "passed" > "$count_file"
        echo "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
        exit 0
        ;;
    *)
        exit 0
        ;;
esac
"#;

const FAKE_TEST_PART: &str = r#"#!/bin/bash
part="$1"
echo "test-part $part" >> "$FAKE_CARGO_LOG"
if [[ -n "${FAKE_PART_HOOK:-}" ]]; then
    /bin/bash -c "$FAKE_PART_HOOK" hook "$part"
fi
if [[ -n "${FAKE_PART_SLEEP:-}" ]]; then
    sleep "$FAKE_PART_SLEEP"
fi
if [[ -n "${FAKE_CARGO_NOISE:-}" ]]; then
    echo "$FAKE_CARGO_NOISE"
fi
if [[ "${FAKE_BUILD_FAIL_PART:-}" == "$part" ]]; then
    echo "error: could not compile" >&2
    exit 101
fi
status=0
if [[ "$part" == "1" ]]; then
    echo "test result: ok. 12 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.05s"
    if [[ " ${FAKE_PART1_FAIL:-} " != "  " && -n "${FAKE_PART1_FAIL:-}" ]]; then
        for t in $FAKE_PART1_FAIL; do
            echo "test ${t}_case ... FAILED"
            echo "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
            echo "failed: --test $t" >&2
            status=101
        done
    fi
    if [[ "${FAKE_DOC_FAIL:-0}" == "1" ]]; then
        echo "   Doc-tests rusterm"
        echo "test src/lib.rs - broken (line 1) ... FAILED"
        echo "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
        status=101
    else
        echo "   Doc-tests rusterm"
        echo "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
    fi
else
    echo "test result: ok. 8 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 0.05s"
    if [[ -n "${FAKE_PART2_FAIL:-}" ]]; then
        for t in $FAKE_PART2_FAIL; do
            if [[ " ${FAKE_CRASH_TARGET:-} " == *" $t "* ]]; then
                echo "fatal runtime error: aborting"
            elif [[ " ${FAKE_SECRET_FAIL:-} " == *" $t "* ]]; then
                echo "test /Users/${USER:-alice}/secret_${t} ... FAILED"
                echo "secret_line=/Users/${USER:-alice}/secret host=$(hostname)"
                echo "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
            else
                echo "test broken_${t} ... FAILED"
                echo "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
            fi
            echo "failed: --test $t" >&2
            status=101
        done
    fi
fi
echo "== times of part $part =="
echo "    1s  build"
echo "    2s  the whole part"
exit "$status"
"#;

const FAKE_GH: &str = r#"#!/bin/bash
echo "$*" >> "$FAKE_GH_LOG"
# Capture any body file passed to gh pr comment or gh api PATCH.
prev=""
for arg in "$@"; do
    if [[ "$prev" == "--body-file" ]]; then
        cat "$arg" > "$FAKE_STATE_DIR/comment.md"
    elif [[ "$prev" == "-F" && "$arg" == body=@* ]]; then
        cat "${arg#body=@}" > "$FAKE_STATE_DIR/comment.md"
    fi
    prev="$arg"
done
case "$1 $2" in
    "pr list")
        if [[ -n "${FAKE_PR_LINE:-}" ]]; then
            echo "$FAKE_PR_LINE"
        fi
        exit 0
        ;;
    "repo view")
        echo "${FAKE_REPO:-owner/rusterm}"
        exit 0
        ;;
    "pr comment")
        echo "https://github.com/owner/rusterm/pull/1#issuecomment-999"
        exit 0
        ;;
    "run list")
        if [[ -n "${FAKE_RUN_LINE:-}" ]]; then
            echo "$FAKE_RUN_LINE"
        fi
        exit 0
        ;;
    "run watch")
        echo "completed" > "$FAKE_STATE_DIR/watched"
        exit 0
        ;;
    "run view")
        echo "${FAKE_RUN_AFTER_WATCH:-failure}"
        exit 0
        ;;
    "run rerun")
        exit 0
        ;;
    "api "*)
        if [[ "$*" == *"/issues/"*"/comments"* && "$*" != *"-X PATCH"* ]]; then
            if [[ -n "${FAKE_EXISTING_COMMENT_ID:-}" ]]; then
                echo "$FAKE_EXISTING_COMMENT_ID"
            fi
            exit 0
        fi
        if [[ "$*" == *"-X POST"*"/statuses/"* ]]; then
            echo "$*" > "$FAKE_STATE_DIR/status.txt"
            exit 0
        fi
        exit 0
        ;;
esac
exit 0
"#;

const FAKE_SW_VERS: &str = r#"#!/bin/bash
case "${1:-}" in
    -productVersion) echo "26.7.5" ;;
    -buildVersion) echo "25G450" ;;
    *) echo "ProductVersion: 26.7.5" ;;
esac
"#;

const FAKE_PASS_SCRIPT: &str = "#!/bin/bash\nexit 0\n";

struct Harness {
    dir: Scratch,
    remote: PathBuf,
    repo: PathBuf,
    bin: PathBuf,
    state: PathBuf,
    lock: PathBuf,
    cargo_log: PathBuf,
    gh_log: PathBuf,
    main_sha: String,
    head_sha: String,
}

impl Harness {
    fn new(name: &str) -> Self {
        let dir = Scratch::new(name);
        let remote = dir.0.join("remote.git");
        let repo = dir.0.join("repo");
        let bin = dir.0.join("bin");
        let state = dir.0.join("state");
        let lock = dir.0.join("check-local.lock");
        let cargo_log = state.join("cargo.log");
        let gh_log = state.join("gh.log");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&state).unwrap();

        // Bare remote with main branch.
        git(&dir.0, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );

        // Minimal repository with our real scripts/check-local.sh and stub scripts.
        fs::write(
            repo.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.99.1\"\n",
        )
        .unwrap();
        fs::write(repo.join("README.md"), "hello\n").unwrap();
        let scripts = repo.join("scripts");
        fs::create_dir_all(&scripts).unwrap();
        let script_src = root().join("scripts/check-local.sh");
        if script_src.is_file() {
            fs::copy(&script_src, scripts.join("check-local.sh")).unwrap();
            fs::set_permissions(
                scripts.join("check-local.sh"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        write_exec(&scripts.join("ci-names.sh"), FAKE_PASS_SCRIPT);
        write_exec(&scripts.join("ci-docs.sh"), FAKE_PASS_SCRIPT);
        write_exec(&scripts.join("test-part.sh"), FAKE_TEST_PART);

        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "initial"]);
        git(&repo, &["push", "-q", "origin", "main"]);
        let main_sha = git(&repo, &["rev-parse", "HEAD"]);

        // Feature branch ahead of main.
        git(&repo, &["switch", "-q", "-c", "feat-test"]);
        fs::write(repo.join("change.txt"), "work\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "feature"]);
        let head_sha = git(&repo, &["rev-parse", "HEAD"]);

        write_exec(&bin.join("rustc"), FAKE_RUSTC);
        write_exec(&bin.join("cargo"), FAKE_CARGO);
        write_exec(&bin.join("gh"), FAKE_GH);
        write_exec(&bin.join("sw_vers"), FAKE_SW_VERS);

        Self {
            dir,
            remote,
            repo,
            bin,
            state,
            lock,
            cargo_log,
            gh_log,
            main_sha,
            head_sha,
        }
    }

    fn command(&self, envs: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new("/bin/bash");
        cmd.arg(self.repo.join("scripts/check-local.sh"));
        cmd.current_dir(&self.repo);
        let path = format!(
            "{}:{}",
            self.bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        cmd.env("PATH", path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("RUSTERM_TEST_LOCK_FILE", &self.lock)
            .env("FAKE_STATE_DIR", &self.state)
            .env("FAKE_CARGO_LOG", &self.cargo_log)
            .env("FAKE_GH_LOG", &self.gh_log)
            .env("FAKE_PR_LINE", format!("42 {} false", self.head_sha));
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd
    }

    fn run(&self, envs: &[(&str, &str)]) -> Output {
        assert!(
            self.repo.join("scripts/check-local.sh").is_file(),
            "scripts/check-local.sh does not exist yet"
        );
        self.command(envs).output().expect("check-local.sh runs")
    }

    fn cargo_log(&self) -> String {
        fs::read_to_string(&self.cargo_log).unwrap_or_default()
    }

    fn gh_log(&self) -> String {
        fs::read_to_string(&self.gh_log).unwrap_or_default()
    }

    fn comment(&self) -> String {
        fs::read_to_string(self.state.join("comment.md")).unwrap_or_default()
    }

    fn status_line(&self) -> String {
        fs::read_to_string(self.state.join("status.txt")).unwrap_or_default()
    }

    fn assert_nothing_written_to_gh(&self) {
        let log = self.gh_log();
        for forbidden in [
            "pr comment",
            "-X PATCH",
            "-X POST",
            "run rerun",
            "run watch",
        ] {
            assert!(
                !log.contains(forbidden),
                "unexpected gh write `{forbidden}`:\n{log}"
            );
        }
    }

    fn advance_origin_main(&self) {
        let other = self.dir.0.join("other");
        git(
            &self.dir.0,
            &[
                "clone",
                "-q",
                self.remote.to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );
        fs::write(other.join("main.txt"), "new main\n").unwrap();
        git(&other, &["add", "-A"]);
        git(&other, &["commit", "-q", "-m", "main moves"]);
        git(&other, &["push", "-q", "origin", "main"]);
    }
}

#[test]
fn refuses_dirty_or_untracked_tree_before_building() {
    let h = Harness::new("dirty");
    fs::write(h.repo.join("change.txt"), "modified\n").unwrap();
    let out = h.run(&[]);
    assert!(!out.status.success(), "{}", output_text(&out));
    assert!(h.cargo_log().is_empty(), "cargo ran: {}", h.cargo_log());
    h.assert_nothing_written_to_gh();

    fs::write(h.repo.join("change.txt"), "work\n").unwrap();
    fs::write(h.repo.join("untracked.txt"), "new\n").unwrap();
    let out = h.run(&[]);
    assert!(!out.status.success(), "{}", output_text(&out));
    assert!(h.cargo_log().is_empty(), "cargo ran: {}", h.cargo_log());
    h.assert_nothing_written_to_gh();
}

#[test]
fn refuses_wrong_rustc_version_before_building() {
    let h = Harness::new("rustc");
    let out = h.run(&[("FAKE_RUSTC_VERSION", "1.98.0")]);
    assert!(!out.status.success(), "{}", output_text(&out));
    assert!(h.cargo_log().is_empty(), "cargo ran: {}", h.cargo_log());
    h.assert_nothing_written_to_gh();
}

#[test]
fn refuses_branch_missing_newest_origin_main_before_building() {
    let h = Harness::new("behind-main");
    h.advance_origin_main();
    let out = h.run(&[]);
    assert!(!out.status.success(), "{}", output_text(&out));
    assert!(h.cargo_log().is_empty(), "cargo ran: {}", h.cargo_log());
    h.assert_nothing_written_to_gh();
}

#[test]
fn refuses_commit_not_newest_on_pr_before_building() {
    let h = Harness::new("stale-pr");
    let out = h.run(&[(
        "FAKE_PR_LINE",
        "42 deadbeefdeadbeefdeadbeefdeadbeefdeadbeef false",
    )]);
    assert!(!out.status.success(), "{}", output_text(&out));
    assert!(h.cargo_log().is_empty(), "cargo ran: {}", h.cargo_log());
    h.assert_nothing_written_to_gh();
}

#[test]
fn clean_run_posts_comment_status_and_reruns_failed_ci() {
    let h = Harness::new("clean");
    let out = h.run(&[("FAKE_RUN_LINE", "777 completed failure")]);
    assert!(out.status.success(), "{}", output_text(&out));
    let comment = h.comment();
    assert!(
        comment.contains("<!-- rusterm-local-checks -->"),
        "{comment}"
    );
    let first_line = comment.lines().next().unwrap_or("");
    assert!(first_line.contains("passed"), "{first_line}");
    assert!(comment.contains(&h.head_sha), "{comment}");
    assert!(comment.contains(&h.main_sha), "{comment}");
    assert!(comment.contains("26.7.5"), "{comment}");
    assert!(comment.contains("1.99.1"), "{comment}");
    // Part 1: 12 passed + 2 doc passed = 14; Part 2: 8 passed.
    assert!(comment.contains("14 passed"), "{comment}");
    assert!(comment.contains("8 passed"), "{comment}");
    assert!(comment.contains("1 ignored"), "{comment}");
    assert!(comment.contains("2 ignored"), "{comment}");

    let status = h.status_line();
    assert!(status.contains("state=success"), "{status}");
    assert!(status.contains("context=local-checks"), "{status}");
    assert!(
        status.contains(&format!("/statuses/{}", h.head_sha)),
        "{status}"
    );

    let gh = h.gh_log();
    assert!(gh.contains("pr comment 42 --body-file"), "{gh}");
    assert!(gh.contains("run rerun 777 --failed"), "{gh}");
}

#[test]
fn waits_for_in_progress_ci_run_and_handles_missing_run() {
    let h = Harness::new("wait-ci");
    let out = h.run(&[
        ("FAKE_RUN_LINE", "888 in_progress "),
        ("FAKE_RUN_AFTER_WATCH", "failure"),
    ]);
    assert!(out.status.success(), "{}", output_text(&out));
    let gh = h.gh_log();
    assert!(gh.contains("run watch 888"), "{gh}");
    assert!(gh.contains("run rerun 888 --failed"), "{gh}");

    let h2 = Harness::new("no-ci-run");
    let out2 = h2.run(&[("FAKE_RUN_LINE", "")]);
    assert!(out2.status.success(), "{}", output_text(&out2));
    assert!(!h2.gh_log().contains("run rerun"), "{}", h2.gh_log());
    assert!(
        output_text(&out2).to_lowercase().contains("no ci"),
        "{}",
        output_text(&out2)
    );
}

#[test]
fn flaky_test_file_passes_the_second_time() {
    let h = Harness::new("flaky");
    let out = h.run(&[("FAKE_PART2_FAIL", "flaky_one")]);
    assert!(out.status.success(), "{}", output_text(&out));
    let comment = h.comment();
    let first_line = comment.lines().next().unwrap_or("");
    assert!(
        first_line.contains("passed, 1 test file only the second time"),
        "{first_line}\n{comment}"
    );
    assert!(comment.contains("--test flaky_one"), "{comment}");
    assert!(
        h.status_line().contains("state=success"),
        "{}",
        h.status_line()
    );
}

#[test]
fn test_file_failing_twice_and_crash_fail_the_run() {
    let h = Harness::new("fail-twice");
    let out = h.run(&[
        ("FAKE_PART2_FAIL", "always_bad crash_one"),
        ("FAKE_FAIL_TWICE", "always_bad"),
        ("FAKE_CRASH_TARGET", "crash_one"),
    ]);
    assert!(!out.status.success(), "{}", output_text(&out));
    let comment = h.comment();
    assert!(comment.contains("broken_always_bad"), "{comment}");
    assert!(comment.contains("--test crash_one"), "{comment}");
    assert!(
        h.status_line().contains("state=failure"),
        "{}",
        h.status_line()
    );
}

#[test]
fn failed_build_fails_without_retry() {
    let h = Harness::new("build-fail");
    let out = h.run(&[("FAKE_BUILD_FAIL_PART", "2")]);
    assert!(!out.status.success(), "{}", output_text(&out));
    let cargo = h.cargo_log();
    assert!(
        !cargo.contains("test --workspace"),
        "unexpected retry:\n{cargo}"
    );
    assert!(
        h.comment().to_lowercase().contains("build"),
        "{}",
        h.comment()
    );
    assert!(
        h.status_line().contains("state=failure"),
        "{}",
        h.status_line()
    );
}

#[test]
fn failed_doc_test_fails_without_retry_even_if_another_file_passes_retry() {
    let h = Harness::new("doc-fail");
    let out = h.run(&[("FAKE_DOC_FAIL", "1"), ("FAKE_PART1_FAIL", "flaky_p1")]);
    assert!(!out.status.success(), "{}", output_text(&out));
    let cargo = h.cargo_log();
    assert!(
        !cargo.contains("--doc"),
        "doc test should not be retried:\n{cargo}"
    );
    assert!(
        h.comment().to_lowercase().contains("doc"),
        "{}",
        h.comment()
    );
    assert!(
        h.status_line().contains("state=failure"),
        "{}",
        h.status_line()
    );
}

#[test]
fn changed_file_or_commit_during_run_writes_no_evidence() {
    let h = Harness::new("dirty-during");
    let out = h.run(&[(
        "FAKE_PART_HOOK",
        "if [[ \"$1\" == 1 ]]; then echo dirty > touched.txt; fi",
    )]);
    assert!(!out.status.success(), "{}", output_text(&out));
    h.assert_nothing_written_to_gh();

    let h2 = Harness::new("commit-during");
    let out2 = h2.run(&[(
        "FAKE_PART_HOOK",
        "if [[ \"$1\" == 1 ]]; then git -c user.name=t -c user.email=t@e.invalid -c commit.gpgsign=false commit -q --allow-empty -m moved; fi",
    )]);
    assert!(!out2.status.success(), "{}", output_text(&out2));
    h2.assert_nothing_written_to_gh();
}

#[test]
fn second_run_updates_existing_comment() {
    let h = Harness::new("update-comment");
    let out = h.run(&[("FAKE_EXISTING_COMMENT_ID", "55555")]);
    assert!(out.status.success(), "{}", output_text(&out));
    let gh = h.gh_log();
    assert!(
        gh.contains("-X PATCH repos/owner/rusterm/issues/comments/55555"),
        "{gh}"
    );
    assert!(!gh.contains("pr comment "), "{gh}");
}

#[test]
fn no_open_pr_prints_evidence_and_writes_nothing_to_github() {
    let h = Harness::new("no-pr");
    let out = h.run(&[("FAKE_PR_LINE", "")]);
    assert!(out.status.success(), "{}", output_text(&out));
    assert!(
        output_text(&out).contains("<!-- rusterm-local-checks -->"),
        "{}",
        output_text(&out)
    );
    h.assert_nothing_written_to_gh();
}

#[test]
fn second_run_waits_for_lock_and_killed_holder_frees_it() {
    let h = Harness::new("lock");
    let entered = h.state.join("entered");
    let hook = format!(
        "if [[ \"$1\" == 1 ]]; then echo held > '{}'; fi",
        entered.display()
    );
    let first = h
        .command(&[
            ("FAKE_PART_HOOK", &hook),
            ("FAKE_PART_SLEEP", "2"),
            ("FAKE_PR_LINE", ""),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("first run starts");
    // Wait until the first run definitely holds the lock.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !entered.is_file() {
        assert!(Instant::now() < deadline, "first run never entered part-1");
        std::thread::sleep(Duration::from_millis(50));
    }
    let second = h.run(&[("FAKE_PR_LINE", "")]);
    let first_out = first.wait_with_output().unwrap();
    assert!(first_out.status.success(), "{}", output_text(&first_out));
    assert!(second.status.success(), "{}", output_text(&second));
    assert!(
        output_text(&second).to_lowercase().contains("waiting"),
        "{}",
        output_text(&second)
    );

    // Killed holder releases lockf automatically.
    let mut doomed = Command::new("lockf")
        .args(["-k", h.lock.to_str().unwrap(), "/bin/sleep", "60"])
        .spawn()
        .expect("lockf starts");
    std::thread::sleep(Duration::from_millis(200));
    let _ = doomed.kill();
    let _ = doomed.wait();
    let after = h.run(&[("FAKE_PR_LINE", "")]);
    assert!(after.status.success(), "{}", output_text(&after));
}

#[test]
fn no_path_user_or_computer_name_or_output_in_evidence() {
    let h = Harness::new("scrub");
    let noise = "SECRET_OUTPUT /Users/alice/work /tmp/cargo-target/rusterm-x MyMac.local alice";
    let out = h.run(&[
        ("FAKE_CARGO_NOISE", noise),
        ("FAKE_PART2_FAIL", "secret_file"),
        ("FAKE_SECRET_FAIL", "secret_file"),
    ]);
    assert!(!out.status.success(), "{}", output_text(&out));
    let combined = format!("{}\n{}", h.comment(), h.status_line());
    let home_dir = home::home();
    let user = std::env::var("USER").unwrap_or_default();
    let host = Command::new("hostname")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    for forbidden in [
        "SECRET_OUTPUT",
        "/Users/alice",
        "/tmp/cargo-target",
        "MyMac.local",
        h.repo.to_str().unwrap(),
        home_dir.to_str().unwrap(),
    ] {
        assert!(
            !combined.contains(forbidden),
            "leaked `{forbidden}` in:\n{combined}"
        );
    }
    if !user.is_empty() && user.len() >= 3 {
        assert!(
            !combined.contains(&user),
            "leaked user `{user}` in:\n{combined}"
        );
    }
    if !host.is_empty() && host.len() >= 4 {
        assert!(
            !combined.contains(&host),
            "leaked host `{host}` in:\n{combined}"
        );
    }
}

#[test]
fn status_description_is_at_most_140_chars() {
    let h = Harness::new("status-len");
    let many = (0..30)
        .map(|i| format!("very_long_failing_test_target_name_{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let out = h.run(&[("FAKE_PART2_FAIL", &many), ("FAKE_FAIL_TWICE", &many)]);
    assert!(!out.status.success(), "{}", output_text(&out));
    let status = h.status_line();
    let desc = status
        .split_once("description=")
        .map(|(_, rest)| rest.trim())
        .unwrap_or("");
    assert!(!desc.is_empty(), "missing description in {status}");
    assert!(
        desc.chars().count() <= 140,
        "len={} desc={desc:?}",
        desc.chars().count()
    );
}
