# Security Boundaries and Guarantees

This document describes Rusterm's public security boundaries, isolation mechanisms, and known limits as they exist today. The macOS user account (effective UID) is the primary trust boundary: Rusterm protects against other local users, accidental cross-profile or cross-instance actions, unsafe message injection, and unverified downloads, while processes running under the same macOS user share filesystem and local socket access.

> **Maintainer review required:** Changes to this document require maintainer review before marking a pull request ready.

## 1. Local sockets and peer UID checks

- **Socket locations and mode**: the control socket (`/tmp/rusterm-ctl-<uid>.sock`) and PTY daemon socket (`/tmp/rusterm-pty-<uid>.sock`), plus Preview equivalents, are bound with mode `0600` (`src/control.rs`, `src/daemon.rs`).
- **Path checks before bind/connect**: `src/control.rs` (`prepare_socket_path`) and `src/peer.rs` (`check_path`) refuse symbolic links, non-socket files, and paths owned by a different UID. Stale sockets are cleaned up only when owned by the current UID and unreachable; on `Drop`, a socket is removed only if its `(st_dev, st_ino)` matches.
- **Peer identity check**: both servers and clients call `getpeereid` (`src/peer.rs`, `check_peer`) and drop or refuse any connection whose peer UID does not match `geteuid()`. Because a path in `/tmp` can change between inspection and `connect`, the peer check on the live connection is the authoritative check.
- **Framing limits**: control socket requests are capped at `1 MiB` and `32` concurrent client threads (`src/control.rs`).

## 2. Caller scoping (`_caller`) and input permissions

- **Client-side injection**: the CLI and MCP server strip any incoming `_caller` argument and attach one from the tab's environment (`RUSTERM_SESSION_ID`, `RUSTERM_PROFILE_ID`) when `is_tab_owner` (`src/lib.rs:258-264`) accepts the target socket: either `RUSTERM_TAB_SOCKET` matches the target socket, or it is unset/empty (kept for compatibility with tabs created before the variable existed) (`src/cli.rs`, `add_caller`).
- **Server-side scoping**: `scoped_control` (`src/lib.rs:7062-7128`) checks that `_caller.session_id` exists and matches `_caller.profile_id`, resolves relative tab numbers, names, workspaces, and closed tabs inside the caller's profile, prevents a hidden tab from switching the visible profile (`profile.select`), and blocks changing global `config.auto_nudge` when multiple profiles exist.
- **Who may send input to whom**:
  - **Tab caller (`_caller` present)**: resolves relative targets in its own profile. `msg queue` and `msg next` require a present `_caller` matching an open tab (`verified_caller_sid`, `src/lib.rs:9177-9185`). `msg withdraw` checks the recorded `from_session_id` on the queued message (`src/lib.rs:8921`).
  - **External client (no `_caller`)**: follows the GUI's selected profile, an explicit `profile_id`, or the profile owning a referenced `tab_id` (`src/lib.rs:7078-7090`). `tab.focus` without `_caller` switches profile if no modal dialog is open (`src/lib.rs:7118-7124`).
  - **Broadcast (`msg.send` to `@all`)**: uses `caller_workspace` (or current workspace) and excludes `from_session_id`, private TTY tabs, and unstarted tabs (`src/lib.rs:8774-8808`). Neither `caller_workspace` nor `from_session_id` is bound to `_caller`, and MCP allows supplying both (`src/mcp.rs:1048-1054`).
  - **Private TTY tabs**: every control method naming a private TTY except `tab.status` is rejected (`src/lib.rs:7292-7307`).
  - See [control-plane.md](control-plane.md) for the full RPC summary.
- **Cross-instance isolation**: `instance_socket` (`src/lib.rs`) prevents an inherited default socket from the opposite channel (Release vs. Preview) from redirecting a CLI or window.
- **Limit**: this scoping prevents accidental cross-profile and cross-instance operations by agents and scripts; all processes running as the same macOS user still share local socket and filesystem access.

## 3. Private TTY isolation

`rusterm tty -- PROGRAM [ARGS...]` runs an interactive command (such as login) in a temporary foreground tab (`src/tty.rs`).

