# Architecture

Rusterm separates its terminal sessions from its window so normal window close or restart keeps `rustermd`-held tabs alive. One binary serves every role of Rusterm; Rush is a program of its own (`src/main.rs`).

## Process topology

```mermaid
flowchart LR
    CLI["CLI / MCP / ask"]
    Win["Window (GUI)\nctl socket 0600\nmsg queue"]
    Daemon["rustermd\npty socket 0600"]
    Rush["rush --daemon\nrpc.sock / rpc.fifo"]
    Tabs["Tab PTYs & agents\n(start-hook, statusline-tap)"]
    Hive["Hive scheduler thread\n& worker subprocesses\n(RUSTERM_HIVE=1 only)"]

    CLI -->|"JSON-RPC"| Win
    CLI -->|"pipeline"| Daemon
    Win -->|"spawn (setsid) & protocol v2"| Daemon
    Daemon -->|"holds PTY master FDs"| Tabs
    Daemon -->|"spawns & repairs"| Rush
    Daemon -.->|"lazy / recovery"| Hive
    Tabs -.->|"record file (statusline-tap)"| Win
    Tabs -->|"ask-hook JSON-RPC"| Win
```

The `ctl` and `pty` sockets are local Unix domain sockets with mode `0600`: clients check path metadata (no symlink, same user, must be a socket), and both sides check the peer user ID (`src/peer.rs`, `src/control.rs`, `src/daemon.rs`). For tabs marked read-only (`--role reviewer`), `handle_control_request` runs a single guard (`CONTROL_METHODS_READ_ONLY_TABLE` in `src/roles.rs`) allowing reads, messages, and questions while refusing mutating and unknown methods before dispatch; until `#446`, this uses `params["_caller"]` and guards against mistakes rather than providing a security boundary ([profile-roles.md](profile-roles.md)). Rush uses a separate `0700` runtime directory with a socket (`rpc.sock`) or a named pipe read and written as a file (`rpc.fifo`, mode `0600`), reached via `UnixStream::connect` without `peer::connect` (`src/rush_bridge.rs`).

Channel identity (`rusterm` or `rusterm-preview`) comes from the resolved executable filename (`src/lib.rs`). Default `ctl` and `pty` socket paths are `/tmp/<channel>-ctl-<uid>.sock` and `/tmp/<channel>-pty-<uid>.sock`; inherited default sockets from the other channel are ignored unless an explicit custom path is passed.

## Processes, ownership, and failure modes

