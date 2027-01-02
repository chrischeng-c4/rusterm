# What CI runs, and when

Clippy and the full test suite run locally on the developer's Mac, not on GitHub (#552, decided by the owner on 2027-01-01; supersedes the macOS PR runner rules of #317). The pull request carries the evidence as a comment and a commit status `local-checks`. GitHub Actions runs only the lightweight Linux checks (`linux` and `files`) and `gate` for pull requests and pushes to `main`.

## Order of checks for a pull request

1. Push the work to its branch in small steps. A branch without a pull request starts no CI.
2. Open the pull request as a **draft**. A push to a draft runs only the Linux jobs.
3. Run `./scripts/check-local.sh` on a clean checkout that contains the newest `origin/main` and matches the PR's newest commit. It posts or updates the evidence comment and sets the commit status `local-checks`.
4. Mark the pull request **ready for review** when the work is complete. That starts the CI run whose `gate` reads `local-checks` for the newest commit.
5. If the pull request is already ready when you push a new commit, `gate` fails because the new commit has no `local-checks` status. Run `./scripts/check-local.sh`; after setting the status, it waits for the newest `ci` pull-request run for that commit if it is still running and repeats its failed jobs (`gh run rerun <run id> --failed`).
6. Turn on auto-merge only after `gate` and the review have passed.

A draft cannot be merged, and a push to it brings no check with the name `gate`. (A pull request that was ready before keeps the `gate` of that run on its commit.)

## What runs where

| Run | `linux`, `files` (GitHub) | `lint`, `test` (macOS, GitHub) | Last job, and what it needs |
| --- | --- | --- | --- |
| Pull request, draft | yes | no | `gate (draft)`: `linux` and `files` |
| Pull request, ready | yes | no | `gate`: `linux`, `files`, and `local-checks` = `success` on the PR head commit |
| Pull request into `main`, ready, only documents | yes | no | `gate`: `linux` and `files`; no `local-checks` needed |
| Push to `main` | yes | no | `gate`: `linux` and `files` |
| By hand (`workflow_dispatch`) | yes | yes | `gate (by hand)`: `linux`, `files`, `lint`, and both test parts |

- `linux`: `cargo fmt --check`, the search for the old name of the app (`scripts/ci-names.sh`), and the docs index and link check (`scripts/ci-docs.sh`).
- `files`: whether only documents change (`scripts/ci-files.sh`).
- `lint`: clippy (both default and `--features devtools`). `test`: all tests, in two parts (`scripts/test-part.sh`, see below). On GitHub, both run only for `workflow_dispatch`, after `linux` and `files`. A red `linux` job starts neither.
- The last job decides (`scripts/ci-gate.sh`).

`dmg` runs for version tags (`v*`) and by hand (`workflow_dispatch`), no longer for pull requests; see [release-dmg.md](release-dmg.md).

## Running checks locally (`scripts/check-local.sh`)

`scripts/check-local.sh` runs the full check suite on this Mac using plain macOS `/bin/bash` (3.2) and `gh`.

### Refusals before any build

The script refuses to start when:

- The working tree is not clean (untracked files count too).
- `rustc` does not match the channel pinned in `rust-toolchain.toml`.
- `git fetch origin main` fails or the branch does not contain the newest `origin/main`.
- An open pull request exists for the branch and local `HEAD` is not its newest commit on GitHub.

### Lock and environment measurements

Only one run executes at a time on a Mac, coordinated with `lockf -k` on a fixed per-user lock file in `/tmp` so all worktrees and tabs share it. A second run prints that it is waiting and proceeds once the lock is free (including if the previous holder is killed). The test suite overrides the lock path with `RUSTERM_TEST_LOCK_FILE` so tests run inside `check-local.sh` do not deadlock on themselves.

The lock does not stop other builds on the machine. The script therefore records the system load (`vm.loadavg`) and the startup time of freshly created two-line shell scripts both at the start and at the end of the run.

### Steps

The script runs these steps in order without hiding later failures:

1. `cargo fmt --all -- --check`
2. `./scripts/ci-names.sh`
3. `./scripts/ci-docs.sh`
4. `cargo clippy --workspace --all-targets --locked -- -D warnings`
5. `cargo clippy --workspace --all-targets --features devtools --locked -- -D warnings`
6. `CARGO_PROFILE_TEST_DEBUG=line-tables-only ./scripts/test-part.sh 1`
7. `CARGO_PROFILE_TEST_DEBUG=line-tables-only ./scripts/test-part.sh 2`

