# Security Boundaries and Guarantees

This document describes Rusterm's public security boundaries, isolation mechanisms, and known limits as they exist today. The macOS user account (effective UID) is the primary trust boundary: Rusterm protects against other local users, accidental cross-profile or cross-instance actions, unsafe message injection, and unverified downloads, while processes running under the same macOS user share filesystem and local socket access.

> **Maintainer review required:** Changes to this document require maintainer review before marking a pull request ready.

## 1. Local sockets and peer UID checks

- **Socket locations and mode**: the control socket (`/tmp/rusterm-ctl-<uid>.sock`) and PTY daemon socket (`/tmp/rusterm-pty-<uid>.sock`), plus Preview equivalents, are bound with mode `0600` (`src/control.rs`, `src/daemon.rs`).
- **Path checks before bind/connect**: `src/control.rs` (`prepare_socket_path`) and `src/peer.rs` (`check_path`) refuse symbolic links, non-socket files, and paths owned by a different UID. Stale sockets are cleaned up only when owned by the current UID and unreachable; on `Drop`, a socket is removed only if its `(st_dev, st_ino)` matches.
- **Peer identity check**: both servers and clients call `getpeereid` (`src/peer.rs`, `check_peer`) and drop or refuse any connection whose peer UID does not match `geteuid()`. Because a path in `/tmp` can change between inspection and `connect`, the peer check on the live connection is the authoritative check.
- **Framing limits**: control socket requests are capped at `1 MiB` and `32` concurrent client threads (`src/control.rs`).

## 2. Caller scoping (`_caller`) and profile boundaries

- **Client-side injection**: the CLI and MCP server strip any incoming `_caller` argument and attach one from the tab's environment (`RUSTERM_SESSION_ID`, `RUSTERM_PROFILE_ID`) only when `RUSTERM_TAB_SOCKET` matches the target socket (`src/cli.rs`, `add_caller`; `src/lib.rs`, `is_tab_owner`).
- **Server-side scoping**: `scoped_control` (`src/lib.rs`) checks that `_caller.session_id` exists and matches `_caller.profile_id`, resolves relative tab numbers, names, workspaces, and closed tabs inside the caller's profile, and prevents a hidden tab from switching the visible profile (`profile.select`).
- **Tab-only queue commands**: `msg queue` and `msg next` require a present `_caller` matching an open tab (`verified_caller_sid` in `src/lib.rs`); only the sender may withdraw its own queued message.
- **Cross-instance isolation**: `instance_socket` (`src/lib.rs`) prevents an inherited default socket from the opposite channel (Release vs. Preview) from redirecting a CLI or window.
- **Limit**: this scoping prevents accidental cross-profile and cross-instance operations by agents and scripts; all processes running as the same macOS user still share local socket and filesystem access.

## 3. Private TTY isolation

`rusterm tty -- PROGRAM [ARGS...]` runs an interactive command (such as login) in a temporary foreground tab (`src/tty.rs`).

- **Excluded from state**: private TTY tabs (`tty_parent.is_some()`) are omitted from saved layouts, restart restore, the closed-tab undo list, and Auto-Ask.
- **Control plane restrictions**: control RPCs can query a private TTY only via `tab.status`. Reading screen contents, sending messages or input, `tab.close`, `tab.focus`, and `tab.move` are refused.
- **Status-only return channel**: no terminal bytes are forwarded back to the calling CLI; only exit status (`code`, `signal`, or `cancelled`) is returned. Closing the tab cancels (`130`); startup/connection errors exit `125` without retrying.
- **Profile inheritance**: inherits the calling tab's profile and authentication source, and requires matching profile when opening via `tty.run` (`src/lib.rs`).

## 4. Credentials, Keychain, environment stripping, and `__claude-key`

