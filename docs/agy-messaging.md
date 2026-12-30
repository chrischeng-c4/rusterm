# Sending `rusterm msg` replies from `agy` (#508)

Issue [#508](https://github.com/chrischeng-c4/rusterm/issues/508), part of epic
[#411](https://github.com/chrischeng-c4/rusterm/issues/411). Related to
[#491](https://github.com/chrischeng-c4/rusterm/issues/491),
[#414](https://github.com/chrischeng-c4/rusterm/issues/414), and
[#422](https://github.com/chrischeng-c4/rusterm/issues/422).

> **Status: implemented locally, not yet verified on real interactive `agy`.**
> The 2026-12-30 headless `agy` 1.6.5 check invoked `tools/call` 0 times; do
> not claim end-to-end real-CLI support yet.

On 2026-12-30 the owner approved a **send-only** scope: a newly launched
interactive `agy` tab is planned to reply to another tab through
`rusterm_send_message` using the existing `msg.send` control-plane operation.

No graphical interface changes are planned for this work, so no design update is
needed.

## Goal and non-goals

**In scope:**

- Give newly launched interactive `agy` tabs in Rusterm one MCP tool,
  `rusterm_send_message`, backed by the existing `msg.send` JSON-RPC operation.
- Use Rusterm's existing `--add-dir` integration folder
  (`<data folder>/agent-start/agy`) so nothing is written to user, global, or
  project `agy` configuration.
- Preserve existing hooks, user-managed MCP servers, settings, workspace trust
  dialogs, tool approval prompts, sandbox behavior, and the
  `RUSTERM_AGENT_CONTEXT` integration switch.
- Keep the existing general-purpose `rusterm mcp` server, already-open tabs, and
  programs launched outside Rusterm unchanged.

**Out of scope (separate work):**

- Persistent mail or offline mailboxes.
- Shell compatibility changes beyond the existing Rush / `wt exec` launch path.
- Automatic trust, auto-approval, or sandbox changes.
- Exposing any other Rusterm MCP tool (such as reading screens, listing tabs,
  sending raw input, opening tabs, creating worktrees, or asking questions)
  through the `agy` integration.

## Documented CLI mechanism vs. measured behavior

The candidate delivery mechanism is based on two official Antigravity CLI docs:

- [CLI discovery rules](https://antigravity.google/docs/customization-discovery/)
  (loading customizations from an `--add-dir` folder)
- [MCP configuration](https://antigravity.google/docs/mcp/?tab=cli)
  (MCP stdio server configuration for CLI sessions)

**Keep documented support separate from real measured behavior.** What has been
verified on real `agy` 1.6.4 is recorded in [agy.md](agy.md):

| Aspect | Status | Notes |
|---|---|---|
| `--add-dir <folder>` loads `.agents/hooks.json` for that session only | Measured (`agy` 1.6.4) | Recorded in [agy.md](agy.md) |
| Hook inherits the tab environment (`RUSTERM_SESSION_ID`, `RUSTERM_SOCKET`) | Measured (`agy` 1.6.4) | Recorded in [agy.md](agy.md) |
| `--no-server --add-dir --print --output-format stream-json` with `<add-dir>/.agents/mcp_config.json` and a synthetic stdio server | Measured once (`agy` 1.6.5, 2026-12-30) | Received `initialize` and `tools/list`; the 3 inherited synthetic values (tab, Profile, socket) matched; `tools/call` count was 0; no permission prompt was seen; no real message was sent |
| Private-`HOME` interactive PTY launch (`--no-server --add-dir --prompt-interactive`, commit `57275afa`, 2026-12-30) | Stopped at sign-in prompt | Initial PTY did not become ready; after adding terminal query replies, `agy` stopped immediately at sign-in text. Nobody answered prompts on the user's behalf; `initialize`, `tools/list`, `tools/call`, and `msg.send` were all 0; no conversation was created and resume could not be tested |
| Direct preflight with the same compiled Rusterm binary against a synthetic peer | Measured (preflight only) | Sent 1 request directly from the Rusterm binary; this was **not** delivery through `agy` |
| Synthetic E2E: compiled `rusterm mcp --send-only` → real `msg.send` → isolated synthetic receiver tabs | Measured (synthetic) | Verified live tab rename, single multiline Chinese delivery, and split-pane Codex draft/question protection; real Codex Command Center layout remains unverified |
| Interactive `agy` discovers and loads `<data>/agent-start/agy/.agents/mcp_config.json` | **Unverified** | Interactive run stopped at sign-in before MCP loading |
| Real message delivery through `rusterm_send_message` from `agy` | **Unverified** | `tools/call` was 0 in both real-CLI runs |
| Coexistence with existing user-managed MCP servers | **Unverified** | Not tested |
| Actual workspace trust and per-tool approval prompts for `rusterm_send_message` | **Unverified** | Not tested |
| Fresh vs. resumed (`--conversation <id>`) launches and `/clear` | **Unverified** | No conversation was created |
| Multiple `--add-dir` folders (user folder + Rusterm folder) | **Unverified** | Also noted in [start-hook.md](start-hook.md) |
| Shared server (`--server`) | Out of scope / unverified | Rusterm passes `--no-server` ([agy.md](agy.md)) |

Keep real-CLI checks separate from synthetic tests:

- On 2026-12-30, a single `agy` 1.6.5 run with
  `--no-server --add-dir --print --output-format stream-json`, a temporary
  directory, and a synthetic stdio server received `initialize` and
  `tools/list`. The 3 inherited synthetic values (tab, Profile, and socket)
  matched. `tools/call` was 0, no permission prompt was seen, and no real
  message was sent.
- On 2026-12-30, a private-`HOME` interactive PTY check (at commit `57275afa`)
  did not become ready on the first attempt; after adding terminal query
  replies, `--no-server --add-dir --prompt-interactive` stopped immediately at
  the sign-in text. Nobody answered prompts on the user's behalf;
  `initialize`, `tools/list`, `tools/call`, and `msg.send` were all 0, no
  conversation was created, and resume could not be tested. A separate direct
  preflight using the same compiled Rusterm binary against a synthetic peer
  sent 1 request, which is **not** `agy` delivery.

Before claiming real end-to-end support, a separately authorized interactive
check must record the exact `agy` version, launch mode, approval prompt
behavior, and delivery result. Unverified cases stay marked as unverified.

## Launch and message path

```text
rusterm wt new --agent agy / rusterm tab open --cwd <dir> --agent agy / Rush 0.9.4+ typed `agy`
  -> start_hook::agent_args(<data>) verifies & restores <data>/agent-start/agy
  -> launches `agy --no-server --add-dir <data>/agent-start/agy ...`
  -> `agy` loads existing `.agents/hooks.json` (`SessionStart` brief)
     AND the Rusterm-owned send-only MCP configuration
  -> MCP server starts in send-only stdio mode with the tab's environment
  -> `agy` calls `rusterm_send_message({ "to": ..., "message": ... })`
  -> server attaches caller identity from environment (`_caller`)
  -> forwards `msg.send` over `RUSTERM_SOCKET` (45 s tool timeout)
  -> returns delivery result, refusal (`not_done`), cancellation, or `unknown`
```

### Dedicated send-only MCP stdio server

This feature adds a dedicated send-only sub-mode, `rusterm mcp --send-only`,
independent from the full `rusterm mcp` server (`src/mcp.rs`, `src/cli.rs`,
implemented in `src/agy_msg_mcp.rs`).
The existing `rusterm mcp` command takes no `serve` subcommand (only no
arguments or `--help`/`-h`), so `--send-only` is added as a standalone flag for
this mode.

The managed MCP configuration file written under Rusterm's `agy` integration
folder is `<data>/agent-start/agy/.agents/mcp_config.json`, using the dedicated
server key **`"rusterm-agy-send"`** (separate from a user's own `"rusterm"`
entry), with `args: ["mcp", "--send-only"]`,
`enabledTools: ["rusterm_send_message"]`, and the locally implemented
per-tool eager schema from
[Configure eager tools](https://antigravity.google/docs/mcp/?tab=cli):
`tools: { "rusterm_send_message": { "eager": true } }` (with no root-level
`eager` field on the server entry). Pre-registering a tool as eager does not
grant trust, does not bypass tool approval prompts, and does not mean real
`agy` has successfully sent a message; behavior after signing in to real
`agy` remains untested, and why an older config with only `enabledTools` (or
root-level `eager`) behaved as it did has not been verified.

Contract:

1. **Tool advertisement (`tools/list`)**: returns **only**
   `rusterm_send_message`. No other tool is listed, even when `RUSTERM_HIVE=1`
   or when `rusterm_ask_user` would be offered by the general-purpose server.
2. **Tool execution (`tools/call`)**: accepts **only** `rusterm_send_message`.
   Every other tool name (including `rusterm_list_tabs`, `rusterm_tab_status`,
   `rusterm_read_screen`, `rusterm_send_input`, `rusterm_open_tab`,
   `rusterm_new_worktree`, `rusterm_ask_user`, and `rusterm_pipeline_*`) is
   rejected with JSON-RPC `ERR_INVALID_PARAMS` (`-32602`, unknown tool) and is
   never forwarded over the control socket.
3. **Scoped `initialize` instructions**: describes only sending replies with
   `rusterm_send_message` and verifying the destination. It does not instruct
   the agent to invoke tools that are absent from the send-only server.
4. **General-purpose server unchanged**: `rusterm mcp` without send-only mode
   keeps all existing tools, schemas, instructions, and validation rules
   unchanged.
5. **No stdout diagnostics**: JSON-RPC 2.0 traffic stays newline-delimited on
   `stdin`/`stdout`; any diagnostics go to `stderr` only.

### Caller identity is server-owned

The caller's identity must come strictly from the Rusterm tab environment owned
by the server process — never from tool arguments provided by the model:

- The send-only `rusterm_send_message` input schema exposes only:
  - `to` (required string)
  - `message` (required string)
  - `additionalProperties: false`
- Client-supplied identity or routing override fields (`_caller`,
  `from_session_id`, `from_label`, `caller_workspace`) are rejected by schema
  validation and stripped before sending any RPC request.
- The server derives and attaches:
  - `from_session_id` (verified `u64` from `RUSTERM_SESSION_ID`)
  - `_caller` (`session_id`, `profile_id` from `RUSTERM_SESSION_ID` and `RUSTERM_PROFILE_ID`)
  - `caller_workspace` (from `RUSTERM_WORKSPACE` when non-empty, only after socket ownership passes)
  - Never sets `from_label` (the window derives the live sender label from `from_session_id`, so tab renames stay accurate).
- **Strict socket binding and fail closed**: `verified_caller` in
  `src/agy_msg_mcp.rs` requires `RUSTERM_SOCKET` to be present and non-blank,
  `RUSTERM_TAB_SOCKET` to be present, non-blank, and match the resolved socket,
  `RUSTERM_PROFILE_ID` to be non-blank, and `RUSTERM_SESSION_ID` to parse as
  `u64`. Any missing, blank, or mismatched value fails closed with `not_done`
  and zero socket writes, never falling back to the default socket.

### Existing `msg.send` operation and delivery semantics

The send-only server reuses the existing `msg.send` control-plane method
([control-plane.md](control-plane.md)) and its delivery/draft protection rules
([message-and-draft.md](message-and-draft.md)):

- **Single recipient only (`@all` rejected)**: accepts a single destination
  tab selector (numeric `session_id`, tab UUID `tab_id`, `<tab-name>`, or
  `<workspace>:<tab-name>`). Rejects `@all` (case/whitespace variants),
  blank/empty targets, and control/multiline targets with `not_done` and zero
  socket writes.
- **Single delivery and sender label**: forwards `msg.send` at most once per
  call with derived `from_session_id`, `_caller`, and optional
  `caller_workspace` (never `from_label`).
- **Strict outcome and `deliveries` classification**:
  - Only a single `deliveries[0].status == "delivered"` counts as success (`isError: false`).
  - `failed` returns `isError: true`, requires a non-blank string `reason`
    (else `unknown`), preserves the reason, and distinguishes `not_done` from
    explicit `unknown` or legacy uncertain errors
    (`caller::Outcome::of_an_older_window`).
  - `starting` returns `isError: true` with `outcome: "unknown"` (queued for a
    not-started tab; delivery is unconfirmed and must not be resent).
  - Missing, non-array, empty, or multi-entry `deliveries`, unrecognized
    `status`, malformed JSON, `ok: false` without a non-blank string `error`,
    wrong-typed `outcome` values, dropped connections, timeouts, and response
    lines exceeding 1 MiB (`control::MAX_LINE_BYTES`) all conservatively return
    `unknown`.
  - Never resends automatically and never outputs a fallback terminal command.
- **Queue-inclusive 45 s deadline**: computes a single monotonic `deadline` at
  request acceptance (`Instant::now() + control::limits().tool`). Jobs that
  expire while queued or before connecting do not connect or write and return
  `not_done`. If expiration occurs after connecting/serializing and before the
  first write, a connection may already have been opened without writing any
  bytes (`write_all_bounded` still returns `(0, true)` and `not_done`).
  `write_all_bounded` checks `deadline` before the first write and before every
  partial or `Interrupted` retry. `read_line_bounded` checks `deadline` before
  reading and after a read that does not yet contain a newline (and caps lines
  at 1 MiB); a complete newline-terminated reply already received upon waking
  may be accepted as confirmation.
- **Cancellation serialized with result confirmation**: a single bounded FIFO
  worker (`MAX_QUEUE = 16`) keeps the stdin loop responsive to `ping` and
  `notifications/cancelled`. Matching active calls shut down the cloned UDS
  stream outside the lock; matching queued calls are removed and return
  `not_done`. After reading a reply, cancellation state and `active` cleanup
  are checked under the same `Shared` lock: if cancelled before confirmation,
  only a genuine explicit `"outcome": "not_done"` with valid error/reason text
  stays `not_done`; delivered replies and legacy text-inferred `not_done`
  conservatively return `unknown`.
- **Synthetic verification**: isolated unit, stdio, and E2E tests (using
  `cmd.alone()`, private `0o700` dirs, synthetic sockets, and `slow_app::App`)
  verify the surface, caller binding, strict `deliveries` and legacy/invalid
  classification, 1 MiB cap, queue-inclusive deadline, cancel-vs-reply race,
  live tab rename, single multiline Chinese delivery, and split-pane Codex
  draft/question protection. Real interactive `agy` checks and real Codex
  Command Center layouts remain unverified.

## Compatibility with existing start hook, settings, and trust

- **Existing start hook preserved**: the existing `.agents/hooks.json`
  `SessionStart` hook (`#422`, [start-hook.md](start-hook.md)) stays in
  `<data folder>/agent-start/agy/` and keeps delivering the startup brief once.
- **No user/global/project config edits**: Rusterm never writes to user-global
  `agy` configuration, plugin directories, permission allowlists, trust stores,
  or the user's project directory.
- **User-managed MCP servers preserved**: Rusterm does not overwrite, merge, or
  delete user-configured MCP servers.
- **Normal trust and tool approval retained**: Rusterm never writes trust
  hashes or approval settings and never passes bypass flags. Workspace trust
  and `rusterm_send_message` tool approval remain the owner's decision.
- **Integration switch respected (`RUSTERM_AGENT_CONTEXT=0`)**: when the
  integration switch is off, Rusterm adds neither `--add-dir` nor the hook nor
  the send-only MCP configuration.
- **Existing launch helpers preserved**: `wt exec`, `RUSTERM_AGENT_ARGS`, and
  `once_flags: ["--no-server"]` ([agent-launch.md](agent-launch.md)) continue
  to work the same way.

## Writable integration directory safety

Because `--add-dir` makes `<data folder>/agent-start/agy` part of the agent's
workspace, the agent may be able to modify files in it. Rusterm must keep the
same guarantees already enforced by `claude_tab::write_folder`
([start-hook.md](start-hook.md#the-folder-that-agy-gets)):

1. **Verify on every launch**: every time a tab opens or `agent_args` prepares
   the folder, compare every Rusterm-owned file (`.agents/hooks.json` and
   `.agents/mcp_config.json`) byte-for-byte against what this build expects.
2. **Restore tampered or extra files atomically**: if any file differs or any
   unexpected entry appears (other than non-executable `.DS_Store`), or if a
   subdirectory cannot be listed, replace the folder atomically via
   `renamex_np(RENAME_SWAP)` and keep the previous folder aside as
   `.<name>-kept-<id>` without deleting unknown files.
3. **Refuse symlinks**: inspect entries with `symlink_metadata` so symlinks are
   never followed or written through. If `agent-start/` itself is a symlink or
   not a directory, refuse to offer the folder at all.
4. **Fail closed if restoration fails**: if the folder cannot be verified or
   restored (for example due to permissions), do not pass `--add-dir` in
   `RUSTERM_AGENT_ARGS`.
5. **Trusted executable path only**: the command recorded in the send-only MCP
   config uses the resolved Rusterm executable path from the running build,
   never paths taken from repository files, workspace names, or terminal output.

## Launch modes, versions, and unavailable tool behavior

| Scenario | Expected behavior |
|---|---|
| New worktree (`rusterm wt new --agent agy` / `rusterm_new_worktree`) | Receives `--no-server --add-dir <data>/agent-start/agy` when integration is on; hook and send-only MCP config are verified first |
| Existing folder (`rusterm tab open --cwd <dir> --agent agy` / `rusterm_open_tab`) | Same launch path as new worktree, without running `git` |
| Fresh launch via Rush 0.9.4+ | Rush reads `RUSTERM_AGENT_ARGS` and adds `--no-server --add-dir <data>/agent-start/agy` |
| Resumed launch (`agy --no-server --conversation <id>` or Rusterm tab resume) | Same `--add-dir` rules when launched through Rush 0.9.4+ or Rusterm resume (real CLI loading behavior still to be measured) |
| Integration off (`RUSTERM_AGENT_CONTEXT=0`) | `wt exec` keeps `--no-server`; typed `agy` in Rush injects no arguments; no `--add-dir`, no start hook, no send-only MCP server |
| Older Rush (0.9.3 and earlier) | Does not read `RUSTERM_AGENT_ARGS`; `agy` starts as typed without hook or MCP config |
| Already-open tabs | Keep their original environment; however, an already-open shell that restarts `agy` may re-read the shared `<data>/agent-start/agy/` integration folder, so Rusterm cannot guarantee old tabs will never read updated files there |
| Launched outside Rusterm | No `--add-dir`, no hook, and no caller identity; send-only MCP tool refuses to act as any tab |
| Older `agy` without MCP discovery or when tool is unavailable | Tool is absent or returns an error; Rusterm never retries automatically or types a fallback command into a terminal |

## Verification plan

1. **Isolated fixture tests (no real `agy`, no real user home, no real endpoints)**:
   - MCP discovery and `tools/list` in send-only mode returns only
     `rusterm_send_message` with schema exposing only `to` and `message`.
   - `tools/call` rejects every non-send tool name and every client-supplied
     identity override field (`_caller`, `from_session_id`, `from_label`,
     `caller_workspace`).
   - Caller identity is attached solely from tab-owned environment variables, and
     missing/mismatched ownership fails closed with `not_done`.
   - Delivery, sender label, ambiguous target, unavailable tab, refusal
     (`not_done`), cancellation, and uncertain (`unknown`) results match the
     existing `msg.send` contract with zero automatic resends and no fallback
     terminal command.
   - Integration folder verification restores modified/extra files, keeps
     previous contents aside, refuses symlinks, and fails closed when
     unwritable.
   - Existing `.agents/hooks.json` start hook and general-purpose `rusterm mcp`
     server keep their existing behavior.
   - Integration off (`RUSTERM_AGENT_CONTEXT=0`) omits `--add-dir`, hook, and
     MCP config.
2. **Separately authorized real interactive check**:
   - Test with a real interactive `agy` tab when authorized by the owner.
   - Record version, fresh vs. resumed launch, trust and tool approval prompts,
     coexistence with user-managed MCP servers, and actual message arrival.
   - Leave any unchecked case explicitly marked as unverified.
3. **Repository checks and independent review** before merge.
