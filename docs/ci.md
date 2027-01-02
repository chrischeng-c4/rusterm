# What CI runs, and when

The account has few macOS runners, and Rusterm needs them: it calls macOS system APIs, so clippy and the tests run only there. CI therefore starts the macOS jobs only when their answer is needed (#317, decided by the owner on 2026-12-25).

## When a pull request becomes ready

1. Push the work to its branch in small steps. A branch without a pull request starts no CI.
2. Open the pull request as a **draft**. A push to a draft runs only the Linux jobs. Test the changed part on your own computer.
3. Mark it **ready for review** when the work is complete. "Ready" asks for the full tests; it does not say that the review has passed. The review can begin before or after it.
4. Collect corrections and push them together: each push to a ready pull request runs everything again. When a lot of work is left, make it a draft again (`gh pr ready --undo <number>`).
5. Turn on auto-merge only after the review has passed.

A draft cannot be merged, and a push to it brings no check with the name `gate`. (A pull request that was ready before keeps the `gate` of that run on its commit.) The full tests of a draft can be started by hand, see below.

## What runs when

| Run | `linux`, `files` | `lint`, `test` (macOS) | Name of the last job |
| --- | --- | --- | --- |
| Pull request, draft | yes | no | `gate (draft)` |
| Pull request, ready | yes | yes | `gate` |
| Pull request into `main`, ready, only documents | yes | no | `gate` |
| Push to `main`, see below | yes | yes, unless its content has been tested | `gate` |
| By hand | yes | yes | `gate (by hand)` |

- `linux`: `cargo fmt --check`, the search for the old name of the app (`scripts/ci-names.sh`), and the docs index and link check (`scripts/ci-docs.sh`). It comes first: when it fails, no macOS job starts.
- `files`: whether only documents change (`scripts/ci-files.sh`).
- `lint`: clippy. `test`: all tests, in two parts (`scripts/test-part.sh`, see below). Both start when `linux` and `files` are done; the tests do not wait for clippy (#487). A red `linux` job starts neither.
- The last job decides (`scripts/ci-gate.sh`).

A full run takes about 12 to 15 minutes without a build cache and uses about 25 minutes of macOS, `dmg` about 8 more. The time with a cache is taken from the first runs after #487. The Linux jobs take less than a minute. Before the change of #487 it took 18 to 22 minutes and about 34 minutes of macOS (three runs on `main`, 2026-12-28). A part builds about 80 seconds faster once `main` has saved a cache.

When a draft becomes ready while its run goes on, the new run replaces it. A run by hand and the run of a pull request do not cancel each other.

On `main` a run that has started goes on to its end. Only one run waits behind it: when another commit comes, the waiting run is cancelled and the newer one waits. So not every commit of `main` has a run of its own, but the newest one always gets it, and it tests everything before it too.

`dmg` does not run for a draft either. It runs when a pull request that changes the packaging (the list `paths` in `dmg.yml`, with each script that the DMG uses by name) becomes ready, by hand and for tags; see [release-dmg.md](release-dmg.md).

## How the tests run

A part builds all its targets first (`cargo test --no-run`) and then runs several test files at the same time, each with its own `cargo test --test <name>` (#487). The runner has three cores:

- One **heavy** file at a time: the files in `heavy` of the script. They use the processor or the disk, and beside each other they get slower, not faster (measured on the runner: `bundle_rush` took 61 s alone and 162 s among three others).
- Beside it two other files, which mostly wait (`RUSTERM_TEST_JOBS`).
- After them, with nothing beside them: the unit tests of the library and the files in `alone`. Their tests say that something did not wait, or has happened after a short time, and fail when the runner is a second or two late.

- Each file is still one program with the threads of libtest. A lock or a `OnceLock` inside a file keeps its meaning. It does **not** keep two files apart: a new test must not use a fixed folder, socket or port that another file uses too. Put the process id in the name.
- A new test with a limit of a second or two puts its file into `alone`, and into `ALONE` in `tests/ci_parts.rs`. A long limit and a loop that looks until it is true are better: then the file runs beside others.
- A file is named when it starts (`start --test <name>`). The output of a file is printed in one piece when the file ends, so the order in the log changes from run to run. A failed file is named again at the end: `failed: --test <name>`.
- Part 1 has the unit tests, the doc tests and the files in `part_1`; part 2 has every other file. So a new file runs without a change. `tests/ci_parts.rs` compares the targets of the two parts with those of Cargo, and lets the script pass nothing to cargo that would choose among the tests of a target.
- The tests are built with `CARGO_PROFILE_TEST_DEBUG=line-tables-only`: a backtrace still has the file and the line.

On your own computer, `cargo test --workspace --locked` runs the same tests, one file after the other, and needs nothing else.

## The build cache

`lint` and the test parts keep the built dependencies (`Swatinem/rust-cache`). Only a run on `main` saves them (`save-if`): a cache of a pull request had the same key as the one of `main`, 2.9 GB of the 10 GB of the repository, and GitHub throws entries away when it is full. The price: a pull request that changes `Cargo.lock`, the toolchain or a `CARGO_…` variable of the workflow builds the dependencies again on each run, until `main` has it. After the merge of such a change the first run on `main` still builds them all, and saves the new cache.

## How the tests run

A part builds all its targets first (`cargo test --no-run`) and then runs several test files at the same time, each with its own `cargo test --test <name>` (#487). The runner has three cores:

- One **heavy** file at a time: the files in `heavy` of the script. They use the processor or the disk, and beside each other they get slower, not faster (measured on the runner: `bundle_rush` took 61 s alone and 162 s among three others).
- Beside it two other files, which mostly wait (`RUSTERM_TEST_JOBS`).
- After them, with nothing beside them: the unit tests of the library and the files in `alone`. Their tests say that something did not wait, or has happened after a short time, and fail when the runner is a second or two late.

- Each file is still one program with the threads of libtest. A lock or a `OnceLock` inside a file keeps its meaning. It does **not** keep two files apart: a new test must not use a fixed folder, socket or port that another file uses too. Put the process id in the name.
- A new test with a limit of a second or two puts its file into `alone`, and into `ALONE` in `tests/ci_parts.rs`. A long limit and a loop that looks until it is true are better: then the file runs beside others.
- A file is named when it starts (`start --test <name>`). The output of a file is printed in one piece when the file ends, so the order in the log changes from run to run. A failed file is named again at the end: `failed: --test <name>`.
- Part 1 has the unit tests, the doc tests and the files in `part_1`; part 2 has every other file. So a new file runs without a change. `tests/ci_parts.rs` compares the targets of the two parts with those of Cargo, and lets the script pass nothing to cargo that would choose among the tests of a target.
- The tests are built with `CARGO_PROFILE_TEST_DEBUG=line-tables-only`: a backtrace still has the file and the line.

On your own computer, `cargo test --workspace --locked` runs the same tests, one file after the other, and needs nothing else.

## The build cache

`lint` and the test parts keep the built dependencies (`Swatinem/rust-cache`). Only a run on `main` saves them (`save-if`): a cache of a pull request had the same key as the one of `main`, 2.9 GB of the 10 GB of the repository, and GitHub throws entries away when it is full. The price: a pull request that changes `Cargo.lock`, the toolchain or a `CARGO_…` variable of the workflow builds the dependencies again on each run, until `main` has it. After the merge of such a change the first run on `main` still builds them all, and saves the new cache.

## The full tests by hand

For a draft that really needs them, or for a branch that combines several pull requests:

    gh workflow run ci --ref <branch>

This tests the branch as it is, without a merge with `main`. It does not count for the merge of a pull request: its last job has another name. A run by hand on the commit of a ready pull request does not stand in the way of its merge either, also when it is red or was cancelled (tried on 2026-12-25).

## `gate`

A ruleset requires one check for `main`: `gate`. Nothing else is required. GitHub counts a **skipped** check as passed, and it keeps check results for a commit, not for a pull request. This leads to the rules of `ci.yml`:

- The last job always runs, also after a failure or a cancelled job. It is never skipped.
- It has the name `gate` only for a push and for a pull request that is not a draft. If a draft had a green or skipped `gate`, the pull request could merge untested in the moment it becomes ready. Without it the check is missing, GitHub waits, and the run that starts with "ready" brings it.
- It passes only when `linux`, `files`, `lint` and both test parts succeeded. There is one exception: `lint` and `test` may be skipped when `files` succeeded and said that only documents change.
- For a draft it passes when `linux` and `files` succeeded.

## A push to `main` whose content has been tested

Decided by the owner on 2026-12-28 (#487): the full run after a merge is skipped when the content on `main` is exactly what the pull request has tested. `scripts/ci-tested.sh`, run by the job `files`, decides, and its log says why.

A run of a ready pull request records the git tree that it checked out, which is GitHub's merge for that run and not the head of the branch, as the name of an artifact (`tested-tree-<tree>`, the job `record`). No job waits for that one: when it fails, `gate` is not touched and `main` runs everything. On `main` the clippy and test jobs are skipped only when all of this is sure:

- the pushed commit is the merge of one pull request into `main`, from a branch of this repository;
- a run of `ci.yml` for the head of that pull request recorded the same tree;
- in that run clippy, both test parts and `gate` passed. A draft, a documents-only run and a run by hand never count.

Everything runs when there is any doubt, when GitHub does not answer, and when the push changes what the build cache is made of (`Cargo.lock`, `Cargo.toml`, the toolchain, `.cargo/`, `ci.yml`): then `main` has to save a new cache. `gate` on `main` names the run that it relies on. The token only reads. A run by hand and `dmg` are as before.

What this costs: an unstable test runs less often, so it shows itself less often.

## Only documents

Files in `docs/` and `design/` are documents. A file there that the code or a test reads is **not** a document in this sense, because a change of it can break a test: `docs/agent-context.md`, `docs/agent-guide.md`, `docs/agent-pipeline.md` and `docs/rename.md`. The list is in `scripts/ci-files.sh`. `tests/ci_runs.rs` looks for the names of documents in the code and fails when one is missing in the list.

`README.md`, `AGENTS.md` and everything else count as code.

Two differences have to contain only documents: what the pull request changes since its merge base with `main`, and what its merge changes on `main`. The second one shows a document that `main` has moved into the code meanwhile. A file that moves counts in both places. A link or a submodule is not a document. The base is taken from the merge that GitHub makes for the run, because the one that the event names can be older. Everything runs when there is any doubt: no answer from git, no merge base or more than one, no changed file, a hidden file, or a name with unusual characters.

This applies only to pull requests into `main`. A pull request into another branch can be pointed at `main` later, and its green `gate` would then also stand for the code of that other branch.

The search for the old name reads the documents too, so it runs in every run. It needs only `git`, `rustc` and the files: `scripts/ci-names.sh` compiles `tests/names.rs` without the crate, so that file uses only the standard library.

## When something goes wrong

- **Everything runs although only documents change:** the log of the job `files` names the first reason, for example `everything runs: README.md is not only a document`. `gh run view --log` can leave a job out. Then take its number from the first command and its log from the second:

      gh run view <run id> --json jobs --jq '.jobs[] | "\(.databaseId) \(.name)"'
      gh api repos/{owner}/{repo}/actions/jobs/<job number>/logs

- **`gate` is red although every test passed:** look at `files` and `linux`. Repeat the failed jobs with `gh run rerun <run id> --failed`.
- **A ready pull request waits for `gate` and no run is there:** GitHub starts no run while the branch has a conflict with its base. Resolve it and push.
- **There is no run at all for a commit:** `[skip ci]` and the like in a commit message stop it. Do not use them. A pull request then has no `gate` and waits, and in the message of a squash merge they leave `main` without a run.
- **The run was cancelled and nothing replaced it:** `gh run rerun <run id>`. A repeated run keeps the state of its start. The run of a draft stays the run of a draft; push, or make the pull request a draft and ready again.
