# Lifecycle, Compatibility, and Channel Isolation

This document describes Rusterm's tab lifecycle (what survives and what is lost across each event), mixed-version compatibility rules between the window, `rustermd`, and Rush, and Release vs. Preview channel isolation. Deeper rationale and implementation history stay in the linked docs.

## Tab lifecycle (kept vs. lost)

| Stage | What is kept | What is lost or reset | Notes and source |
| --- | --- | --- | --- |
| **Open / staggered start** | Saved tab metadata, pane name, folder, branch (read from checkout), saved conversation IDs (`claude`, `agy`), queued messages if loaded from `msg-queue-restart.json`, and parked status until the shell starts. | Live PTY and scrollback do not exist yet; a tab not yet shown has no running shell or process. | The shown tab and pinned tabs start with the window (up to `4` pinned tabs per group, `GROUP_WAITS = 10 s`). Other saved tabs start on first show (`src/start_on_show.rs`, [restart-window.md](restart-window.md)). |
| **Close and undo grace** | Backing PTY, live terminal screen/scrollback, and session entry stay parked in `Sessions` for `DEFAULT_UNDO_GRACE` (`60 s`), up to `MAX_CLOSED_TABS` (`20`) closed entries. Reopening within grace restores the live tab. | When undo grace expires on an entry still in the list, the live PTY ends while metadata may remain for reopening. When the 21st tab closes, `push_closed_tab` (`src/lib.rs:2168-2178`) drops the oldest `ClosedTab` entry from the undo list altogether and `src/lib.rs:5388-5389` calls `sessions.hard_close` on its parked PTY, so it can no longer be reopened from the undo list. | `src/sessions.rs`, `src/closed_tabs.rs`, `src/lib.rs` (`push_closed_tab`). |
| **Detach / reattach** | `rustermd` owns every PTY master FD, screen, scrollback, OSC 7501 status, `user_input_seq`, and `RushBridge`. Dropping the window/client UDS connection sends no `SIGHUP`; reattaching restores live output and state. | Nothing in the daemon-owned session is lost. Only the window's in-memory UI state (for example scroll position, open overlays, or non-persisted view state) resets if the window exits. | `src/daemon.rs`, `src/daemon_client.rs`, [architecture.md](architecture.md), [window-and-rustermd.md](window-and-rustermd.md). |
| **Window restart** | Live `rustermd` sessions stay running and reattach without restarting shells. Queued messages persist atomically to `0600` `msg-queue-restart.json` (guarded by `msg-queue-restart.lock`) when the window keeps a saved layout file (`file` is `Some`). | Any message that was already in flight across the restart becomes `failed` (`outcome: unknown`) and is never resent. Without a saved layout file or lock, queued messages exist only in memory and are lost on exit. | New window waits up to `2 s` off the UI thread for the exiting window's lock. See [restart-window.md](restart-window.md) and [message-queue.md](message-queue.md). |
| **Daemon protocol upgrade** | Saved tab file, workspace definitions, and resumable `claude` / `agy` conversation IDs (when valid and allowed by resume guards). | Running shells, live PTYs, scrollback, and in-memory state of the old `rustermd` end when the user confirms stopping the old daemon. Non-resumable tabs (including `agy` tabs without a saved conversation ID) lose their running session; the upgrade dialog names lost `agy` tabs. | Triggered when `DAEMON_PROTOCOL_VERSION` differs (`src/daemon_upgrade.rs`). Background Claude service processes and `sessions/<pid>.json` jobs that are designed to outlive their tab are excluded from `.stopping` (`src/daemon_client.rs`). |
| **Stop all** | Saved tab layout and resumable `claude` / `agy` conversation IDs. | All live tabs and their running programs end after `STOP_GRACE` (`10 s`, hard cap `STOP_LIMIT = 20 s` in `src/daemon.rs`; window wait cap `STOP_TIMEOUT = 30 s` in `src/daemon_client.rs`). Non-resumable shells and `agy` tabs without a saved ID are lost (named before stopping). | `src/daemon.rs`, `src/daemon_client.rs`, [restart-window.md](restart-window.md). |
| **Claude / Agy resume guards** | A conversation confirmed unused is resumed automatically. **Claude** (`src/resume_guard.rs`): checks process table, open files, and transcript state; transcripts written within `RECENT` (`60 s`) are watched for `WATCH` (`2 s`). **Agy** (`src/resume_once.rs:169-176`, `src/agy_resume.rs:75-98`): checks conversation DB file existence and `presence/<id>.lock` lock state (`Free`, `Elsewhere`, `Missing`, `Unknown`) without Claude's transcript watch window. | **Claude**: `Held` or `Unknown` (process table error, unreadable file, or ambiguity) blocks resume; an error or empty process table is never treated as free. **Agy**: `Missing`, `Elsewhere`, or `Unknown` blocks resume. | `src/resume_guard.rs`, `src/resume_once.rs`, `src/agy_resume.rs`. |

