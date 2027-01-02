# AGENTS.md

## What Rusterm is

Rusterm is a macOS terminal app written in Rust that manages many AI agents. Each tab is a working folder plus a program (`claude`, `codex`, `agy` or a shell), and tabs are grouped into workspaces. It is built on Weave (`weave-desktop`, experimental) and the Surface component library. See README.md for the details.

## Order of work for each change

Every iteration follows these six steps, in this order. A step is done before the next one starts.

1. **Epic and issues.** Each iteration has a GitHub epic with its goal, scope and order of work, and sub-issues with acceptance criteria that a test can check. Look for an open epic and open issues that already cover the work before you create new ones.
2. **Docs.** Write or update the spec, the design and the reasons for important decisions in `docs/`, and in README.md if it is affected.
3. **Claude Design.** If the change is visible to the user, update the Claude Design canvas "Rusterm Design" first: https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy (one artboard for each screen; the artboard links are in `docs/auto-nudge.md`, `docs/md3-adoption.md` and `docs/system-metrics.md`). New screens go on a Next page, the pull request that builds a screen moves it to Current, and a release that changes a screen keeps a snapshot in `design/<tag>/`, as [docs/design-versions.md](docs/design-versions.md) says. The user approves the design before step 4. A change with no visible effect skips this step, and the pull request says so. The Stitch project is only a reference now and is not updated.
4. **TDD.** Write the tests first, from the acceptance criteria. Run them and confirm that they fail because the behavior is missing. Commit the tests, then write the code until they pass. Do not weaken or remove a test to make it pass. A bug fix starts with a test that shows the bug. A documentation-only change needs no TDD.
5. **Review.** Someone who did not write the change (another person or another session) checks the diff, the tests, the local check evidence (when code changes), and steps 1 to 4. Problems are fixed before the review counts as passed. A documentation-only change needs a review too.
6. **Merge.** Merge only after the required `gate` check (with `local-checks` evidence for code pull requests; see [docs/ci.md](docs/ci.md)) and the review have passed.

Closing issues, the 1.0.0 tag, deployments, repo settings and rulesets stay with the user.

## Documentation sync

When a pull request changes invisible runtime behavior, update the canonical doc in the **same PR** (link to it instead of duplicating text elsewhere):

| Changed area | Update this doc |
| --- | --- |
| Processes, sockets, spawn/death, Hive entrypoint | [docs/architecture.md](docs/architecture.md) |
| Added, renamed, or superseded `docs/*.md` file | [docs/README.md](docs/README.md) |

