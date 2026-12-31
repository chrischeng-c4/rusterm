# Lifecycle, Compatibility, and Channel Isolation

This document describes Rusterm's tab lifecycle (what survives and what is lost across each event), mixed-version compatibility rules between the window, `rustermd`, and Rush, and Release vs. Preview channel isolation. Deeper rationale and implementation history stay in the linked docs.

## Tab lifecycle (kept vs. lost)

| Stage | What is kept | What is lost or reset | Notes and source |
| --- | --- | --- | --- |
| **Open / staggered start** | Saved tab metadata, pane name, folder, branch (read from checkout), saved conversation IDs (`claude`, `agy`), queued messages if loaded from `msg-queue-restart.json`, and parked status until the shell starts. | Live PTY and scrollback do not exist yet; a tab not yet shown has no running shell or process. | The shown tab and pinned tabs start with the window (up to `4` pinned tabs per group, `GROUP_WAITS = 10 s`). Other saved tabs start on first show (`src/start_on_show.rs`, [restart-window.md](restart-window.md)). |
| **Close and undo grace** | Backing PTY, live terminal screen/scrollback, and session entry stay parked in `Sessions` for `DEFAULT_UNDO_GRACE` (`60 s`), up to `MAX_CLOSED_TABS` (`20`) closed entries. Reopening within grace restores the live tab. | After grace expires or when evicted past `20` entries, the live PTY ends; only saved metadata (and any saved conversation ID) can be reopened as a fresh shell/resume. | `src/sessions.rs`, `src/closed_tabs.rs`, `src/lib.rs` (`push_closed_tab`). |
| **Detach / reattach** | `rustermd` owns every PTY master FD, screen, scrollback, OSC 7501 status, `user_input_seq`, and `RushBridge`. Dropping the window/client UDS connection sends no `SIGHUP`; reattaching restores live output and state. | Nothing in the daemon-owned session is lost. Only the window's in-memory UI state (for example scroll position, open overlays, or non-persisted view state) resets if the window exits. | `src/daemon.rs`, `src/daemon_client.rs`, [architecture.md](architecture.md), [window-and-rustermd.md](window-and-rustermd.md). |
| **Window restart** | Live `rustermd` sessions stay running and reattach without restarting shells. Queued messages persist atomically to `0600` `msg-queue-restart.json` (guarded by `msg-queue-restart.lock`) when the window keeps a saved layout file (`file` is `Some`). | Any message that was already in flight across the restart becomes `failed` (`outcome: unknown`) and is never resent. Without a saved layout file or lock, queued messages exist only in memory and are lost on exit. | New window waits up to `2 s` off the UI thread for the exiting window's lock. See [restart-window.md](restart-window.md) and [message-queue.md](message-queue.md). |
| **Daemon protocol upgrade** | Saved tab file, workspace definitions, and resumable `claude` / `agy` conversation IDs (when valid and allowed by resume guards). | Running shells, live PTYs, scrollback, and in-memory state of the old `rustermd` end when the user confirms stopping the old daemon. Non-resumable tabs (including `agy` tabs without a saved conversation ID) lose their running session; the upgrade dialog names lost `agy` tabs. | Triggered when `DAEMON_PROTOCOL_VERSION` differs (`src/daemon_upgrade.rs`). Background Claude service processes and `sessions/<pid>.json` jobs that are designed to outlive their tab are excluded from `.stopping` (`src/daemon_client.rs`). |
| **Stop all** | Saved tab layout and resumable `claude` / `agy` conversation IDs. | All live tabs and their running programs end after `STOP_GRACE` (`10 s`, hard cap `STOP_LIMIT = 20 s` in `src/daemon.rs`; window wait cap `STOP_TIMEOUT = 30 s` in `src/daemon_client.rs`). Non-resumable shells and `agy` tabs without a saved ID are lost (named before stopping). | `src/daemon.rs`, `src/daemon_client.rs`, [restart-window.md](restart-window.md). |
| **Claude / Agy resume guards** | A conversation that no other live process holds (checked via process table, open files, and session transcript state) is resumed automatically in its tab. For transcripts written within `RECENT` (`60 s`), the guard watches for `WATCH` (`2 s`) before resuming. | If the guard answers `Held` (another process or background job owns the conversation) or `Unknown` (process table error, unreadable file, or ambiguity), the tab does **not** resume that conversation — avoiding two writers on one session. | `src/resume_guard.rs` (`Answer::Free`, `Held`, `Unknown`), `src/resume_once.rs`, `src/agy_resume.rs`. An error or empty process table is never treated as free. |

## Version compatibility matrix

### Window and CLI vs. `rustermd`

Current wire protocol: `DAEMON_PROTOCOL_VERSION = 2` (`src/daemon.rs`).

