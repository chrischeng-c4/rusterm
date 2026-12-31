# Performance and Troubleshooting

This document covers Rusterm's UI responsiveness invariants, key runtime budgets (including the `rustermd` open-file soft limit rationale), macOS App Nap rules, how to read latency diagnostics, and safe troubleshooting without losing live sessions.

## Performance invariants

### What the UI thread never waits for

- **Synchronous `rustermd` reads/writes or screen parsing**: the window mirror talks to `rustermd` through background reader threads (`src/window_transport.rs`, [window-and-rustermd.md](window-and-rustermd.md)).
- **Subprocess execution**: git fetches (`src/new_work.rs`), PR lookups (`src/pull_request.rs`), system/agent metrics (zero-subprocess sampling, [system-metrics.md](system-metrics.md)), and Rush version probes (`src/rush_supervisor.rs`) run off the UI thread.
- **Disk I/O on transcripts, saves, and slow records**: reading Claude transcripts (`src/resume_guard.rs`), waiting up to `2 s` for the exiting window's `msg-queue-restart.lock` (`src/msg_queue.rs`), and writing `slow.jsonl` / `turns.jsonl` (`src/slow_record.rs`) happen on background threads. *(Note: once the restart lock is acquired, `move_queued_messages` at `src/msg_queue.rs:2016-2025` — called from `src/lib.rs:4039` — calls `load_snapshot_after_restart`, which reads `msg-queue-restart.json` synchronously on the UI thread at `src/msg_queue.rs:1690`.)*
- **macOS App Nap activity calls**: `NSProcessInfo.beginActivityWithOptions` / `endActivity` run only on the dedicated `awake` thread (`src/awake.rs`).

### Debug checks

In debug builds (`cfg!(debug_assertions)`), thread-local counters verify that the UI thread stays off slow paths:

| Counter | File | What it catches |
| --- | --- | --- |
| `daemon_client::note_request` | `src/daemon_client.rs` | Unexpected daemon RPCs executed on the calling thread |
| `discover::looks_of_this_thread` | `src/discover.rs` | Workspace directory scans on the calling thread |
| `pull_request::CHECKOUTS_READ` | `src/pull_request.rs` | `.git/HEAD` reads on the calling thread |
| `resume_guard::transcripts_read_by_this_thread` | `src/resume_guard.rs` | Transcript disk reads on the UI thread after window open |
| `redraws` counters | `src/redraws.rs` | Extra redraw triggers and reasons |

### Key concurrency, polling, and FD budgets

| Area | Budget | Source |
| --- | --- | --- |
| **`rustermd` open-file soft limit** | `WANTED = 1_024` (clamped to hard limit; never lowered; hard limit unchanged) | `src/open_files.rs` |
| **Window screen readers** | `SCREEN_READERS = 2` threads (`UNSEEN_WAIT = 1 s`, `DETAILS_WAIT = 5 s`) | `src/window_transport.rs` |
| **Daemon client connections** | `IDLE_CONNECTIONS = 4`, `PATIENT = 24`, `READ_SIZE = 256 KiB` | `src/daemon_client.rs` |
| **Daemon RPC timeouts** | `CLIENT_IO_TIMEOUT = 10 s`, `AUTO_SPAWN_TIMEOUT = 5 s` (poll `30 ms`), `PROBE = 300 ms` | `src/daemon_client.rs` |
| **Stop / upgrade timeouts** | `STOP_GRACE = 10 s`, `STOP_LIMIT = 20 s`, `STOP_TIMEOUT = 30 s` | `src/daemon.rs`, `src/daemon_client.rs` |
| **Pinned tab startup batches** | `GROUP = 4` tabs per batch, `GROUP_WAITS = 10 s` | `src/start_on_show.rs` |
| **Message queue limits** | `50` queued messages per tab, `64 KiB` per message, `START_GAP_LIMIT = 30 s`; zero timers when all queues are empty | `src/msg_queue.rs` |
| **Rush supervisor polling** | Compare every `30 s`, retry backoff `2 s → 4 s → 8 s → 16 s → 30 s`, handover `STEP = 5 s`, `READY = 10 s`, late-retry `60 s / 600 s / 3600 s` | `src/rush_supervisor.rs` |
| **Slow record limits** | `LIMIT = 100 ms`, `slow.jsonl` max `256 KiB` (plus one `slow.1.jsonl`), `turns.jsonl` max `1 MiB`, `MOST_WAITING = 64` queued lines | `src/slow_record.rs` |

