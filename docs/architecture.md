# Architecture

Rusterm splits its terminal sessions from its window so closing, restarting, or upgrading the UI never drops running agents. One binary serves every role; the subcommand decides which process it becomes (`src/main.rs`).

## Process topology

```mermaid
flowchart LR
    CLI["CLI / MCP / ask"]
    Win["Window (GUI)\nctl socket 0600"]
    Daemon["rustermd\npty socket 0600"]
    Rush["rush --daemon\nrpc.sock / rpc.fifo"]
    Tabs["Tab PTYs & agents\n(start-hook, statusline-tap)"]
    Hive["Hive scheduler & workers\n(RUSTERM_HIVE=1 only)"]

    CLI -->|"JSON-RPC"| Win
    CLI -->|"pipeline"| Daemon
    Win -->|"spawn (setsid) & protocol v2"| Daemon
    Daemon -->|"holds PTY master FDs"| Tabs
    Daemon -->|"spawns & repairs"| Rush
    Daemon -.->|"lazy / recovery"| Hive
    Tabs -.->|"record file (statusline-tap)"| Win
    Tabs -->|"ask-hook JSON-RPC"| Win
```

All sockets are local Unix domain sockets with mode `0600`. Clients and servers verify both path metadata (no symlink, same user, must be a socket) and peer UID (`src/peer.rs`, `src/control.rs`, `src/daemon.rs`).

Channel identity (`rusterm`, `rusterm-preview`, or `rusterm-hive` when `RUSTERM_HIVE_PREVIEW=1`) comes from the resolved executable filename (`src/lib.rs`). Default socket paths isolate channels under `/tmp/<channel>-pty-<uid>.sock` and `/tmp/<channel>-ctl-<uid>.sock`; inherited default sockets from the other channel are ignored unless an explicit custom socket path is passed.

## Processes, ownership, and failure modes