## Version compatibility matrix

### Window and CLI vs. `rustermd`

Current wire protocol: `DAEMON_PROTOCOL_VERSION = 2` (`src/daemon.rs`).

| Combination | Behavior | Details |
| --- | --- | --- |
| **Same protocol version** (`client == daemon == 2`) | **Runs normally** | `DaemonClient::connect` verifies `Hello` (`protocol_version`). Additive optional fields use `#[serde(default)]` in `src/daemon.rs` for same-protocol forward/backward tolerance. |
| **Different protocol version** (`client != daemon`) | **Refuses normal attach; upgrade flow required** | Normal `connect` returns `protocol version mismatch`. The window opens the daemon-upgrade dialog (`src/daemon_upgrade.rs`), which connects via `DaemonClient::connect_any_version` (`src/daemon_client.rs`) — used only for `status` and `shutdown`, whose messages stay stable across protocols. Running tabs keep working until the user confirms stop-all/restart. |
| **Previous `rustermd` is stopping** (`.stopping` present) | **Waits while stop is active** | `still_ending_within` (`src/daemon_client.rs:211-249`) checks recorded PIDs (`started_us`), record age (`SETTLE` / `STOP_TIMEOUT`), and whether the socket answers. While the recorded daemon is alive, it waits during `SETTLE` or when the socket does not answer. While recorded programs are alive within `limit`, it leaves `.stopping` in place and returns `true` when the socket cannot be connected or `false` when another daemon accepts connections (`src/daemon_client.rs:240-246`). Otherwise it removes `.stopping` and returns `false`. `.reopen` coordinates windows reopening after the stop (`CLAIM = 10 s`). |
| **No `rustermd` running** | **Spawns new daemon** | `connect_or_spawn` starts `rusterm daemon serve --socket <socket_path>` and waits up to `AUTO_SPAWN_TIMEOUT` (`5 s`, polling every `30 ms`). |
| **Daemon unreachable / spawn fails** | **Depends on failure kind** | `src/start_window.rs:65-82` distinguishes `Asked::Refused` (untrusted socket — no in-process fallback), `Asked::Silent` (something listens but fails to respond — no in-process fallback, avoiding double Claude resume), and `Asked::Alone` (nothing listens / spawn fails — degrades to in-process sessions, capped at the window's open-file limit; see [performance-and-troubleshooting.md](performance-and-troubleshooting.md)). |

### App vs. Rush

Paired version is pinned in `rush.pair` (`tag=v0.9.5`).

| Combination | Behavior | Details |
| --- | --- | --- |
| **Bundled `Contents/Helpers/rush` matches `rush.pair`** | **Runs normally from immutable copy** | At startup the app copies the bundled binary to `~/.<channel>/rush/bin/<commit>-<sha256-12>/rush`, verifies SHA-256 and `Contents/Resources/rush.sha`, `fsync`s, and atomically renames (`src/app_rush.rs`). Running apps keep using their own copy even if the app bundle is replaced or moved. |
| **App updated while old `rush --daemon` is busy** | **Runs old daemon; hands over when idle** | `src/rush_supervisor.rs` runs on the single `RushBridge` polling thread (compare every `30 s`). Handover waits until the daemon is idle (`STEP = 5 s`, `READY = 10 s`, backoff `60 s / 600 s / 3600 s`). If handover fails or is late, it attempts to roll back to the previous daemon and records restored = true\|false (`src/rush_supervisor.rs:330-335, 506-522`). Rollback is not guaranteed: when `restored` is `false`, the panel reports `Unavailable` instead of `Mismatch` (failed) or `Update pending` (late). |
| **Chained upgrade (A → B → C) while A stays busy** | **Degrades to `Restart required`** | Each copy records only one `rush.previous` (`src/app_rush.rs` `keep_previous`). If C's `rush.previous` is B while A is still running, the supervisor leaves A running and shows `Restart required` ([bundled-rush.md](bundled-rush.md)). |
| **Bundled copy missing or rejected (e.g. `cargo run`, checksum/symlink error)** | **Falls back down search order** | Lookup order: `RUSTERM_SHELL`, bundled app Rush copy, `~/.local/bin/rush`, `PATH` (skipping Rusterm shim folders), `$SHELL`. |

## Release vs. Preview channel isolation

Channel selection comes from executable name (`rusterm` vs. `rusterm-preview`, or `RUSTERM_HIVE_PREVIEW=1` for `rusterm-hive` in `src/lib.rs` `channel` and `src/names.rs`).

| Resource | Isolation | Release (Stable) | Preview (Beta) |
| --- | --- | --- | --- |
| **App bundle path** | Isolated | `~/Applications/Rusterm.app` | `~/Applications/Rusterm Preview.app` |
| **Bundle ID** | Isolated | `com.faberline.rusterm` | `com.faberline.rusterm.preview` |
| **CLI executable** | Isolated | `rusterm` | `rusterm-preview` |
| **App data directory** | Isolated | `~/Library/Application Support/rusterm/` | `~/Library/Application Support/rusterm-preview/` |
| **Rush runtime / short socket dir** | Isolated | `~/.rusterm/rush/` (and `~/Library/Application Support/rusterm/rush/`) | `~/.rusterm-preview/rush/` (and `~/Library/Application Support/rusterm-preview/rush/`) |
| **Control & PTY sockets** | Isolated | `/tmp/rusterm-ctl-<uid>.sock`, `/tmp/rusterm-pty-<uid>.sock` | `/tmp/rusterm-preview-ctl-<uid>.sock`, `/tmp/rusterm-preview-pty-<uid>.sock` |
| **Daemon (`rustermd`) & Rush runtime dir** | Isolated | Separate process, socket, `rush/bin`, `rush/shims`, and `daemon.pid` per channel | Separate process, socket, `rush/bin`, `rush/shims`, and `daemon.pid` per channel |
| **Workspace layout file** | Isolated | `workspaces.json` in `~/Library/Application Support/rusterm/` | `workspaces.json` in `~/Library/Application Support/rusterm-preview/` (`hive-preview-workspaces.json` is used only when `RUSTERM_HIVE_PREVIEW=1` for the Hive preview launcher, `src/lib.rs:3629-3635`) |
| **Default Claude config (`~/.claude/`)** | **Shared** | `~/.claude/` | `~/.claude/` — do not resume the same Claude conversation in both channels |
| **Custom profile directories** | **Shared** (same profile ID) | `~/.rusterm/profiles/<id>/claude` (fixed `names::cli!()` in `src/profiles.rs:74-81`, `src/names.rs:20-23`) | `~/.rusterm/profiles/<id>/claude` — same path whenever both channels share a profile ID |
| **Keychain service name** | **Shared** | `com.faberline.rusterm.claude-api` (`src/names.rs`) | `com.faberline.rusterm.claude-api` (same pinned constant) |
| **Standalone Rush binary** | **Shared** | `~/.local/bin/rush` (installed by stable `bundle-app.sh`) | Uses bundled copy first; falls back to `~/.local/bin/rush` only if bundled copy is unavailable |

`instance_socket` (`src/lib.rs`) rewrites an inherited default socket from the opposite channel back to the current channel's default socket, while leaving explicit custom socket paths untouched. When `RUSTERM_TAB_SOCKET` does not match the target socket, the CLI omits `_caller` (`src/cli.rs:60-78`), so the target instance treats the request as an external client and can still act on its tabs (`src/lib.rs:7078-7090`). Tabs created before `RUSTERM_TAB_SOCKET` existed (unset/empty) keep their previous behavior (`src/lib.rs:258-264`).

## Related documents

- [architecture.md](architecture.md) — Processes, sockets, spawn/death, and guarantees.
- [window-and-rustermd.md](window-and-rustermd.md) — Window mirror and `rustermd` transport.
- [restart-window.md](restart-window.md) — Restart, update prompt, and restore-on-show flow.
- [bundled-rush.md](bundled-rush.md) *(zh-Hant)* — Bundled Rush copy checks, signing, and licensing.
- [rush-upgrade.md](rush-upgrade.md) *(zh-Hant)* — Rush pairing and daemon upgrade workflow.
- [message-queue.md](message-queue.md) — Restart persistence for queued messages (`msg-queue-restart.json`).