The two test parts run sequentially rather than concurrently because some files need the Mac to themselves.

### Retries, build failures, and doc tests

- A test target that `test-part.sh` reports as `failed: --lib`, `failed: --bins`, or `failed: --test <name>` is run once more, alone, after both parts finish. If it passes on the second try, the run still counts as passed, and the first visible line of the evidence says so (for example, `passed, 1 test file only the second time`). If it fails again, the run fails.
- A failed build (a part exits without its `== times of part ... ==` summary) and a failed doc test are not retried and always fail the run.

### Evidence and commit status

At the end, the script checks again that the working tree is clean and `HEAD` matches the commit recorded at the start. If either changed during the run, it writes nothing to GitHub and exits non-zero.

Without an open pull request for the branch (for example, when checking `main`), the script prints the evidence to stdout and writes nothing to GitHub.

With an open pull request, the script:

1. Creates or updates one comment on the pull request, matched by the hidden marker `<!-- rusterm-local-checks -->`. The comment contains: the tested commit and the `main` commit it contains, UTC date and duration, macOS and Rust versions, load and new-script start time (start and end), each step's result, duration, and `passed`/`failed`/`ignored` counts (parsed from `test result:` lines), and the safe names of failed or repeated tests (falling back to the target name on a crash). It never includes test output, local paths, build directory paths, user names, or computer names.
2. Sets the commit status `local-checks` on the tested commit to `success` or `failure`, with a description of at most 140 characters.
3. Looks up the newest `ci` run of event `pull_request` for that commit. If it is still running, waits for it to finish. If it completed with `failure`, repeats its failed jobs (`gh run rerun <run id> --failed`). If there is no such run (for example, due to a conflict with `main`), prints a message saying so.

## Measured local duration

On 2027-01-01, a full run on a 10-core Mac in a fresh build folder took **23 min 30 s** (fmt, names, and docs 6 s; both clippy forms 58 s; `test-part.sh 1` 8 min 37 s; `test-part.sh 2` 13 min 49 s). The pull request that switches CI over carries its own measured run; update this figure with that run when the switch completes.

## How the tests run