Additional canonical docs will be added to this table once written (#523–#527).

**Reviewer checklist**:
1. Did the diff alter any area above without updating its canonical doc? ("No invisible behavior change" excuses `docs/architecture.md`, not `docs/README.md` when a `docs/*.md` file is added, renamed, or superseded.)
2. Does the PR keep one canonical source (links elsewhere, no copied tables or code)?
3. Are new or changed docs in present tense, free of local paths, personal data, IDs, keys, and undisclosed security issues?
4. Does `./scripts/ci-docs.sh` pass?

## Build and test

- The toolchain is pinned in `rust-toolchain.toml` (1.99.1). Only rustup's `cargo` reads that file.
- GitHub Actions runs only the Linux checks (`cargo fmt --all -- --check`, `./scripts/ci-names.sh`, `./scripts/ci-docs.sh`, and `./scripts/ci-files.sh`) on pull requests and pushes to `main`. Clippy (`cargo clippy --workspace --all-targets --locked -- -D warnings`, default and `--features devtools`) and the full test suite (`scripts/test-part.sh 1` and `2`, matching `cargo test --workspace --locked`) run locally via `./scripts/check-local.sh`, which posts the evidence comment and sets the `local-checks` commit status. There is no coverage threshold. A test must not share a fixed folder, socket or port with another file; see [docs/ci.md](docs/ci.md).
- No test uses the home folder of the person who runs it. A new file in `tests/` includes `tests/support/home.rs`, and a program that must not inherit the environment is started with `alone()` from there, not with `env_clear()`. See [docs/test-homes.md](docs/test-homes.md).
- Run `./scripts/check-local.sh` on a clean checkout containing the newest `origin/main` for the newest PR commit before marking a code pull request ready (or after pushing to a ready one). A ready pull request that changes only documents needs no `local-checks` status. To run clippy and both test parts on GitHub macOS runners by hand: `gh workflow run ci --ref <branch>`. See [docs/ci.md](docs/ci.md).
- Development run: `cargo run`. When Cargo's `build.build-dir` is set per checkout, no `--target-dir` is needed. If a target dir is needed, use the folder of this checkout: `cargo run --target-dir /tmp/cargo-target/rusterm-<worktree or main>`.
- Install the app, `rush` and the `rusterm` CLI with `./scripts/bundle-app.sh`. Use `--skip-build` to package an existing release binary. `./scripts/bundle-app.sh --print-target-dirs` prints the target folders of this checkout without building.
- Signing: the script signs `Rusterm.app` and `~/.local/bin/rush` with the identity in `RUSTERM_SIGN_IDENTITY` (default `Rusterm Local Signing`). It falls back to ad-hoc signing with a warning when the identity is not in the keychain. Keep a fixed identity: macOS ties privacy grants to the designated requirement, and an ad-hoc signature changes it with every build, so the grants are asked again. Create the identity once with `./scripts/create-signing-identity.sh`; the install never creates it. `./scripts/bundle-app.sh --print-sign-identity` prints the identity that would be used, or `adhoc`. Do not create certificates or change the keychain from a test; the tests in `tests/bundle_signing.rs` stub `security` and `codesign` on `PATH`.
- Keep build output under `/tmp/cargo-target/`, as README.md describes. Each checkout uses its own folder, `/tmp/cargo-target/<repo>-<worktree or branch name>`, so two checkouts never share one.

## macOS 發行通道

Rusterm 只維護兩條發行線。每條線只有一個固定安裝位置。產品名稱是 **Rusterm**，Profile 是 App 內的帳號與工作區設定。

| 通道 | App 路徑 | Bundle ID | 執行檔與 CLI | 工作區資料夾 |
| --- | --- | --- | --- | --- |
| 正式版 | `~/Applications/Rusterm.app` | `com.faberline.rusterm` | `rusterm` | `~/Library/Application Support/rusterm/` |
| 測試版 | `~/Applications/Rusterm Preview.app` | `com.faberline.rusterm.preview` | `rusterm-preview` | `~/Library/Application Support/rusterm-preview/` |

- 日常安裝只留正式版。需要並排測試時才安裝 Preview。Beta 也指同一條 Preview 線。更新時沿用該通道的路徑與識別碼，避免產生其他可啟動副本。
- 兩條線的工作區、控制 socket、rustermd、Rush 執行目錄和 Hive 儲存分開。兩邊的 Default 都沿用使用者的 `~/.claude/`。切換通道時避免重複續接同一個 Claude 對話。
- 升正式版前，備份原 App 和工作區設定。App 備份用保留 bundle 的 ZIP。打包暫存放在不索引的目錄，完成後清掉本次建立的暫存，避免 Spotlight 出現重複圖示。
- 關閉視窗後仍可能有終端在執行。依使用者的指示保留或停止程序，未獲授權時保留執行中的工作。要求保持關閉時只做離線驗證。
- 發行用的 DMG 由 GitHub Actions 的 workflow `dmg` 建置並放到草稿 release，由使用者發佈（見 [docs/release-dmg.md](docs/release-dmg.md)）。它只建置正式版，不安裝任何東西。
- 依照 [Rusterm 發版技能](skills/rusterm/SKILL.md) 執行建置、安裝、DMG 打包與清理。各通道的正式指令記載於 [README](README.md#正式版測試版與本機-dmg)。