| Process | Started by | Owns | When it dies | Start reading |
| --- | --- | --- | --- | --- |
| **Window (GUI)** | User / macOS | `workspaces.json` (v2), pending `ask` questions, message queue (`msg-queue-restart.json` / `.lock`), `ctl` socket, read mirror of daemon tabs | `rustermd`-held tabs keep running (`setsid`), but fallback in-process terminals and temporary private TTY tabs end. A private TTY tab also ends when its caller leaves (`src/tty.rs`). Pending `ask` questions vanish; a saved interrupted hand-over becomes unknown after restart and is not resent, while a queue without the lock or file stays in memory and ends with the window (`src/msg_queue.rs`). | `src/main.rs`, `src/lib.rs`, `src/start_window.rs`, `src/store.rs`, `src/control.rs`, `src/window_transport.rs`, `src/msg_queue.rs` |
| **`rustermd`** | Window on startup (`setsid`), or `pipeline` when the socket is safe | PTY master FDs, screen/scrollback, OSC 7501 status, `user_input_seq`, `RushBridge`, auto-nudge loop, optional Hive scheduler, `pty` socket | PTY master FDs close, so live tab shells normally end with it; a tab program can occasionally outlive it during shutdown (`src/daemon_client.rs`). Window readers log to `stderr`, retry every 1 s, refuse input (`NotConnected`), and keep saved Claude IDs. A greeting (`Hello`) that ends with `NotConnected` clears all idle connections, and at startup `connect_or_spawn` may start a replacement when a fresh connection fails too (`src/daemon_client.rs`). When a client asks for a stop (including a confirmed "stop all" upgrade), the client writes `<socket>.stopping` first (`src/restart_window.rs`, `src/daemon_client.rs`); a signal stop does not write it. `rustermd` stops Hive, gives tabs 10 s (hard exit at 20 s), and ends them. | `src/daemon.rs`, `src/daemon_client.rs`, `src/open_files.rs`, `src/auto_nudge.rs` |
| **`rush --daemon`** | `RushBridge` inside `rustermd` (or `src/sessions.rs` fallback) on the first tab that needs Rush | External binary owning routing telemetry and concurrency gate state on `rpc.sock` / `rpc.fifo` | Shims keep running commands without the daemon; `RushBridge` checks every 2 s and restarts it only when needed. `rush --daemon` can outlive the bridge when dropped (`src/rush_bridge.rs`). | `src/rush_bridge.rs`, `src/rush_supervisor.rs` |
| **CLI / MCP / `ask`** | User or agent | Short-lived JSON-RPC request; MCP speaks stdio and serves concurrent requests. `daemon status` and `daemon stop` talk to `pty` directly. | Tabs of `rustermd` go on. A private TTY tab ends with the command that opened it, and any waiting `ask` question is cancelled. | `src/cli.rs`, `src/mcp.rs`, `src/ask/client.rs`, `src/ask/mcp.rs` |
| **`ask-hook`** | Agent's own tool hook | One transient `AskUserQuestion` round-trip to the window | Exits `0` silently so Claude Code falls back to its own terminal prompt. | `src/ask/hook.rs`, `plugin/hooks/hooks.json` |
| **`turn-hook`** | Agent turn-boundary hooks (`UserPromptSubmit`/`PreInvocation`/`Stop`) | `0600` `<tab>-<ppid>.{start,over}` files inside channel-private `0700` `turn-over/` (times, pid, and task kinds only; no IPC to window) | Script removes `.over` with `/bin/rm -f` on turn start even on a full disk or missing binary; always exits `0` (silent for Claude Code, `{}` for `agy`). | `src/turn_over.rs`, `plugin/hooks/turn`, `src/start_hook.rs` |
| **Start hook** | Agent startup (`SessionStart`) | Static startup context JSON only | Always exits `0` (printing `{}` on fallback), never blocking agent start. | `src/start_hook.rs`, `plugin/hooks/start` |
| **`statusline-tap`** | Claude Code status line | Per-tab context-usage record under `~/Library/Application Support/<channel>/` | Skips recording errors, `exec`s the user's status line command, and ends with that command's exit code. | `src/statusline_tap.rs` |
| **Sign-in checks** | Window (GUI) on Profile settings open, Check login, or login terminal end | One short-lived thread and bounded child process per agent (`claude auth status --json`, `agy login --status`, `codex login status`), 12 s timeout via `hive::process::run`, running in parallel with per-agent generation counters | Timed-out, cancelled, failed, or unrecognised checks return `NotKnown`; raw stdout/stderr are classified immediately and dropped without logging or saving. `agy` and Codex states are shared across profiles; Claude Code state belongs to the profile. Tab resume (`Job::Check`) and Hive probes remain separate. | `src/agent_signin.rs`, `src/profile_view.rs`, `src/auth.rs` |
| **Model catalog loads** | Window (GUI) on Profile settings open (`refresh: false`), Retry / Refresh list (`refresh: true`), or after a sign-in check reports `SignedIn` while the catalog has a warning | At most one background thread per external agent (`agy models`, `codex debug models`) via `agent_catalog::load` with a 10 s timeout, own process group killed on timeout/overflow, and output size caps; `claude` uses its built-in list in memory | Uses the sign-in search folders (`PATH` is `None` when empty) and builds `Env` before spawning. Closing the dialog bumps each agent's generation counter (and clears pending refreshes) so late replies are discarded without touching state; `agent_catalog::load` itself runs to completion or its 10 s timeout because it does not take a cancel flag. | `src/agent_catalog.rs`, `src/profile_view.rs`, `src/profile_roles_ui.rs` |
| **Hive scheduler & workers** *(optional, `RUSTERM_HIVE=1`)* | Scheduler thread inside `rustermd` (lazy, or on start if `runs.sqlite3` exists) | Single-writer `runs.sqlite3` and `owner.lock` under `~/Library/Application Support/<channel>/hive/` (or `$RUSTERM_HIVE_HOME`) | Disabled by default. Plans in a thread and runs jobs in bounded child processes (`src/hive/process.rs`). After restart, interrupted work becomes `Paused` and requires explicit resume (`src/hive/run.rs`); `owner.lock` prevents two daemons from sharing one directory. | `src/hive/mod.rs`, `src/hive/engine.rs`, `src/hive/store.rs`, `src/hive/worker.rs`, `src/hive/run.rs`, `src/hive/process.rs` |

## Key guarantees and why they exist

- **Window never blocks on `rustermd`.** The draw thread reads an in-memory mirror updated by background threads (`src/window_transport.rs`). When `rustermd` is lost, input is refused immediately instead of stalling the UI.
- **No double-resuming agent conversations.** On startup, if `pty` belongs to another user, fails to answer, or speaks another protocol version, the window refuses to spawn local in-process shells (`src/start_window.rs`).
- **Version mismatches stay non-destructive until confirmed.** Protocol mismatch (current: `2`) opens an upgrade confirmation view (`src/daemon_upgrade.rs`) without touching tabs or files until the user confirms stopping all tabs. `workspaces.json` (v2) leaves higher schema versions untouched (`src/store.rs`).
- **Detached daemon survival.** `rustermd` runs in its own session (`setsid`), and dropping `DaemonSessionTransport` only closes the client socket (`src/daemon_client.rs`).
- **Open-file headroom stays inside `rustermd`.** Before spawning tabs, `rustermd` attempts to raise its soft limit to `1,024` (bounded by the hard limit) and restores the original limit for children (`src/open_files.rs`).
- **Credentials stay off the daemon wire.** Claude API credentials stay in macOS Keychain (`com.faberline.rusterm.claude-api`) and are never sent over `pty` (`src/auth.rs`).
- **Message queue safety.** When the window holds the lock and file, it persists `HandingOver` before typing into an agent tab so an interrupted hand-over becomes unknown after restart and is not resent; without them, the queue lives only in memory (`src/msg_queue.rs`).
- **Hooks degrade gracefully.** `start` and `ask-hook` exit `0` when IPC is unavailable; `statusline-tap` skips recording errors and ends with the user's command exit code.

## Where to go next

- See [README.md](README.md) for the full documentation index and reading path.
- See [control-plane.md](control-plane.md) for the control socket RPC and MCP reference.
- See [window-and-rustermd.md](window-and-rustermd.md) for the non-blocking window/daemon design.
- Planned deep dives: `docs/lifecycle-and-state.md` (planned, #523), `docs/status-and-messaging.md` (planned, #524), [storage.md](storage.md) (#525), `docs/security.md` (planned, #526), `docs/performance-and-troubleshooting.md` (planned, #527).