A part builds all its targets first (`cargo test --no-run`) and then runs several test files at the same time, each with its own `cargo test --test <name>` (#487). The runner has three cores:

- One **heavy** file at a time: the files in `heavy` of the script. They use the processor or the disk, and beside each other they get slower, not faster (measured on the runner: `bundle_rush` took 61 s alone and 162 s among three others).
- Beside it two other files, which mostly wait (`RUSTERM_TEST_JOBS`).
- After them, with nothing beside them: the unit tests of the library and the files in `alone`. Their tests say that something did not wait, or has happened after a short time, and fail when the runner is a second or two late.

- Each file is still one program with the threads of libtest. A lock or a `OnceLock` inside a file keeps its meaning. It does **not** keep two files apart: a new test must not use a fixed folder, socket or port that another file uses too. Put the process id in the name.
- A new test with a limit of a second or two puts its file into `alone`, and into `ALONE` in `tests/ci_parts.rs`. A long limit and a loop that looks until it is true are better: then the file runs beside others.
- The output of a file is printed in one piece when the file ends, so the order in the log changes from run to run. A failed file is named again at the end: `failed: --test <name>`.
- Part 1 has the unit tests, the doc tests and the files in `part_1`; part 2 has every other file. So a new file runs without a change. `tests/ci_parts.rs` compares the targets of the two parts with those of Cargo, and lets the script pass nothing to cargo that would choose among the tests of a target.
- The tests are built with `CARGO_PROFILE_TEST_DEBUG=line-tables-only`: a backtrace still has the file and the line.

On your own computer, `./scripts/check-local.sh` runs the full suite with evidence, and `cargo test --workspace --locked` runs the same tests one file after the other.

## The build cache

On GitHub, `lint` and `test-workspace` (used only by `workflow_dispatch`) keep built dependencies with `Swatinem/rust-cache`. Only a run on `main` saves them (`save-if`): a cache of a pull request had the same key as the one of `main`, 2.9 GB of the 10 GB of the repository, and GitHub throws entries away when it is full.

## The full tests by hand

To run clippy and both test parts on GitHub macOS runners (for example, before a release tag or to check another macOS environment):

    gh workflow run ci --ref <branch>

This tests the branch as it is, without a merge with `main`. It does not report the required `gate` check: its last job is named `gate (by hand)`. A run by hand on the commit of a ready pull request does not stand in the way of its merge either, also when it is red or was cancelled.

## `gate`

A ruleset requires one check for `main`: `gate`. Nothing else is required. GitHub counts a **skipped** check as passed, and it keeps check results for a commit, not for a pull request. This leads to the rules of `ci.yml`:

- The last job always runs, also after a failure or a cancelled job. It is never skipped.
- It has the name `gate` only for a push and for a pull request that is not a draft. If a draft had a green or skipped `gate`, the pull request could merge untested in the moment it becomes ready. Without it the check is missing, GitHub waits, and the run that starts with "ready" brings it.
- The `gate` job has `statuses: read` beside `contents: read`. It reads the newest `local-checks` status from `GET /repos/{owner}/{repo}/commits/{sha}/status` using `github.event.pull_request.head.sha` (not `github.sha`, which is GitHub's merge commit). No answer counts as a failure.
- For a ready pull request that changes more than documents, `gate` passes only when `linux` and `files` succeeded, `lint` and `test` succeeded or were skipped, and `local-checks` is `success`.
- For a draft pull request or a ready pull request that changes only documents, `gate` passes when `linux` and `files` succeeded and `lint` and `test` succeeded or were skipped; `local-checks` is not required.
- For a push to `main`, `gate` passes when `linux` and `files` succeeded and `lint` and `test` succeeded or were skipped.
- For `workflow_dispatch`, `gate (by hand)` passes only when `linux`, `files`, `lint`, and `test` all succeeded.

`local-checks` represents trust in the developer, not cryptographic proof: anyone who can write to the repository can set a commit status. GitHub records who set it, and reviewers check the evidence comment.

## Only documents

Files in `docs/` and `design/` are documents. A file there that the code or a test reads is **not** a document in this sense, because a change of it can break a test: `docs/agent-context.md`, `docs/agent-guide.md`, `docs/agent-pipeline.md` and `docs/rename.md`. The list is in `scripts/ci-files.sh`. `tests/ci_runs.rs` looks for the names of documents in the code and fails when one is missing in the list.

`README.md`, `AGENTS.md` and everything else count as code.

Two differences have to contain only documents: what the pull request changes since its merge base with `main`, and what its merge changes on `main`. The second one shows a document that `main` has moved into the code meanwhile. A file that moves counts in both places. A link or a submodule is not a document. The base is taken from the merge that GitHub makes for the run, because the one that the event names can be older. Everything runs when there is any doubt: no answer from git, no merge base or more than one, no changed file, a hidden file, or a name with unusual characters.

This applies only to pull requests into `main`. A pull request into another branch can be pointed at `main` later, and its green `gate` would then also stand for the code of that other branch.

The search for the old name reads the documents too, so it runs in every run. It needs only `git`, `rustc` and the files: `scripts/ci-names.sh` compiles `tests/names.rs` without the crate, so that file uses only the standard library.

## What this gives up

- `main` is no longer tested automatically after a merge. Before a release tag, run `./scripts/check-local.sh` on `main` or `gh workflow run ci --ref main` (see [release-dmg.md](release-dmg.md)).
- A change to packaging no longer builds a DMG on a pull request. Run `gh workflow run dmg --ref <branch>` when needed.
- Local runs test one Mac and one macOS version; `workflow_dispatch` uses the GitHub macOS runner.
- A pull request from a fork has no evidence until a maintainer runs `./scripts/check-local.sh` for it.

## When something goes wrong

- **`gate` is red because `local-checks` is missing or not `success`:** run `./scripts/check-local.sh` on the newest commit of the pull request.
- **`gate` is red although `local-checks` is `success`:** look at `files` and `linux`. Repeat the failed jobs with `gh run rerun <run id> --failed`.
- **A ready pull request waits for `gate` and no run is there:** GitHub starts no run while the branch has a conflict with its base. Resolve it and push.
- **There is no run at all for a commit:** `[skip ci]` and the like in a commit message stop it. Do not use them. A pull request then has no `gate` and waits, and in the message of a squash merge they leave `main` without a run.
- **The run was cancelled and nothing replaced it:** `gh run rerun <run id>`. A repeated run keeps the state of its start. The run of a draft stays the run of a draft; push, or make the pull request a draft and ready again.
