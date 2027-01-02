# Storage

This page documents every persistent file, short-lived handoff file, and macOS Keychain entry that Rusterm owns, plus the files of other programs that Rusterm reads or modifies. Primary source files: `src/store.rs`, `src/msg_queue.rs`, `src/restart.rs`, `src/restart_window.rs`, `src/daemon_client.rs`, `src/context_usage.rs`, `src/statusline_tap.rs`, `src/slow_record.rs`, `src/claude_tab.rs`, `src/start_hook.rs`, `src/auth.rs`, `src/app_rush.rs`, `src/rush_bridge.rs`, `src/hive/store.rs`, `src/hive/config.rs`, `src/update.rs`, `src/move_in.rs`, `src/agent_catalog.rs`, `src/setup_permission.rs`, `src/new_work.rs`. Issue: [#525](https://github.com/chrischeng-c4/rusterm/issues/525) (part of [#520](https://github.com/chrischeng-c4/rusterm/issues/520)).

## How it works now

In paths below, `<channel>` is `rusterm` (Stable) or `rusterm-preview` (Preview), `<data>` is `~/Library/Application Support/<channel>`, and `<cli>` is `rusterm`. Examples use synthetic names only.

### Rusterm-owned stores

| Store | Path | Owner | Format / version | Lock | Write pattern | Damaged file | Older reader behavior |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Workspace layout (`workspaces.json`; `hive-preview-workspaces.json` when `RUSTERM_HIVE_PREVIEW=1`) | `<data>/workspaces.json` (plus `.v1.bak`, `.v1.bak.<n>`, `.damaged-<ns>`) | Window (`src/store.rs`, `src/lib.rs`) | JSON, `version: 2` (reads `1` and `2`) | None | Temp `*.<pid>.tmp` (`0600`), `sync_all`, rename, dir `sync_all`; `0700` parent. Hard-links v1 to `.v1.bak` on migration. | Renamed to `.damaged-<ns>` and treated as empty (`Loaded::Nothing`); if rename fails, left alone. | Leaves `version > 2` alone (`Loaded::LeaveAlone`). Ignores unknown fields on load and **drops** them on save, except `Profile::roles` raw JSON (`src/roles.rs`). |
| Message queue restart file *(short-lived while non-empty)* | `<data>/msg-queue-restart.json` | Window (`src/msg_queue.rs`) | JSON, **unversioned** (also reads legacy array of queued messages) | `<data>/msg-queue-restart.lock` (`0600`, `try_lock`, lazy) | Temp `*.<pid>.<seq>.tmp` (`0600`), `sync_all`, rename. Removed when queue is empty. | Refuses symlinks, non-regular files, and files over 64 MiB; logs to `stderr`, removes the file, and starts empty. | Ignores unknown fields; older builds that do not know the file ignore it completely. |
| Window restart marker *(short-lived)* | `<data>/restart.json` | Window & CLI (`src/restart.rs`, `src/restart_window.rs`) | JSON, **unversioned** | `<data>/restart.lock` (`try_lock`, held until old window exits) | Temp `*.<pid>.tmp` (`File::create`, default umask), `sync_all`, rename. Markers older than 300 s are ignored. | Treated as missing (`None`). | Unknown fields ignored; missing optional fields use defaults. |
| Dismissed update build | `<data>/dismissed-build.json` | Window (`src/restart.rs`, `src/restart_window.rs`) | JSON `{ "build": "<ver>+<sha>" }`, **unversioned** | None | Direct `fs::write` (default umask, no temp/rename). | Treated as missing (`None`). | Reads only `"build"`; unknown fields ignored. |
| Daemon stop / reopen markers *(short-lived)* | `<pty_socket>.stopping`, `<pty_socket>.reopen` | CLI & Window (`src/daemon_client.rs`) | Plain text / empty marker, **unversioned** | None (`.reopen` uses `create_new` exclusive open) | `create_new` with `0600`; `.reopen` expires after 10 s; `.stopping` checked for regular file and own UID. | Symlink, foreign UID, or unreadable `.stopping` counts as not stopping. | Older builds ignore unknown markers. |
| Context-usage records *(short-lived per tab)* | `<data>/context/<tab_id>.json` (unlinked temp `.tap-<pid>.in`) | `statusline-tap` writes; Window reads & prunes (`src/context_usage.rs`, `src/statusline_tap.rs`) | JSON, **unversioned** (4 KiB max) | None | Temp `.<tab_id>.<pid>.tmp` (`0600`, `create_new`, `O_NOFOLLOW`), write, rename; `0700` dir. | Symlink, oversized, or invalid JSON returns `None`. | Reads known fields; ignores unknown fields. |
| Latency diagnostics | `<data>/slow.jsonl`, `<data>/turns.jsonl` (rotated to `*.1.jsonl`) | Window (`src/slow_record.rs`) | JSON Lines, **unversioned** (256 KiB and 1 MiB rotation caps) | None | Append open (`0600`); renames to `.1.jsonl` when next line exceeds cap. | Append errors increment `lost` count and print one `stderr` line. | Readers parse per line; unknown fields ignored. |
| Claude plugin & start-hook brief folders | `<data>/claude-plugin/`, `<data>/agent-start/` | Window & `wt exec` (`src/claude_tab.rs`, `src/start_hook.rs`) | Static files, **unversioned** (content-compared against build) | None | Stages `.<name>-<uuid>`, atomically swaps into place; unexpected files move aside to `.<name>-kept-<uuid>`. | Replaced on mismatch (preserving unexpected files in `-kept-`). Refuses non-directory targets. | Older builds rewrite the folder to match their own embedded content. |
| Profile Claude dirs & Preview CLI bin | `~/.<channel>/profiles/<id>/claude/`, `~/.<channel>/preview-bin/` | Window & `auth` (`src/auth.rs`, `src/profiles.rs`) | Directories & symlinks, **unversioned** | In-process mutex for symlink swap | `0700` dir (refuses symlinks and foreign UIDs); CLI symlinks written via temp name + rename. | Refuses symlink or wrong owner; resets mode to `0700` if widened. | Profile dirs are keyed by UUID `profile_id`; `workspaces.json` compatibility applies. |
| Bundled Rush copies | `~/.<channel>/rush/bin/<commit>-<hash12>/{rush,rush.sha}` | Window & `rustermd` (`src/app_rush.rs`) | Executable (`0755`) + commit text, **unversioned** | None | `create_new` temp + `sync_all` + rename; `0700` dirs; never overwrites an existing copy. | SHA-256 checked on every use; mismatch or non-regular file errors and refuses to run. | Content-addressed by commit + hash, so older and newer copies coexist side by side. |
| Rush shims & daemon state | `~/.<channel>/rush/shims/*`, `<data>/rush/` (`rpc.sock` or `rpc.fifo`) | `RushBridge` & `rush --daemon` (`src/rush_bridge.rs`, `src/rush_supervisor.rs`) | Symlinks (`rush-agent`, `rush`, `sh`, `bash`, `zsh`); IPC Frozen Contract v1 | In-process `daemon` mutex in `RushBridge` | `0700` dirs; symlinks replaced via temp name + rename. Daemon owns its own state files inside `<data>/rush/` (or `~/.<channel>/rush/` when socket path exceeds 103 bytes). | Broken or regular-file shims replaced during setup/repair (every 2 s while tabs run). | Same-channel shims are updated; legacy `~/.<channel>/rush/shims` is kept in sync when present. |
| Hive database | `<data>/hive/runs.sqlite3` (or `$RUSTERM_HIVE_HOME`) | `rustermd` Hive scheduler (`src/hive/store.rs`) | SQLite (`PRAGMA synchronous=FULL`), **unversioned** (no `PRAGMA user_version` or schema version table) | `<data>/hive/owner.lock` (`0600`, `try_lock`) | Single writer; each state change updates `runs` row in one SQLite statement. | Open/query errors surface to caller; disabled unless `RUSTERM_HIVE=1`. | No schema version check. Embedded `Run` JSON has no `deny_unknown_fields`, except submitted `Report` / config types (see below). |
| Hive project configs | `<data>/hive/projects/<sha256>.json` | Hive CLI & daemon (`src/hive/config.rs`) | JSON, **unversioned**, **`#[serde(deny_unknown_fields)]`** | None | Temp `*.<key>.tmp` (`0600`, `create_new`), `sync_all`, rename; `0700` dir. | Fails read with error; refuses mismatched project path. | **Rejects** any file containing newer fields (`deny_unknown_fields`). |
| Update staging & backups *(short-lived staging)* | `<data>/update.noindex/`, `<data>/previous.noindex/`, `<data>/update.pending`, `<data>/update.lock`, `~/.local/bin/.<name>.update`, `unsure` marker | `rusterm update` (`src/update.rs`) | App bundles, DMG/checksum, JSON `Option<Exchange>` (`update.pending`), **unversioned** | `<data>/update.lock` (`try_lock`) | `update.pending` written via `update.pending.part` + `fs::write` + rename (no `sync_all`, default umask). Staging dir is `0700`. | Unreadable `update.pending` makes `tidy` treat staged app as old and keep it under `previous.noindex/` with an `unsure` marker. | `previous.noindex/` keeps old bundles; apps marked `unsure` are never auto-deleted. |
| Rename migration state | `<data>/move.json` | Window (`src/move_in.rs`) | JSON, `format: 1` | `<data>/move.lock` (`try_lock`) | `store::replace` (temp `*.<pid>.tmp`, `0600`, `sync_all`, rename, dir `sync_all`). | Any unreadable JSON or `format != 1` is treated as `Loaded::Broken`. | Any `format != 1` fails as `Broken` (not `LeaveAlone`). |
| Rename migration scratch *(short-lived)* | `<data>/incoming/workspaces.json`, `incoming/next.json`, `incoming/last.json`, `incoming/names.json` | Window (`src/move_in.rs`) | JSON, same layout as `workspaces.json` | `<data>/move.lock` | `next.json` renamed over `incoming/workspaces.json`; `last.json` and `names.json` removed immediately after use. | Checksum mismatch removes `next.json`. | Only read during migration steps. |
| Model catalog cache | `<data>/agent-catalog-<agent>.json` | Window & CLI (`src/agent_catalog.rs`) | JSON, `version: 1` (`CACHE_VERSION`) | None (in-process per-agent flight map) | Temp `.<name>.<pid>.<seq>.tmp` (`0600`, `create_new`), `sync_all`, rename, dir `sync_all`; `0700` dir. | Invalid JSON or empty model list returns `None` (cache miss). | Rejects any `version != 1` as cache miss (`None`). |
| Permission setup record & backups | `~/.<channel>/setup-permission.json` (plus `<config>.<cli>-bak.<unix_secs>[.<n>]`) | CLI `rusterm setup permission` (`src/setup_permission.rs`) | JSON, **unversioned** | None (snapshot check before write) | Write-ahead temp file, `sync_all`, `chmod`, rename; backups written with `create_new` (`0600`) and `sync_all`. Deleted when empty. | Invalid UTF-8 or JSON fails with error and stops before editing agent configs. | Unknown fields ignored on load; file is removed when its last entry is undone. |
| Agent launch handoff *(short-lived)* | `<tmp>/<cli>-wt-<uuid>/{agent,launch.json,status}` | CLI/MCP `wt new` / `tab open` & `wt exec` (`src/new_work.rs`) | Plain text (`agent`, `status`) & JSON array (`launch.json`), **unversioned** | None | `0700` dir, `0600` `create_new` files. `agent` written before `launch.json`; `launch.json` removed on read and before `remove_dir_all` in `Drop`. | Missing or invalid file fails launch cleanly without fallback to another agent. | Only read by the paired `wt exec` invocation. |
| App bundle Rush commit metadata | `<app>/Contents/Resources/rush.sha` | Build script (`scripts/bundle-app.sh`) | Plain 40-char hex SHA, **unversioned** | None | Written during bundle packaging; read read-only by `src/app_rush.rs`. | Invalid commit string refuses copying bundled Rush. | Read-only bundle resource. |

### macOS Keychain

- **Service name:** `com.faberline.rusterm.claude-api` (`src/names.rs`, `src/auth.rs`). Both Stable and Preview use this compiled constant.
- **Account key:** the profile's `profile_id` UUID (one generic password entry per profile that uses an API key; never store keys in `workspaces.json`, logs, or over `pty`).
- **Who writes / reads / removes:** `src/auth.rs` writes via `set_generic_password` when saving a key in Profile settings, reads via `get_generic_password` when starting a Claude tab via the internal `__claude-key` helper, and removes via `delete_generic_password` when the user removes a key in Profile settings. Deleting a profile from `workspaces.json` warns that Keychain credentials are retained (`src/profile_view.rs`).

### Files of other programs (not owned by Rusterm)

Rusterm reads or edits these files on explicit commands or hooks, but does not own their schema or lifecycle:

- **Claude Code:** `~/.claude/` (and `~/.claude/settings.json`, `~/.claude.json`, `~/.claude/projects/<project>/<session>.jsonl`, `~/.claude/sessions/*.json`), plus managed settings paths on macOS/Linux. Read by `src/claude_scan.rs`, `src/context_usage.rs`, `src/statusline_tap.rs`, and `src/resume_guard.rs` (copies longer `.jsonl` via `.jsonl.part` + rename during rename migration); `settings.json` is edited only by `rusterm setup permission` with a backup (`src/setup_permission.rs`).
- **Antigravity (`agy`):** `~/.gemini/antigravity-cli/settings.json` and `presence/<id>.lock`. Settings read by `src/agy_shell.rs` and edited only by `rusterm setup permission` with a backup; presence lock inspected read-only by `src/agy_scan.rs`.
- **Codex:** `$CODEX_HOME/rules/<channel>.rules` (default `~/.codex/`). Edited only by `rusterm setup permission` with a backup (`src/setup_permission.rs`).
- **Rush daemon internals:** runtime files created by `rush --daemon` inside `<data>/rush/` (or `~/.<channel>/rush/`).
- **Git repositories:** `.git/` read without acquiring `.git/index.lock` (`src/worktree_diff.rs`).

### Unversioned files and `deny_unknown_fields`

Only three stores carry an explicit version/format number: `workspaces.json` (`version: 2`), `agent-catalog-<agent>.json` (`version: 1`), and `move.json` (`format: 1`). Every other store listed above is unversioned and relies on optional/default serde fields.

`#[serde(deny_unknown_fields)]` appears only inside Hive (`src/hive/config.rs`, `src/hive/mod.rs`, `src/hive/provider.rs`): `Profile`, `Role`, `Config`, `Task`, `Pipeline`, `Submission`, the Hive RPC action enum, and worker `Report`. Adding a field to a newer Hive config makes older Rusterm binaries reject that file with a parse error. No other persisted store uses `deny_unknown_fields`.

## Why

- **Atomic replace by rename:** writers stage data into a sibling temporary file, flush (`sync_all`), and rename over the target so readers see either the complete old file or the complete new file even after a crash. `src/store.rs`, `src/move_in.rs`, and `src/agent_catalog.rs` also `sync_all` the parent directory so the directory entry is durable.
- **Mode `0600` files and `0700` folders:** per-user state, queued messages, diagnostics, backups, and launch arguments may contain private metadata or prompts; restrictive modes keep other local users out.
- **Kernel-released locks (`try_lock`):** `msg-queue-restart.lock`, `restart.lock`, `owner.lock`, `update.lock`, and `move.lock` are advisory file locks held for the lifetime of the owner process, so the kernel frees them automatically after a crash or `SIGKILL`.
- **Leave newer `workspaces.json` alone:** if a newer Rusterm wrote `version > 2`, an older binary returns `Loaded::LeaveAlone` instead of overwriting or quarantining data it does not understand (`src/store.rs`).

## Limits

- **Not every write uses `sync_all` + rename:** `dismissed-build.json` (`src/restart_window.rs`) writes directly with `fs::write`; `update.pending` (`src/update.rs`) skips `sync_all` before rename; `restart.json` (`src/restart.rs`) and `update.pending` use default umask instead of explicit `0600`.
- **No backup on damaged queue file:** an unreadable, oversized, or non-regular `msg-queue-restart.json` is deleted after logging to `stderr` (`src/msg_queue.rs`).
- **Silent drop of unknown fields on downgrade:** older versions ignore unknown fields in `workspaces.json` on load and drop them on the next save (except `Profile::roles` raw JSON on versions that include `#519`).
- **Unreclaimed leftovers:** `workspaces.json.v1.bak*`, `.damaged-<ns>`, `.claude-plugin-kept-*`, `.agent-start-kept-*`, `previous.noindex/` entries (especially `unsure`), `setup-permission` backup files, old bundled Rush copies under `~/.<channel>/rush/bin/`, and retained Keychain entries after deleting a profile are never automatically purged.
- **Crash mid-write:** a crash before `rename` leaves the previous target intact, but may leave an orphaned `*.tmp` file beside it. In-flight queued messages across a restart become unknown and are never resent (`src/msg_queue.rs`).
- **Single-window queue persistence:** a second window on the same channel that cannot acquire `msg-queue-restart.lock` keeps its queue in memory only and loses it on exit.
- **Separate `move.json` handling:** unlike `workspaces.json`, a future `move.json` `format != 1` is treated as `Broken`, not `LeaveAlone`.

## Tests

- Workspace layout, v1 migration, backups, quarantine, newer-version safety, and `roles` preservation: `src/store.rs` unit tests.
- Message queue atomic save, lock contention, restart recovery, and damaged files: `src/msg_queue_tests.rs`.
- Restart marker, lock, and dismissed build: `src/restart.rs`, `src/restart_window.rs`, `src/restart_ui_tests.rs`.
- Daemon `.stopping` / `.reopen` markers: `src/daemon_client.rs` unit tests.
- Context records and pruning: `src/context_usage.rs`, `src/context_usage_tests.rs`.
- Slow records rotation: `src/slow_record_tests.rs`.
- Plugin and start-hook folder swaps: `src/claude_tab.rs`, `src/start_hook.rs`.
- Keychain stubbing and profile dir guards: `src/auth.rs` unit tests.
- Bundled Rush copies and shims: `src/app_rush.rs`, `src/rush_bridge.rs`, `src/rush_place_tests.rs`.
- Hive store, lock, and config `deny_unknown_fields`: `src/hive/store.rs`, `src/hive/config.rs`.
- Update staging, lock, and `unsure` handling: `src/update_tests.rs`, `src/update_cli_tests.rs`.
- Rename migration files: `src/move_in.rs`, `tests/names.rs`, `tests/rename_recordings.rs`.
- Model catalog cache: `src/agent_catalog.rs`.
- Permission setup manifest and backups: `src/setup_permission.rs`.
- Launch handoff cleanup ordering: `tests/new_work.rs`.

## Related docs

- [profiles.md](profiles.md) — profile overview and behavior.
- [lifecycle-and-state.md](lifecycle-and-state.md) — kept vs. lost state and Release/Preview isolation.
- [message-queue.md](message-queue.md) — message queue design and restart handoff rules.
- [security.md](security.md) — Keychain checks, peer checks, and permission boundaries.
- [architecture.md](architecture.md) — process ownership and socket topology.