- **Excluded from state**: private TTY tabs (`tty_parent.is_some()`) are omitted from saved layouts, restart restore, the closed-tab undo list, and Auto-Ask.
- **Control plane restrictions**: `tab.list` still includes private TTY tab metadata without reading live terminal state (`src/lib.rs:7607, 7634-7647, 8112-8135`). Among methods that name a private TTY directly, only `tab.status` is allowed; reading screen contents, sending messages or input, `tab.close`, `tab.focus`, and `tab.move` are refused.
- **Status-only return channel**: no terminal bytes are forwarded back to the calling CLI; only exit status (`code`, `signal`, or `cancelled`) is returned. Closing the tab cancels (`130`); startup/connection errors exit `125` without retrying.
- **Profile inheritance**: inherits the calling tab's profile and authentication source, and requires matching profile when opening via `tty.run` (`src/lib.rs`).

## 4. Credentials, Keychain, environment stripping, and `__claude-key`

- **Claude API key storage and delivery**: Rusterm's managed Claude API keys are never placed in daemon spawn/layout metadata or sent as environment values on the daemon wire; `rustermd` receives only non-secret profile bindings (`profile_id`, `auth_source`). API keys are stored in the macOS Keychain under the pinned service `com.faberline.rusterm.claude-api` (`src/names.rs`, `src/auth.rs`). Note that `rustermd` does transport interactive terminal input (`WriteUser`) and control input (`SendControlInput`) (`src/daemon.rs:294-303, 1822-1843`), so sensitive data typed into a terminal passes over the local `0600` daemon socket.
- **Private profile directories**: custom profile folders live under `~/.rusterm/profiles/<id>/claude` (fixed `names::cli!()` in `src/profiles.rs:74-81` and `src/names.rs:20-23`, so Release and Preview share a custom profile folder if both use the same profile ID; see [lifecycle-and-state.md](lifecycle-and-state.md)). Folders are created with mode `0700`; Rusterm re-applies `0700` on use and refuses symlinks or directories owned by another user (`src/auth.rs`, `private_dir_of`).
- **Environment stripping**: custom profile tabs strip every inherited `ANTHROPIC_*` variable and conflicting provider/auth variables listed in `CONFLICTS` (`src/auth.rs`), both at shell launch and again in the profile's `claude` launcher before exec. Default profile keeps the user's environment.
- **Limits**: calling another `claude` binary by full path or alias bypasses the profile launcher. Claude Code also applies `env` entries from its own settings files, which Rusterm does not modify.
- **`__claude-key` helper checks**: the internal `__claude-key` entrypoint (`src/auth.rs`) outputs a key only when all checks pass: valid API-key binding, `ANTHROPIC_BASE_URL` equals `https://api.anthropic.com`, `CLAUDE_CONFIG_DIR` matches the profile directory, the profile is listed in `workspaces.json` (or `hive-preview-workspaces.json`), the parent process matches the installed `claude` binary (`helper_parent` / `same_install`), stdout is not a terminal, and no extra arguments are passed.

## 5. Input-injection and bidirectional-text guards

- **Display sanitization**: UI previews strip control and direction characters, with exact sets varying by site: queued messages (`src/msg_queue_view.rs`), inspector text (`src/inspector.rs`), and links (`src/links.rs`) strip `U+200E`, `U+200F`, `U+202A`–`U+202E`, and `U+2066`–`U+2069` (with `msg_queue_view` also stripping controls except `\n`, plus `U+2028`–`U+2029`); question validation in `src/ask.rs:214-232, 242-245` refuses control characters, `U+2028`–`U+2029`, `U+202A`–`U+202E`, and `U+2066`–`U+2069`, and does not refuse `U+200E` or `U+200F`.
- **Codex shell-mode guard**: `src/deliver_codex.rs` prepends a leading space to messages beginning with `!` so Codex does not enter shell mode, refuses multi-line `/` commands (which Codex would truncate), and appends a trailing space so `@`/`$` completion menus do not consume Enter.
- **Delivery gating**: for supported reporting agents (when not at a shell prompt), delivery requires bracketed paste (for Claude Code), checks the input box for existing user drafts or open prompts/menus, and never bypasses permissions or folder-trust dialogs (`src/deliver.rs`, `src/deliver_agent.rs`, [message-and-draft.md](message-and-draft.md)). For shells and unreported programs, `msg.send` falls through to `as_before` (`src/deliver.rs:705-725, 1214-1241`), which writes directly without requiring bracketed paste or checking the input box.
- **Human-only steering**: neither CLI nor MCP can steer a message into a running turn (`src/msg_queue.rs`, [message-queue.md](message-queue.md)).