| Process | Started by | Owns | When it dies | Start reading |
| --- | --- | --- | --- | --- |
| **Window (GUI)** | User / macOS | `workspaces.json` (v2), pending `ask` questions, control socket (`/tmp/<channel>-ctl-<uid>.sock`), local read mirror of daemon tabs | `rustermd` and all tabs keep running (detached session). Pending `ask` questions disappear because they live only in the window while the caller stays connected. Reopening the window re-attaches live tabs. | `src/main.rs`, `src/lib.rs`, `src/start_window.rs`, `src/store.rs`, `src/control.rs`, `src/window_transport.rs` |
| **`rustermd`** | Window on startup (`setsid`), or `pipeline` when socket path is safe | All PTY master FDs, terminal screen/scrollback, OSC 7501 status, `user_input_seq`, `RushBridge`, auto-nudge loop, optional Hive scheduler, PTY socket (`/tmp/<channel>-pty-<uid>.sock`) | All PTY master FDs close, so live tab shells end with it. Window readers log to `stderr`, retry every 1 s, and keep saved Claude session IDs while `rustermd` is unreachable. On clean `daemon stop`, `rustermd` stops Hive, signals tabs within a 10 s grace window (hard exit at 20 s), and leaves `<socket>.stopping` so starting windows wait. | `src/daemon.rs`, `src/daemon_client.rs`, `src/open_files.rs`, `src/auto_nudge.rs` |
| **`rush --daemon`** | `RushBridge` inside `rustermd` (or in-process `src/sessions.rs` fallback) | Command routing telemetry and concurrency gate state under `~/Library/Application Support/<channel>/rush` (`rpc.sock`, or `rpc.fifo` if path exceeds macOS's 103-byte limit) | Shims under `~/.<channel>/rush` keep executing commands without the daemon. `RushBridge` checks and restarts `rush --daemon` every 2 s; in-memory telemetry is lost. | `src/rush_bridge.rs`, `src/rush_supervisor.rs` |
| **CLI / MCP / `ask`** | User or agent | One short-lived or stdio JSON-RPC request; never owns PTYs or `workspaces.json` | No tab is affected. Any waiting `ask` question is cancelled and removed from the window. | `src/cli.rs`, `src/mcp.rs`, `src/ask/client.rs`, `src/ask/mcp.rs` |
| **`ask-hook`** | Agent's own tool hook | One transient `AskUserQuestion` round-trip to the window | Exits `0` silently so Claude Code falls back to its own terminal prompt. | `src/ask/hook.rs`, `plugin/hooks/hooks.json` |
| **Start hook** | Agent startup (`SessionStart`) | Static startup context JSON only | Always exits `0` (printing `{}` on fallback), never blocking agent start. | `src/start_hook.rs`, `plugin/hooks/start` |
| **`statusline-tap`** | Claude Code status line | Per-tab context-usage record under `~/Library/Application Support/<channel>/` | Never prints its own output or fails the status line; always `exec`s the user's original status line command even if recording fails. | `src/statusline_tap.rs` |
| **Hive scheduler & workers** *(optional, `RUSTERM_HIVE=1`)* | Thread inside `rustermd` (lazy on first request, or on start if `runs.sqlite3` exists) | Single-writer `runs.sqlite3` and `owner.lock` under `~/Library/Application Support/<channel>/hive/` (or `$RUSTERM_HIVE_HOME`) | Disabled by default. When enabled, transitions are written to SQLite before spawning a worker; restarting `rustermd` recovers active rows. `owner.lock` blocks two daemons from sharing one Hive directory. | `src/hive/mod.rs`, `src/hive/engine.rs`, `src/hive/store.rs`, `src/hive/worker.rs`, `src/hive/process.rs` |

## Key guarantees and why they exist

- **Window never blocks on `rustermd`.** The window draw thread reads an in-memory mirror populated by background reader/subscriber threads (`src/window_transport.rs`). A slow or stalled daemon cannot freeze typing or window redraws.
- **No double-resuming agent conversations.** On startup, if the PTY socket is occupied by a foreign user, refuses to answer, or speaks another protocol version, the window refuses to spawn local in-process shells (`src/start_window.rs`). Only when nothing listens and spawning fails does it fall back to in-process sessions.
- **Version mismatches stay non-destructive.** When a running `rustermd` speaks a different protocol version (current: `2`), the window opens an upgrade confirmation view (`src/daemon_upgrade.rs`) without altering running tabs or saved workspace files. Similarly, `workspaces.json` (format v2) leaves higher schema versions untouched (`src/store.rs`).
- **No `SIGHUP` on window exit.** `rustermd` starts in a detached session (`setsid`), and dropping `DaemonSessionTransport` only closes the client socket (`src/daemon_client.rs`).
- **Open-file headroom stays inside `rustermd`.** `rustermd` raises its own soft limit to `1,024` before launching tabs and restores the original limit for child processes (`src/open_files.rs`) so tabs do not inherit elevated limits.
- **Sandbox-safe Rush shims.** Shims live under `~/.<channel>/rush` rather than `/tmp` or `~/Library/Application Support` because reboots clear `/tmp` and agent sandboxes can block reading `~/Library/Application Support` (`src/rush_bridge.rs`).
- **Credentials stay off the daemon wire.** Claude API credentials stay in macOS Keychain (`com.faberline.rusterm.claude-api`) and are never transmitted over the `rustermd` socket (`src/auth.rs`).
- **Hooks degrade silently.** `start`, `ask-hook`, and `statusline-tap` never fail the host agent when the window or IPC is unavailable.

## Where to go next

- See [README.md](README.md) for the full documentation index and reading path.
- See [control-plane.md](control-plane.md) for the control socket RPC and MCP reference.
- See [window-and-rustermd.md](window-and-rustermd.md) for the non-blocking window/daemon design details.
- See [rush-runtime.md](rush-runtime.md) *(zh-Hant)* and [bundled-rush.md](bundled-rush.md) *(zh-Hant)* for Rush directory layout and bundling.
- Planned deep dives: `docs/lifecycle-and-state.md` (planned, #523), `docs/status-and-messaging.md` (planned, #524), `docs/storage.md` (planned, #525), `docs/security.md` (planned, #526), `docs/performance-and-troubleshooting.md` (planned, #527).
