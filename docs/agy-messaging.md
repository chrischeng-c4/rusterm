# Sending `rusterm msg` replies from `agy` (#508)

Issue [#508](https://github.com/chrischeng-c4/rusterm/issues/508), part of epic
[#411](https://github.com/chrischeng-c4/rusterm/issues/411). Related to
[#491](https://github.com/chrischeng-c4/rusterm/issues/491),
[#414](https://github.com/chrischeng-c4/rusterm/issues/414), and
[#422](https://github.com/chrischeng-c4/rusterm/issues/422).

> **Status: design in progress (not yet implemented or available).**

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
| Interactive `agy` discovers and loads `<data>/agent-start/agy/.agents/mcp_config.json` | **Unverified** | Interactive CLI was not tested |
| Real message delivery through `rusterm_send_message` | **Unverified** | Not tested (`tools/call` was 0, no real message sent) |
| Coexistence with existing user-managed MCP servers | **Unverified** | Not tested |
| Actual workspace trust and per-tool approval prompts for `rusterm_send_message` | **Unverified** | Not tested |
| Fresh vs. resumed (`--conversation <id>`) launches and `/clear` | **Unverified** | Not tested |
| Multiple `--add-dir` folders (user folder + Rusterm folder) | **Unverified** | Also noted in [start-hook.md](start-hook.md) |
| Shared server (`--server`) | Out of scope / unverified | Rusterm passes `--no-server` ([agy.md](agy.md)) |

On 2026-12-30, a single run of `agy` 1.6.5 with
`--no-server --add-dir --print --output-format stream-json`, a temporary
directory, and a synthetic stdio server successfully received `initialize` and
`tools/list`. The 3 inherited synthetic values (tab, Profile, and socket)
matched. `tools/call` was invoked 0 times, no permission prompt was seen, and
no real message was sent. Interactive CLI behavior, real delivery, coexistence
with existing servers, and actual approval were not verified.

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

This design adds a dedicated send-only sub-mode, `rusterm mcp --send-only`,
independent from the full `rusterm mcp` server (`src/mcp.rs`, `src/cli.rs`).
The existing `rusterm mcp` command takes no `serve` subcommand (only no
arguments or `--help`/`-h`), so `--send-only` is added as a standalone flag for
this mode.

The candidate MCP configuration file written under Rusterm's `agy` integration
folder is `<data>/agent-start/agy/.agents/mcp_config.json`, exposing only
`rusterm_send_message`.

Planned contract:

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
- The server attaches `_caller` (`session_id`, `profile_id`) using the existing
  `cli::add_caller` check, which requires `RUSTERM_SOCKET` to match
  `RUSTERM_TAB_SOCKET`.
- **Fail closed when unowned**: if the send-only server runs without valid
  tab-owner environment variables (`RUSTERM_SOCKET` / `RUSTERM_TAB_SOCKET`
  mismatch, missing `RUSTERM_PROFILE_ID`, or missing/invalid
  `RUSTERM_SESSION_ID`), it must refuse the call with `not_done` rather than
  acting as an external client or guessing another tab.

### Existing `msg.send` operation and delivery semantics

The send-only server reuses the existing `msg.send` control-plane method
([control-plane.md](control-plane.md)) and its delivery/draft protection rules
([message-and-draft.md](message-and-draft.md)):

- **Recipients and errors**: preserves existing rules for numeric `session_id`,
  tab UUID (`tab_id`), `<tab-name>`, `<workspace>:<tab-name>`, and `@all`,
  including `ambiguous_target` errors and unavailable/not-started tabs.
- **Single delivery and sender label**: a delivered message arrives once with
  the sender label derived from the calling tab.
- **Refusal (`not_done`)**: validation errors, refused targets, or explicit
  `outcome: "not_done"` responses return `isError: true` with
  `structuredContent: { "outcome": "not_done", "error": ... }`.
- **Cancellation**: `notifications/cancelled` for an in-flight call must be
  handled accurately without claiming delivery succeeded and without resending.
  If the request was already sent to the control socket before cancellation, the
  result is uncertain unless the window explicitly reports `not_done`.
- **Uncertain result (`unknown`)**: timeout, broken socket, unreadable reply, or
  any window error with `outcome: "unknown"` (including a message that may have
  been submitted) returns `isError: true` with
  `structuredContent: { "outcome": "unknown", "error": ... }`.
- **Timeout budget**: uses `Patience::of_a_tool()` (45 s) so the tool returns
  `unknown` before typical 60 s MCP client timeouts.
- **Never resend automatically**: the server performs at most one `msg.send`
  request per tool call. It never retries automatically and never suggests or
  executes a fallback terminal command (such as typing `rusterm msg send` into a
  terminal).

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
| Integration off (`RUSTERM_AGENT_CONTEXT=0`) | Keeps `--no-server`; no `--add-dir`, no start hook, no send-only MCP server |
| Older Rush (0.9.3 and earlier) | Does not read `RUSTERM_AGENT_ARGS`; `agy` starts as typed without hook or MCP config |
| Already-open tabs | Keep their original environment; open a new tab after updating to receive the integration |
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