| Combination | Behavior | Details |
| --- | --- | --- |
| **Same protocol version** (`client == daemon == 2`) | **Runs normally** | `DaemonClient::connect` verifies `Hello` (`protocol_version`). Additive optional fields use `#[serde(default)]` in `src/daemon.rs` for same-protocol forward/backward tolerance. |
| **Different protocol version** (`client != daemon`) | **Refuses normal attach; upgrade flow required** | Normal `connect` returns `protocol version mismatch`. The window opens the daemon-upgrade dialog (`src/daemon_upgrade.rs`), which connects via `DaemonClient::connect_any_version` (`src/daemon_client.rs`) — used only for `status` and `shutdown`, whose messages stay stable across protocols. Running tabs keep working until the user confirms stop-all/restart. |
| **Previous `rustermd` is stopping** (`.stopping` present) | **Waits / refuses new spawn** | `DaemonClient::connect_or_spawn` sees `.stopping` beside the socket and returns `WouldBlock` (`rustermd is still stopping`) instead of racing a second daemon. `.reopen` coordinates windows reopening after the stop (`CLAIM = 10 s`). |
| **No `rustermd` running** | **Spawns new daemon** | `connect_or_spawn` starts `rusterm daemon serve --socket <socket_path>` and waits up to `AUTO_SPAWN_TIMEOUT` (`5 s`, polling every `30 ms`). |
| **Daemon unreachable / spawn fails** | **Degrades to in-window fallback** | Window runs new tabs itself without daemon persistence; subject to the window's open-file soft limit ([performance-and-troubleshooting.md](performance-and-troubleshooting.md)). |

### App vs. Rush

Paired version is pinned in `rush.pair` (`tag=v0.9.5`).

| Combination | Behavior | Details |
| --- | --- | --- |
| **Bundled `Contents/Helpers/rush` matches `rush.pair`** | **Runs normally from immutable copy** | At startup the app copies the bundled binary to `~/.<channel>/rush/bin/<commit>-<sha256-12>/rush`, verifies SHA-256 and `Contents/Resources/rush.sha`, `fsync`s, and atomically renames (`src/app_rush.rs`). Running apps keep using their own copy even if the app bundle is replaced or moved. |
| **App updated while old `rush --daemon` is busy** | **Runs old daemon; hands over when idle** | `src/rush_supervisor.rs` runs on the single `RushBridge` polling thread (compare every `30 s`). Handover waits until the daemon is idle (`STEP = 5 s`, `READY = 10 s`, backoff `60 s / 600 s / 3600 s`). If handover fails, it rolls back to the previous daemon. |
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
| **Profile / short socket dir** | Isolated | `~/.rusterm/` | `~/.rusterm-preview/` (via `.<instance_name>`) |
| **Control & PTY sockets** | Isolated | `/tmp/rusterm-ctl-<uid>.sock`, `/tmp/rusterm-pty-<uid>.sock` | `/tmp/rusterm-preview-ctl-<uid>.sock`, `/tmp/rusterm-preview-pty-<uid>.sock` |
| **Daemon (`rustermd`) & Rush runtime dir** | Isolated | Separate process, socket, `rush/bin`, `rush/shims`, and `daemon.pid` per channel | Separate process, socket, `rush/bin`, `rush/shims`, and `daemon.pid` per channel |
| **Hive workspace file** | Isolated | `workspaces.json` (in channel data dir) | Channel-specific (`hive-preview-workspaces.json` for Hive preview launcher) |
| **Default Claude config (`~/.claude/`)** | **Shared** | `~/.claude/` | `~/.claude/` — do not resume the same Claude conversation in both channels |
| **Custom profile directories** | **Shared** (if bound to same path) | Configured per profile | Same path if pointed at the same directory |
| **Keychain service name** | **Shared** | `com.faberline.rusterm.claude-api` (`src/names.rs`) | `com.faberline.rusterm.claude-api` (same pinned constant) |
| **Standalone Rush binary** | **Shared** | `~/.local/bin/rush` (installed by stable `bundle-app.sh`) | Uses bundled copy first; falls back to `~/.local/bin/rush` only if bundled copy is unavailable |

`instance_socket` (`src/lib.rs`) rewrites an inherited default socket from the opposite channel back to the current channel's default socket, while leaving explicit custom socket paths untouched. `record_tab_owner` / `is_tab_owner` (`RUSTERM_TAB_SOCKET`) prevent a tab created by one instance from acting on another instance's session IDs.

## Related documents

- [architecture.md](architecture.md) — Processes, sockets, spawn/death, and guarantees.
- [window-and-rustermd.md](window-and-rustermd.md) — Window mirror and `rustermd` transport.
- [restart-window.md](restart-window.md) — Restart, update prompt, and restore-on-show flow.
- [bundled-rush.md](bundled-rush.md) *(zh-Hant)* — Bundled Rush copy checks, signing, and licensing.
- [rush-upgrade.md](rush-upgrade.md) *(zh-Hant)* — Rush pairing and daemon upgrade workflow.
- [message-queue.md](message-queue.md) — Restart persistence for queued messages (`msg-queue-restart.json`).