#### Why `rustermd` raises its open-file soft limit (`src/open_files.rs`)

macOS gives apps launched from Finder or Dock an open-file soft limit of **256** descriptors, which `rustermd` inherits. Each tab inside `rustermd` holds **3** fixed descriptors (both ends of the PTY and one kqueue), so without raising the limit, ~82 tabs trigger `Too many open files (os error 24)` (#192).

- **Behavior**: at startup, `rustermd` raises its own soft limit to `1,024` (or the hard limit if lower). If the limit is already higher, it stays unchanged. The hard limit is never modified. If raising fails, `rustermd` still starts and logs the reason to stderr.
- **Why `1,024`**: supports roughly **338 tabs** (4× the default), chosen by the maintainer. Raising it further requires changing `WANTED` in `src/open_files.rs`; macOS allows at most 511 PTYs system-wide (`kern.tty.ptmx_max`, ~1,550 FDs if all are open).
- **Why children are not raised**: the descriptor limit belongs to the user's environment. `open_files::restore` restores the original limit for tab shells, Hive workers, and `rush --daemon` started by `rustermd`. A shell that needs more can run `ulimit -n` itself.
- **Why only `rustermd` is raised**: the window does not hold PTYs for daemon-owned tabs, so its FD count does not scale with tab count. Raising the window's limit first would hide the original inherited value from `rustermd`. Fallback tabs running directly in the window inherit the window's startup FD limit (256 when launched from Finder or Dock; not changed by `rustermd`).
- Changes take effect only after `rustermd` restarts. Tests live in `tests/open_files.rs`.

### App Nap rules (`src/awake.rs`)

macOS throttles hidden windows (App Nap), dropping thread priority to `4` and delaying timers by ~100 ms. `rustermd` is not an app bundle and is not throttled, but control commands, MCP tools, notifications, and message delivery still pass through the window.

- **Held while**: any non-private-TTY tab (`tab.tty_parent.is_none()`) is `Running` with a live shell, no exit, and `!tab.restored_status_pending` (`src/awake.rs:268-282`), or any control RPC is in flight, or typed text is waiting for a starting Claude — plus `AFTER = 60 s` after the last activity.
- **Released when idle**: idle shells, tabs waiting on the user, unstarted tabs, private TTY tabs, and tabs with `restored_status_pending` do not hold an activity.
- **Options**: `UserInitiatedAllowingIdleSystemSleep | LatencyCritical` (never disables system or display sleep). Full rationale and measurements live in [app-nap.md](app-nap.md).

### Reading `slow.jsonl` and `turns.jsonl`

Both files live in the channel data directory (`~/Library/Application Support/rusterm/` or `rusterm-preview/`), user-readable only, safe to delete at any time.

```sh
tail -f ~/Library/Application\ Support/rusterm/slow.jsonl
```

- `stage: "turn"`: UI thread turn exceeded `100 ms`. Compare `cpu` with `ms`: `cpu` near `ms` means CPU-bound work (`parts` names up to 4 top stages); `cpu` far below `ms` means waiting on a lock, I/O, or CPU contention.
- `stage: "key to rustermd"`: measures key event lag (`before`), typing queue wait (`queue`), and daemon write RTT (`rustermd`).
- `stage: "key to picture"`: adds `program` (tab program think/output time), `reader` (screen read from `rustermd`), and `window` (view rebuild). When `program` exceeds `100 ms` and sampling succeeds, `was` classifies it as `not read`, `ran`, `waited`, or `idle`; `was` is omitted when `rustermd` had not written the key by 100 ms, when the line was due under 50 ms after the first look, or when macOS cannot sample the job (e.g., another user's process, >256 processes, or a changed job; see [slow-record.md](slow-record.md)).
- `turns.jsonl`: summarizes turn counts alongside `slow.jsonl`. Full field reference lives in [slow-record.md](slow-record.md).

## Troubleshooting

### Symptom → first check

| Symptom or error | First command or file to inspect |
| --- | --- |
| Tab/CLI unresponsive or "window did not answer" | `rusterm tab status "$RUSTERM_SESSION_ID" --json`, `rusterm tab list`, and tail `slow.jsonl` in the channel data directory (`turn` vs. `key to rustermd`). |
| `Too many open files (os error 24)` in `rustermd` | Run `rusterm daemon status` for the daemon PID and session count (note: `daemon status` does not report the FD limit, `src/main.rs:184-195`). Check open descriptors with `lsof -p <pid>` (note: `lsof -p <pid> \| wc -l` also counts the header, cwd, and memory-mapped files, so it is not an exact FD count). Confirm whether tabs are running in window fallback, which inherits the window's startup FD limit (256 from Finder or Dock). Auto-spawned `rustermd` redirects stderr to `/dev/null` (`src/daemon_client.rs:552-561`), so `open_files::raise` failure messages appear only when `rusterm daemon serve` is run directly in a terminal. |
| `protocol version mismatch` or `rustermd is still stopping` | Check `rusterm daemon status` (uses `connect_any_version`) and look for `.stopping` / `.reopen` beside the PTY socket; do not spawn a second daemon manually. |
| Rush panel shows `Mismatch`, `Update pending`, or `Restart required` | Inspect `upgrade-error` in the Rush runtime directory (`~/Library/Application Support/<channel>/rush/upgrade-error`, or `~/.<channel>/rush/upgrade-error` when socket path falls back). Format: `Failed <new>, rollback <old>, restored=<true|false>, reason=<reason>`. See [rush-upgrade.md](rush-upgrade.md). |
| `rusterm` command missing or stale after DMG install | Confirm bundle path (`~/Applications/Rusterm.app` or `/Applications/Rusterm.app`) and run `scripts/check-app.sh <path-to-app>` (verifies signature, `arm64`, `Contents/Helpers/rush`, and `rush.sha`). |
| Packaging or release tag check fails | Run `scripts/release-check.sh <tag>` (verifies `Cargo.toml` version and `rush.pair` tag match) and `scripts/check-dmg.sh <path-to-dmg>`. |
| Queued message stuck or `failed` (`outcome: unknown`) | Run `rusterm msg queue` (read-only) inside the target tab or `rusterm msg history` from the sender; check whether the tab is `Running`, `Waiting` on a prompt, scrolled up, or restarted while in flight. |
| Hidden window feels slow on a busy Mac | Check `slow.jsonl` and confirm App Nap rules in [app-nap.md](app-nap.md) (activity is held only while work is active + 60 s). |

### Unsafe actions — do NOT do these

- **Do NOT kill `rustermd` (or `kill -9` it) while tabs are open**: it owns every PTY and shell; killing it terminates all live tabs in that channel.
- **Do NOT run `claude --resume <id>` by hand for a conversation owned by a live/pending tab**: two processes writing one conversation can corrupt or split it; let Rusterm's resume guards handle it ([lifecycle-and-state.md](lifecycle-and-state.md)).
- **Do NOT delete `msg-queue-restart.json` or an active Rush copy under `~/.<channel>/rush/bin/`**: queued messages awaiting restart handoff or running tabs/daemons referencing that immutable Rush copy will break.
- **Do NOT run `rusterm update` from inside an agent tab**: updates and restarts stay with the user (see [update.md](update.md)).

## Related documents

- [open-files.md](open-files.md) *(zh-Hant)* — Redirects to the open-files rationale above.
- [app-nap.md](app-nap.md) — Detailed App Nap measurements and hidden-window behavior.
- [slow-record.md](slow-record.md) — Complete `slow.jsonl` and `turns.jsonl` field definitions.
- [window-and-rustermd.md](window-and-rustermd.md) — Non-blocking window mirror and `rustermd` transport.
- [rush-upgrade.md](rush-upgrade.md) *(zh-Hant)* — Rush handover, `upgrade-error`, and recovery steps.
- [release-dmg.md](release-dmg.md) *(zh-Hant)* — Release DMG checks (`check-app.sh`, `check-dmg.sh`, `release-check.sh`).