## 6. Auto-Ask Judge routing and fallback

- **Heuristic classifier**: `HeuristicQuestionClassifier` (`src/auto_nudge.rs`) evaluates strict exclusions first (manual command checklists, explicit fallback explanations, polite sign-offs) and defaults to `Decision::no(...)` when no actionable question matches.
- **LLM Judge error fallback**: when the LLM judge returns an error (or times out/fails), `src/auto_nudge.rs:746-755` re-runs `HeuristicQuestionClassifier` and **may still send a nudge** (`type_line` at `src/auto_nudge.rs:910-912`) if the heuristic says `should_nudge`. `JudgeFailure::Busy` and `JudgeFailure::Gateway` suppress only the failure notice (`silent`), not the rule-based fallback. See [auto-nudge.md](auto-nudge.md#when-the-judge-does-not-answer).
- **Never answers permissions**: Auto-Ask never answers permission prompts, folder-trust prompts, or private TTY tabs.

## 7. Hive check sandbox

When Hive runs a project check command (`src/hive/worker.rs`), it wraps execution in `/usr/bin/sandbox-exec` with `CHECK_POLICY`:

- Denies all network access (`deny network*`).
- Denies all file writes except the job's worktree (`WORK`), private `0700` scratch directory (`SCRATCH`), and `/dev/null`.
- Denies reads on sensitive user directories (`PROFILES` under `~/.rusterm/profiles`, using fixed `names::cli!()` in `src/hive/worker.rs:134-137`, plus `~/.claude`, `~/.codex`, `~/.gemini`, `~/.ssh`, `~/.aws`, `~/Library/Keychains`, and the Hive root), with explicit read exceptions for `WORK` and `SCRATCH` (`src/hive/worker.rs:109-114`).
- Runs with `TMPDIR` and `CARGO_TARGET_DIR` inside `SCRATCH`, and `CI=1`.
- **Limit**: this sandbox restricts project check commands in Hive; interactive terminal tabs run with the user's normal environment (and any sandbox configured by an agent CLI itself).

## 8. Signing and self-update verification

- **Bundle signing checks (source install vs. self-update)**:
  - **Source install (`scripts/bundle-app.sh:1139-1142`)**: signs `Contents/Helpers/rush` with identifier `com.faberline.rush`, signs the app bundle **without** `--deep` (preserving the helper's identifier), and verifies with `codesign --verify --deep --strict`. It does not run a designated-requirement `cdhash` check.
  - **Self-update (`src/update.rs:913-933`)**: uses the same signing order and `--verify --deep --strict`, and additionally checks that the designated requirement of both the app and `Contents/Helpers/rush` does not contain `cdhash` when signing with a certificate identity.
- **Update integrity checks**: `rusterm update` (`src/update.rs`) fetches the release `.dmg`, its `.sha256` file, and `rush.pair`. Before mounting, it verifies the exact SHA-256 digest and filename, checks that `rush.pair` names `v<version>` with a 40-character hexadecimal commit, and verifies the mounted app without executing anything from the image.
- **Bundled Rush copy checks**: at startup, `src/app_rush.rs` verifies `Contents/Resources/rush.sha` before and after reading the binary, refuses symlinks or group/world-writable directories, writes to a temporary file with `fsync`, verifies SHA-256, and renames atomically.
- **Offline verification**: `scripts/check-app.sh` and `scripts/check-dmg.sh` verify signatures, `arm64` architecture, helper identifier, and `rush.sha` against `rush.pair`. See [release-dmg.md](release-dmg.md) and [update.md](update.md).

## Related documents

- [control-plane.md](control-plane.md) — Socket protocol, CLI commands, and MCP scoping details.
- [private-tty.md](private-tty.md) *(zh-Hant)* — Redirects to private TTY isolation above.
- [lifecycle-and-state.md](lifecycle-and-state.md) — Channel isolation and mixed-version compatibility.
- [bundled-rush.md](bundled-rush.md) *(zh-Hant)* — Bundled Rush copy verification, signing, and builder-path stripping.
- [update.md](update.md) *(zh-Hant)* — `rusterm update` installation and rollback flow.
- [release-dmg.md](release-dmg.md) *(zh-Hant)* — Release DMG checks.