- **No secrets on the daemon wire**: `rustermd` receives only non-secret profile bindings (`profile_id`, `auth_source`). API keys are stored in the macOS Keychain under the pinned service `com.faberline.rusterm.claude-api` (`src/names.rs`, `src/auth.rs`).
- **Private profile directories**: custom profile folders are created with mode `0700`; Rusterm re-applies `0700` on use and refuses symlinks or directories owned by another user (`src/auth.rs`, `private_dir_of`).
- **Environment stripping**: custom profile tabs strip every inherited `ANTHROPIC_*` variable and conflicting provider/auth variables listed in `CONFLICTS` (`src/auth.rs`), both at shell launch and again in the profile's `claude` launcher before exec. Default profile keeps the user's environment.
- **Limits**: calling another `claude` binary by full path or alias bypasses the profile launcher. Claude Code also applies `env` entries from its own settings files, which Rusterm does not modify.
- **`__claude-key` helper checks**: the internal `__claude-key` entrypoint (`src/auth.rs`) outputs a key only when all checks pass: valid API-key binding, `ANTHROPIC_BASE_URL` equals `https://api.anthropic.com`, `CLAUDE_CONFIG_DIR` matches the profile directory, the profile is listed in `workspaces.json` (or `hive-preview-workspaces.json`), the parent process matches the installed `claude` binary (`helper_parent` / `same_install`), stdout is not a terminal, and no extra arguments are passed.

## 5. Input-injection and bidirectional-text guards

- **Display sanitization**: UI previews and inspectors strip ASCII/Unicode control characters (preserving `\n` where multi-line) and bidirectional/direction-override characters (`U+200E`, `U+200F`, `U+2028`, `U+2029`, `U+202A`–`U+202E`, `U+2066`–`U+2069`) before rendering queued messages (`src/msg_queue_view.rs`), questions (`src/ask.rs`), inspector text (`src/inspector.rs`), and links (`src/links.rs`).
- **Codex shell-mode guard**: `src/deliver_codex.rs` prepends a leading space to messages beginning with `!` so Codex does not enter shell mode, refuses multi-line `/` commands (which Codex would truncate), and appends a trailing space so `@`/`$` completion menus do not consume Enter.
- **Delivery gating**: automated message delivery requires bracketed paste, checks the input box for existing user drafts or open prompts/menus, and never bypasses permissions or folder-trust dialogs (`src/deliver.rs`, `src/deliver_agent.rs`, [message-and-draft.md](message-and-draft.md)).
- **Human-only steering**: neither CLI nor MCP can steer a message into a running turn (`src/msg_queue.rs`, [message-queue.md](message-queue.md)).

## 6. Auto-Ask Judge fail-closed routing

- **Heuristic classifier**: `HeuristicQuestionClassifier` (`src/auto_nudge.rs`) evaluates strict exclusions first (manual command checklists, explicit fallback explanations, polite sign-offs) and defaults to `Decision::no(...)` when no actionable question matches.
- **LLM Judge failures**: errors or unavailable results from the judge fail closed (no nudge is sent); `Busy` and `Gateway` failures remain silent.
- **Never answers permissions**: Auto-Ask never answers permission prompts, folder-trust prompts, or private TTY tabs.

## 7. Hive check sandbox

When Hive runs a project check command (`src/hive/worker.rs`), it wraps execution in `/usr/bin/sandbox-exec` with `CHECK_POLICY`:

- Denies all network access (`deny network*`).
- Denies all file writes except the job's worktree (`WORK`), private `0700` scratch directory (`SCRATCH`), and `/dev/null`.
- Denies reads on sensitive user directories (`PROFILES` under `~/.<channel>/profiles`, `~/.claude`, `~/.codex`, `~/.gemini`, `~/.ssh`, `~/.aws`, `~/Library/Keychains`, and the Hive root).
- Runs with `TMPDIR` and `CARGO_TARGET_DIR` inside `SCRATCH`, and `CI=1`.
- **Limit**: this sandbox restricts project check commands in Hive; interactive terminal tabs run with the user's normal environment (and any sandbox configured by an agent CLI itself).

## 8. Signing and self-update verification

- **Bundle signing order**: `scripts/bundle-app.sh` and `src/update.rs` sign `Contents/Helpers/rush` first with identifier `com.faberline.rush`, then sign the app bundle **without** `--deep` (so the helper's identifier is preserved), and verify with `codesign --verify --deep --strict`. When signed with a certificate identity, the designated requirement is checked to ensure it does not fall back to `cdhash`.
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
