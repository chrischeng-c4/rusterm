# Rusterm Control Plane, CLI, and MCP Server

Rusterm exposes a local Unix-domain-socket control plane so scripts, subagents, and Claude Code can discover workspace topology, spawn sibling worktrees, inspect terminal output, and drive sessions programmatically without AppleScript or UI automation.

## 1. Socket Architecture & Environment Injection

When Rusterm starts a live window, `src/control.rs` (`ControlServer`) binds a newline-delimited JSON-RPC Unix domain socket:

- **Default socket path**: `/tmp/rusterm-ctl-<uid>.sock` (resolved via `geteuid()`, overridable on the client via `RUSTERM_SOCKET`).
- **Permissions & safety**:
  - Socket file mode is locked to `0600` (current user only).
  - `prepare_socket_path` refuses symlinks, non-socket files, and sockets owned by a different UID.
  - Both ends check the user of the other end (`src/peer.rs`, `getpeereid`). This holds for the control socket and for the `rustermd` socket (`/tmp/rusterm-pty-<uid>.sock`), for the window, the CLI, MCP, `rusterm tty` and Hive. A server drops a connection of another user.
  - A client also refuses a socket path that is a symlink, is not a socket or belongs to another user, and says which (`Not connected: …`). The window then has the title `Rusterm · cannot reach rustermd`. The path can change between this look and the connect, so the check of the peer is the one that counts.
  - The window then starts no in-process shell, because tabs may still run in `rustermd`. `rustermd` itself removes what is left at its path when nothing answers there and it belongs to its own user, a socket or a plain file. It refuses a link and a file of another user.
  - Stale sockets left behind by a crashed instance (`ECONNREFUSED`) are cleaned up before binding; an already-active socket prevents duplicate binding.
  - Removed cleanly on `Drop` only if `(st_dev, st_ino)` matches the socket bound by that process.
- **Framing & limits**:
  - Newline-delimited JSON: one request per line, one response per line.
  - Requests are limited to 1 MiB and 32 concurrent client threads. Ordinary requests time out after 15 seconds; the error says whether nothing was done or whether the command may still be carried out. The `rusterm` command and the MCP tools wait longer than that, 60 seconds in all, so that this error reaches them; see [carried out, not carried out, not known](#carried-out-not-carried-out-not-known). Keep the connection open until the answer: what a caller has given up is not begun any more. A caller that closes only its writing side counts as gone too, although it can still read the answer. For `tab.send` and `msg.send` the error says "nothing was typed": a tab without a shell can have been started for them. For `tab.open`, `workspace.create`, `tab.reopen` and the last `tab.close` of a workspace the error names what exists by then (a worktree, a tab), because a second try can make a second tab; see [window-and-rustermd.md](window-and-rustermd.md#commands-that-start-a-shell-or-make-a-worktree). `tty.run` keeps its connection open for the lifetime of the interactive command.
- **Auto-injected session environment (`src/sessions.rs`)**:
  Every tab spawned by Rusterm automatically receives:
  - `RUSTERM_PROFILE_ID` identifies the owner. `RUSTERM_AUTH_SOURCE` is `native`, `oauth` or `api_key`. Neither variable contains credentials.
  - `RUSTERM_SESSION_ID`: numeric session ID of that tab.
  - `RUSTERM_TAB_ID`: stable UUID of that tab. It is saved with the tab and survives a restart of Rusterm, a GUI re-attach to `rustermd`, moving, pinning, sorting and `tab.reopen`. A new tab gets a new one. Tabs saved by an older version get one when first loaded. **Keep this one** to refer to a tab later.
  - `RUSTERM_SESSION_ID`: numeric session ID of that tab. It is kept for compatibility and **can change after a restart**, so a saved number can later name a different tab.
  - `TERM_PROGRAM=rusterm`, `TERM_PROGRAM_VERSION` (the Rusterm version, as `rusterm --version` shows it first), `LC_TERMINAL=rusterm` and `LC_TERMINAL_VERSION` (the same version; ssh can forward these with `SendEnv LC_*`).
  - `RUSTERM_WORKSPACE`: display name of the owning workspace (when non-empty).
  - `RUSTERM_SOCKET`: active control socket path (when the control server is running).
  - `RUSTERM_TAB_SOCKET` and `RUSTERM_TAB_PTY_SOCKET`: sockets of the instance that created the tab. Do not override them. When `RUSTERM_SOCKET` or `RUSTERM_PTY_SOCKET` points to another instance, the CLI acts as an external client and does not send this tab's session, workspace or profile.

The CLI uses `RUSTERM_SOCKET` to reach the instance. `RUSTERM_WORKSPACE` records the name at launch. Some commands use that name as a default, while `rusterm tab list` lists all workspaces unless given `--ws`. For the caller's current workspace, use `rusterm tab status "$RUSTERM_SESSION_ID" --json` even when another tab has focus.

### Profile scope

The CLI and MCP server derive the caller from the managed terminal environment. The GUI checks its session ID and profile ID. A hidden tab continues to resolve workspaces, sessions, messages and closed tabs in its own profile. It cannot switch the visible profile. External commands follow the GUI selection, with one exception: a `tab_id` names one tab of any profile (`session_id`, `target` or `to`), and a tab without a shell then starts with that profile's own sign-in. `tab.focus` on such a tab also selects its profile. Numbers, names and workspaces always refer to the selected profile. This routing helps avoid accidental cross-account operations. All processes under the same macOS user still share filesystem and local socket access.

Custom profiles use `CLAUDE_CONFIG_DIR=~/.rusterm/profiles/<id>/claude`, with the home path expanded. Server replies carry a non-secret binding. A tab retains its source after the new-tab default changes. Reuse requires a matching path and source. Profile setup and credential changes are available in the GUI.

Profile tabs start with a clean Anthropic environment. A tab with a custom profile drops every inherited `ANTHROPIC_*` variable (the model choice too) and the variables that select another provider or sign-in (`CLAUDE_CODE_USE_*`, `CLAUDE_CODE_OAUTH_*` and similar). The `claude` launcher of the profile drops them again as its last step, so a shell startup file such as `.zshrc` cannot set them back. Default keeps the environment as it is.

Limits:

- Another `claude` program, called by its full path or through an alias, does not pass through the launcher.
- Claude Code applies the `env` of its own settings files (user, project, managed). Rusterm does not change those. With an API key, `ANTHROPIC_BASE_URL` is set on the command line, which was seen to win over user, project and local settings with Claude Code 2.1.353. Managed settings and proxy or certificate variables were not tested.

A profile folder is private to the user (`0700`); Rusterm sets this again when it uses the folder, and refuses a symlink or a folder of another user. The key helper gives no key for a profile that `workspaces.json` no longer lists, or when it cannot read the list.

The PTY daemon uses protocol 2 for profile-aware spawn, layout, and pipeline requests. The GUI leaves an incompatible daemon running and offers to close the window or to stop it and reopen; see [upgrading](upgrading-to-profiles.md). `rusterm daemon status` and `rusterm daemon stop` work with both protocol versions. Find and Clear use the requests `search`, `scroll_to_match` and `clear_scrollback`, which are part of protocol 2; see [terminal input and rendering](terminal-input-and-rendering.md#find-f-and-clear-k).

### Agent instructions

An agent in a tab gets the built-in [brief](agent-context.md) by a [start hook](start-hook.md). Both the GUI and the PTY daemon also use the Rush bridge to pass it as `RUSTERM_AGENT_BRIEF`, a startup handoff to the interactive shell, which Rush consumes before reading profile files and passes as one extra `--append-system-prompt` argument to supported Claude Code launches. A tab in which the hook gives the text gets an empty `RUSTERM_AGENT_BRIEF`, so the text is there once. Shell assignments, workspace names, repository files and terminal output never supply the brief. `RUSTERM_AGENT_CONTEXT=0` turns both ways off. This does not change permissions.

`rusterm help agent` prints that same brief plus the [guide](agent-guide.md) offline. MCP clients receive server instructions during initialization. No MCP servers are automatically registered. Test the brief and the guide without sending commands to a live tab. Verify named launches, resume, explicit prompt overrides, noninteractive invocations, opt-out, the absence of the brief in child environments and that the text is there once.

### Wire Format

Request:
```json
{"id":1,"method":"workspace.list","params":{}}
```

Success response:
```json
{"id":1,"ok":true,"result":{...}}
```

Error response:
```json
{"id":1,"ok":false,"error":"session 99 not found","outcome":"not_done"}
```

`outcome` is `not_done` or `unknown`, see the next section. It is new (#354): a window from before it does not send it, and an older client does not read it.

### Carried out, not carried out, not known

An answer can be missing although the command was carried out: the window or the Mac is busy, the window ends, or the connection is lost. A caller that takes this for a failure and sends again opens a second tab or types a text twice (#354). So there are three cases, and a script can tell them apart:

| Case | Exit code | `--json`, on stdout | stderr | MCP tool |
|---|---|---|---|---|
| Carried out | 0 | the result | nothing, or one line that it waits | the result, `isError: false` |
| Not carried out | 1, or 2 for a command line that is wrong | nothing | `error: …` | `isError: true`, `structuredContent.outcome` is `not_done` |
| Not known | 3 | `{"outcome": "unknown", "error": "…"}` | `error: …`, and how to look | `isError: true`, `structuredContent.outcome` is `unknown` |

`structuredContent` also has the text as `error`. The errors that a `rusterm_pipeline_*` tool gets from `rustermd` do not have it, because they do not say whether it has begun. Before #354 the case "not known" was exit code 1 without output on stdout; the rest is as it was.

**Not known** means: look before you send it again. It is one of these:

- There was no answer in time, the connection ended before the answer, or the answer cannot be read.
- The window says that it took too long and that the command may still be carried out, or what exists by then, such as a worktree or a tab.
- The window says that a part of the text may have arrived, or that a message may have been sent. That includes a message that is still in the input box after Enter: Claude Code can take the Enter later. It includes a message behind which another client typed, too: an Enter there sends both. And it includes a message that is in the input box when the last look was too slow or without bracketed paste, and one behind which the box could not be read. In the other cases, without other input and without the Enter of Rusterm it is certain that a message was not sent, also when a question came up or the box does not hold exactly the message. When the box did not react before the message, nothing of the message was typed, and that is certain too.
- `tab open` made the tab, but the line of `--cmd` was not typed, or may not have been.
- The window could not start the thread that finishes the command.

**Not carried out** does not mean that nothing is there. The error says what is left, for example a message that stands in the input box without Enter.

- A command that only reads (`profile list`, `ws list`, `ws discover`, `tab list`, `tab closed`, `tab status`, `tab read`, `tab wait`, `msg history`, and `config auto-nudge` without a value) can always be asked again. Without an answer it ends with 1, and the text says so.
- `msg send` ends with 0 when the window answered, also when a delivery has the status `failed`, as before. A delivery that may have arrived all the same also has `"outcome": "unknown"`.
- `wt new` has the same codes ([new-work.md](new-work.md#when-it-returns)). `restart` has its own ([restart-window.md](restart-window.md)). `pipeline` ends with 1 for each error, also when it is not known. `tty` returns the code of the program, and 125 for each error of its own, also when the connection is lost.

**Why 60 seconds.** The window gives up after 15 seconds. That answer is written by the thread of the connection and does not need the thread of the window. But on a busy Mac that thread is late too: for 55 ms of work a program that macOS held back needed up to 19 s (#318). The old limit left 2 seconds for it. 60 seconds leave 45, more than twice the longest time seen. It is not longer because the shell tool of an agent often ends a command after 120 seconds, and then nobody reads the text at all. The limit counts from the moment the request is sent, however many pieces the answer comes in. `wt new` asks the window three times and has one limit for all three; what git needs in between does not count.

**An MCP tool waits 45 seconds**, because some clients give up on a tool after 60 seconds, and then nobody hears "not known". That leaves 30 seconds for the answer of the window, still more than the longest time seen.

**While it waits.** After 17 seconds the command writes one line to stderr, `Rusterm has not answered yet, still waiting.`, and never a second one. The window has said by then what goes on, for example that git still works, so the line comes only when the window itself is late. An MCP tool writes no such line, and neither does `tty`, which waits for its user.

**A second try does the work again.** Rusterm does not see that two commands are the same one; a number for that is #362.

**Different versions.** A new command line with an older window knows the case from the text of the error. Some of those texts are the same for a text that was typed and one that was not; then it says "not known". An older command line with a new window ignores `outcome` and ends with 1, as before.

## 2. JSON-RPC Method Reference

See `src/lib.rs` (`scoped_control`, `answer_control`, and the `app.restart` / `ask.user` / `tty.run` handlers) for the authoritative method list.

Workspace selectors (`workspace`) accept either a workspace `name` (exact match first, then unique case/invisible-character-insensitive match) or a 0-based `index` (integer; numeric strings also fall back to index lookup). When `workspace` is omitted or `null` in methods that default it, Rusterm uses the currently selected workspace (or `RUSTERM_WORKSPACE` in the CLI). When the CLI populates `workspace` or `caller_workspace` from `RUSTERM_WORKSPACE` rather than an explicit flag, it also sends `workspace_from_env: true` or `caller_workspace_from_env: true` so the window resolves the calling tab (`_caller.session_id`) to the workspace that currently holds it, even after a rename ([pane-names.md](pane-names.md#workspace-names)).

### Target Selectors (Cross-Session Tab Methods)

Every `session_id` parameter below (and `--session` / `<id>` in the CLI, and `session_id` in the MCP tools) takes the numeric ID or the tab's UUID. An unknown UUID fails with `no tab with id <uuid>`. A restored tab that has no shell yet has `"session_id": null`. A Claude tab in this state has the status `"not_started"` and is named by its UUID or its name: `tab.focus` starts it, `tab.close`, `tab.pin`, `tab.move` and `tab.auto_nudge` do not, and `tab.read` fails with `tab '<name>' has not started`. `tab.send` and `msg.send` start it in the background and answer at once; the text follows when Claude is ready ([restart-window.md](restart-window.md)). `tab.send` then answers `{ "sent": false, "starting": true, "tab_id", "name" }`. A plain shell tab in this state is named only by its UUID, and any method but `tab.status` and `tab.wait` starts its shell first. Tab info objects (`tab.list`, `tab.status`) include `"tab_id"`.

`tab.status`, `tab.read`, `tab.send`, `tab.wait`, `tab.focus`, `tab.close`, `tab.pin`, `tab.move`, `tab.auto_nudge`, and `msg.send` accept **either** a numeric `session_id` (backward-compatible) **or** a flexible `target` selector string (with optional `caller_workspace`):

- `<session_id>`: Numeric session ID (e.g. `19`).
- `<tab_id>`: The tab's UUID (`RUSTERM_TAB_ID`), in any letter case.
- `<tab-name>`: Tab name in `caller_workspace` (e.g. `ui-platform`).
- `<workspace>:<tab-name>`: Tab name in a specific workspace (e.g. `test-platform:qa-34`).
- `@all`: Broadcast to all tabs in `caller_workspace` excluding the sender (`msg.send` only).

If a selector matches more than one tab, Rusterm returns an `ambiguous_target` error listing all matching `session_id`, `workspace`, `name`, and `folder` entries rather than guessing.

### Global, Profile and Workspace Methods

| Method | Parameters | Result | Notes |
|---|---|---|---|
| `profile.current` | `{}` | `profile_id`, `name`, `auth_source`, `workspace_count`, `waiting`, `auto_nudge`, `roles` | Reports the default for new tabs and role defaults ([profile-roles.md](profile-roles.md)). |
| `profile.list` | `{}` | `profiles` and `selected` | Managed callers see only their own profile. |
| `profile.roles` | optional `profile`; optional `action` (`"set"` / `"reset"`), `role`, `agent`, `model`, `effort` | `profile_id`, `name`, `roles`, optional `warnings` | Read-only without `action`. `set`/`reset` are user-controlled updates; never touch running tabs. |
| `profile.select` | `profile` (ID or name) | Selected profile | External clients only. Close any open dialog first. |
| `config.auto_nudge` | `enabled` (`"on" \| "off"`, optional; omit to read) | `{ "auto_nudge": bool }` | Reads or updates the Global Auto-Ask default (`On` / `Off`, default `Off`) and syncs effective per-session flags to `rustermd`. |
| `workspace.list` | `{}` (optional `workspace_from_env: true` with `_caller`) | `{ "workspace_sort", "auto_nudge", "workspaces": [ { "index", "name", "folder", "selected", "pinned", "tab_sort", "worktree_layout", "auto_nudge", "tab_count", "failed", "waiting", "running", "done", "kind" } ] }` (plus `"caller_workspace"` when `workspace_from_env: true`) | `kind` is `"repo"`, `"group"`, or `"folder"` via zero-spawn inspection. `workspace_sort` and `tab_sort` are `"manual"`, `"status"`, `"name"`, or `"recent"`. Workspace `auto_nudge` is `"inherit" \| "on" \| "off"`. When `workspace_from_env: true` and `_caller` are sent, `caller_workspace` returns the calling tab's workspace from the same atomic read. |
| `workspace.create` | `worktree_layout` (`grouped` or `alongside`, optional; the default is `alongside` when the main checkout is in a folder named `main`, else `grouped`; see [worktree-layout.md](worktree-layout.md)), `folder` (string, required, `~` expanded), `name` (string, optional; defaults to folder basename, or to the parent folder's name for a folder named `main`, after symlinks are followed, made unique with `-2`, `-3`, … when taken), `select` (bool, default `true`) | Workspace object plus `"session_id"` of its initial tab | Creates a new workspace (with `auto_nudge: "inherit"`) and opens one initial shell tab in `folder`. An explicit `name` that contains `:`, exceeds 64 bytes, or matches another workspace in any profile is rejected before starting a shell ([pane-names.md](pane-names.md#workspace-names)). |
| `workspace.update` | `worktree_layout` (`grouped` or `alongside`, optional), `workspace` (selector, optional), `name` (string, optional; `""` derives a free name from folder, with the same rule as `workspace.create`), `folder` (string, optional, `~` expanded), `auto_nudge` (`"inherit" \| "on" \| "off"`, optional) | Updated workspace object | Updates folder, name, and/or workspace Auto-Ask flag without disturbing existing running tabs. Requires at least one field. Rejects an invalid or taken explicit `name` before changing any field. |
| `workspace.select` | `workspace` (selector, required) | Selected workspace object | Switches the active workspace and focuses its selected tab. |
| `workspace.pin` | `workspace` (selector, optional), `pinned` (bool, optional; omit to toggle) | Updated workspace object | Pins or unpins a workspace, moving it across the pinned/unpinned boundary while preserving selection. Pinned workspaces stay in manual order at the top and cannot be closed until unpinned. |
| `workspace.move` | `workspace` (selector, optional), `delta` (integer) OR `index` (integer >= 0) | Updated workspace object plus `"moved"` and `"workspace_sort"` | Moves a workspace strictly within its own pin zone (`0..pinned_count` or `pinned_count..len`). Moving an unpinned workspace switches `workspace_sort` back to `"manual"`. |
| `workspace.sort` | `order` (`"manual" \| "status" \| "name" \| "recent"`, required) | `{ "order", "workspace_sort", "workspaces": [...] }` | Sorts unpinned workspaces (pinned workspaces keep manual order) while preserving the active workspace. |
| `workspace.discover` | `workspace` (selector, optional) | `{ "workspace", "index", "kind", "root", "worktrees", "repos" }` | Zero-spawn discovery. Enriches `worktrees` / `repos` with `open_session_ids` for matching open tabs, and with `not_started_tab_ids` for saved Claude tabs there that have not started. |

When the shell of `workspace.create` does not start, the answer is an error and there is no workspace.

#### `workspace.discover` Classification (`src/discover.rs`)

- **`"repo"`**: `root/.git` exists (directory or worktree `gitdir:` file). Reads `<common_git_dir>/worktrees/*/gitdir` and `.git/HEAD` directly (zero subprocess spawns) to populate `worktrees`: `[{ "name", "path", "branch", "is_main", "open_session_ids", "not_started_tab_ids" }]`.
- **`"group"`**: `root` has no `.git`, and one or more direct non-hidden subdirectories contain `.git` (skipping macOS TCC-guarded folders directly under `$HOME`). Populates `repos`: `[{ "name", "path", "branch", "open_session_ids", "not_started_tab_ids" }]` sorted case-insensitively.
- **`"folder"`**: neither of the above (`worktrees: []`, `repos: []`).

### Tab Methods

| Method | Parameters | Result | Notes |
|---|---|---|---|
| `tab.list` | `workspace` (selector, optional) | `{ "tabs": [ { "session_id", "tab_id", "profile_id", "auth_source", "workspace", "workspace_index", "index", "name", "folder", "path", "branch", "program", "status", "task_summary", "exit", "active", "pinned" } ] }` | Lists all tabs, or filters to `workspace`. `status` is `"running"`, `"waiting"`, `"failed"`, `"done"`, `"idle"`, or `"not_started"` for a saved Claude tab that did not start yet. |
| `tab.open` | `auth_source` (optional, defaults to the profile preference), `workspace` (selector, optional), `cwd` (string, optional), `worktree` (string, optional), `branch` (string, optional), `base` (string, optional), `cmd` (string, optional), `focus` (bool, default `true`), `reuse_existing` (bool, default `false`) | `{ "session_id", "workspace", "index", "folder", "path", "branch", "reused", "profile_id", "auth_source" }` | If `worktree` is set, uses the workspace layout to create or reuse the worktree (see below). If `cmd` is set, writes `<cmd>\r` to the PTY. When the shell does not start, the answer is an error and there is no tab. With `reuse_existing`, a tab that is used again answers with `reused: true` and also with its `tab_id` and `name`; `session_id` is `null` for a saved Claude tab whose shell is still starting, so use `tab_id` then. |
| `tab.focus` | `session_id` OR `target` (required) | Tab info object | Focuses the tab and switches workspaces if needed. |
| `tab.pin` | `session_id` OR `target` (required), `pinned` (bool, optional; omit to toggle) | Updated tab info object | Pins or unpins a tab, moving it into the pinned/unpinned partition while preserving selection. |
| `tab.move` | `session_id` OR `target` (required), `delta` (integer) OR `index` (integer >= 0) | Updated tab info object plus `"moved"` and `"tab_sort"` | Moves a tab strictly within its own pin zone (`0..pinned_count` or `pinned_count..len`). Moving an unpinned tab switches the workspace's `tab_sort` back to `"manual"`. |
| `tab.sort` | `workspace` (selector, optional), `order` (`"manual" \| "status" \| "name" \| "recent"`, required) | `{ "workspace", "workspace_index", "order", "tab_sort", "tabs": [...] }` | Sorts unpinned tabs in the target workspace (pinned tabs keep manual order) while preserving the selected tab. |
| `tab.close` | `session_id` OR `target` (required), `force` (bool, default `false`) | `{ "closed": true, "session_id", "forced", "parked" }` | Refuses pinned tabs until unpinned. By default (`force: false`) soft-closes the tab, keeping its PTY alive in the undo pool for 60s (`parked: true`) for instant `tab.reopen`; `force: true` terminates the PTY immediately. If it was the last tab in its workspace, opens a fresh shell tab so the workspace stays valid. |
| `tab.reopen` | `{}` | `{ "session_id", "workspace", "workspace_index", "index", "revived_live", "resumed_claude", "claude_resume"?, "shell_error"? }` | Reopens the most recently closed tab across workspaces (LIFO). Revives the live PTY instantaneously if still within the 60s grace window (`revived_live: true`), otherwise opens a fresh tab at the original folder and runs `claude --resume <id>` when a Claude session ID was recorded and nothing else has that conversation. That is asked after the answer: `resumed_claude` is `false` and `claude_resume` is `"checking"` then, and the tab says in a notice when the conversation was not resumed. Without a recorded ID, for a revived tab, and for a tab whose shell did not start, `claude_resume` is missing. When the shell cannot start, for example because the folder is gone, the tab opens as a failed tab, and `shell_error` has the reason; `rusterm tab reopen` prints it and exits with 0. After a time-out or a lost connection the answer is an error and the tab goes back to the closed tabs. Errors when no closed tabs exist. |
| `tab.closed` | `{}` | `{ "closed": [ { "index", "workspace", "folder", "path", "session_name", "claude_session_id", "live", "seconds_ago" } ] }` | Lists recently closed tabs (most recent first, up to 20 entries) with live/cold revival status and age in seconds. The list ends with the window: a tab that was closed before a restart stays closed and cannot be reopened after it. |
| `tab.rename` | `session_id` OR `target`, `session_name` (required), `caller_workspace` (optional) | Tab info object | Names the pane ([pane-names.md](pane-names.md)). Nothing is typed. |
| `tab.status` | `session_id` OR `target` (required), `caller_workspace` (optional) | Tab info object (`profile_id`, `auth_source`, `session_id`, `tab_id`, `workspace`, `index`, `name`, `folder`, `path`, `branch`, `program`, `status`, `session_name`, `task_summary`, `claude_session_id`, `exit`, `active`, `pinned`, `auto_nudge`, `auto_nudge_effective`, `auto_nudge_source`) | Reads live folder, branch, program, OSC 7501 status, and resolved 4-tier Auto-Ask state (`"inherit" \| "on" \| "off"` + effective bool + source `"global" \| "profile" \| "workspace" \| "tab"`). |
| `tab.read` | `session_id` OR `target` (required), `lines` (integer `1..=2000`, default `80`), `caller_workspace` (optional) | `{ "session_id", "lines": [...], "text": "..." }` | Returns trailing lines from scrollback + visible screen (trailing blank lines trimmed). |
| `tab.send` | `session_id` OR `target` (required), `text` (string, required), `enter` / `submit` (bool, default `true`), `paste` (bool, default `false`), `caller_workspace` (optional) | `{ "sent": true, "session_id", "bytes" }` | Writes `text` to the PTY (auto-wrapping long/multiline Claude Code messages in bracketed paste when active) and delivers `\r` as a separate delayed PTY write (50–80 ms) for TUI/long/pasted messages so Ink does not swallow Enter as part of the paste burst. The answer comes when the text is written. With a text and Enter, a tab whose program reports its state is looked at first, and the answer comes when the text was submitted: with `draft` (`restored`, `stashed` or `unknown`) when a draft was put aside, or an error `not sent: <reason>` ([message-and-draft.md](message-and-draft.md)). |
| `tab.wait` | `session_id` or `target`, optional `caller_workspace` | Current tab status | Returns a single snapshot. The CLI accepts `--states` and `--timeout` but does not wait. |
| `tab.auto_nudge` | `session_id` OR `target` (required), `mode` (`"inherit" \| "on" \| "off"`, required), `caller_workspace` (optional) | `{ "session_id", "auto_nudge", "auto_nudge_effective", "auto_nudge_source" }` | Sets the per-tab 3-state Auto-Ask flag and immediately syncs the effective value to `rustermd`. |

### Interactive Terminal Method

| Method | Parameters | Result | Notes |
|---|---|---|---|
| `tty.run` | `argv` (nonempty string array), `cwd` (absolute path), optional `path` (search path) and `caller` (numeric session ID) | One of `{"code": n}`, `{"signal": n}` or `{"cancelled": true}` | One dedicated connection per command. A stale caller fails without launching a program. If omitted, the caller defaults to the selected live tab. The connection closes after the reply. |

### Question Method

| Method | Parameters | Result | Notes |
|---|---|---|---|
| `ask.user` | `questions` (1 to 4; see [ask-user.md](ask-user.md)), optional `to` (same-workspace live console only; see [question-forwarding.md](question-forwarding.md)), and the `_caller` of the tab | First `{"state":"waiting"}`, later `{"result":"answered","answers":[…]}`, `{"result":"asked_back",["name":…,] "message":…,"next":…}`, or `{"result":"not_answered","reason":…[,"next":…]}` (`stopped` replaces `dismissed`), each as a response line of its own with the id of the request; or one error | One dedicated connection per call, which the caller keeps open until the second line. Closing it takes the question away. The call does not count among the 32 concurrent clients. |

### Cross-Session Messaging Methods

| Method | Parameters | Result | Notes |
|---|---|---|---|
| `msg.send` | `to` (selector or `@all`), `message` (string), optional `from_session_id`, `from_label`, `caller_workspace` | `{ "deliveries": [...] }`, one for each tab: `id`, `session_id`, `workspace`, `status` (`delivered`, `failed`, `queued` when the agent is busy/waiting or messages wait ahead, or `starting` for a tab that starts for it, then with `tab_id` and `name` and a `session_id` that can be `null`), `reason` when it failed, `draft` (`restored`, `stashed` or `unknown`) when a draft was put aside; with `@all` also `"not_started"`: how many tabs were skipped because they have not started | Prepends a sender label and submits it when the agent is idle (`Idle`, `Done`) with no queue ahead, or queues it when the agent is `Running` or `Waiting` (CLI `--when-idle` stays valid and means the default). Delivered via [message-and-draft.md](message-and-draft.md) so a user draft is preserved. Limits: 50 queued messages per tab, 64 KiB per message. Messages are recorded in a 500-item history. |
| `msg.history` | `workspace` (optional), `session_id` (optional), `limit` (integer, default `50`) | `{ "messages": [...] }` | Returns recent cross-session message records (`starting`, `queued`, `delivered`, `taken`, `withdrawn` or `failed`), each including `sent_at_ms` (Unix milliseconds when sent; restored messages use `queued_at_ms`). `starting`: waits until Claude is ready in a tab that had not started. `queued`: waits in the tab's queue until the agent finishes its turn or claims it with `msg.next`. After a refused retryable try, `reason` holds the existing delivery reason sentence while `status` stays `queued`; a later check updates `reason` when the obstacle changes, and it clears when the message is delivered or the agent works on something else. A `queued` record with a `reason` is still waiting, not failed. |
| `msg.queue` | caller tab (`_caller`) | `{ "messages": [...] }` | **Read-only.** Lists waiting messages for the caller's own tab in FIFO order without removing them. |
| `msg.next` | caller tab (`_caller`) | `{ "message": { ... } \| null }` | **Not read-only.** Pops and returns the first waiting message for the caller's own tab and marks history status `taken`. Races safely with automatic handover so each message is given to one side only. |
| `msg.withdraw` | `id` (integer), caller tab (`_caller`) | `{ "id": n, "status": "withdrawn" }` | Removes a still-waiting message sent by the caller and marks history status `withdrawn`. Refuses messages sent by another tab or already handed over. |

### Sibling Worktree Creation (`ensure_worktree`)

When `tab.open` receives `worktree`:
1. Resolves the main repository root from `cwd` (or the workspace folder), even if invoked from inside an existing linked worktree.
2. Uses `<repo_parent>/<repo_name>-wt/<worktree>` for `grouped` or `<repo_parent>/<worktree>` for `alongside`. The picker previews the same path.
3. Only reuses a registered linked checkout of the same repository with a matching branch if requested. Refuses symlinks, the main checkout and unrelated existing destinations.
4. Otherwise checks `git -C <base_repo> show-ref --verify --quiet refs/heads/<branch>` (where `<branch>` defaults to `<worktree>`):
   - If the local branch exists, runs `git worktree add -- <wt_path> <branch>`.
   - Otherwise runs `git worktree add -b <branch> -- <wt_path> [base]`.

git has 60 s for all its calls in one command, with its hooks and with the wait for another worktree of the same repository. The caller hears after 15 s that git still works; that is the case "not known". A worktree that git has not finished is refused, see [new-work.md](new-work.md#a-worktree-that-is-not-complete).

### Whether this runs in a tab (`inside`)

`rusterm inside [--json]` (#423) ends with 0 in a tab and names it, and with 1 elsewhere; `--json` gives `{"inside": true, "session_id": n}` or `{"inside": false}`. In a tab means that `RUSTERM_SESSION_ID` is a number and `RUSTERM_SOCKET` is set. The app is not asked. So a program that was started in a tab and lives on elsewhere, for example a `tmux` server, is taken for inside.

In a script: `rusterm inside >/dev/null 2>&1 && …`. Where Rusterm is not installed the command is not found, which also counts as no.

### New work (`wt new`) and existing-directory agent launch (`tab open --agent`)

`rusterm wt new` and the MCP tool `rusterm_new_worktree` are not RPC methods. They run git in their own process and use `workspace.list`, `tab.list`, `tab.open` and `tab.status`. See [new-work.md](new-work.md).

`rusterm tab open --cwd <dir> --agent claude|agy|codex` and `rusterm_open_tab` with `agent` (#494) use the same shared agent launch handoff (`wt exec`), `tab.open`, and `tab.status` without running git or creating a worktree. They require an existing `cwd` and refuse `--cmd`, `--reuse`, `--worktree`, `--branch`, and `--base`. See [agent-launch.md](agent-launch.md).

## 3. `~/.local/bin/rusterm` CLI & Workflows

`scripts/bundle-app.sh` symlinks `~/.local/bin/rusterm` to `~/Applications/Rusterm.app/Contents/MacOS/rusterm`. When invoked with `ask`, `profile`, `ws`/`workspace`, `tab`, `tty`, `msg`, `config`, `mcp`, or `help`/`--help`/`-h`, the binary runs in zero-dependency CLI/MCP mode (`src/cli.rs`) without launching a GUI window. For `tty`, everything following `--` belongs to the child program, including any `--json` option.

```text
rusterm help agent
rusterm tty -- <program> [args...]
rusterm profile list | current | select <name-or-id> [--json]
rusterm profile roles [--profile <name-or-id>] [--json]
rusterm profile roles set <console|worker|reviewer|planner> --agent <claude|agy|codex> [--model <model>] [--effort <level>] [--profile <name-or-id>] [--json]
rusterm profile roles reset <console|worker|reviewer|planner> [--profile <name-or-id>] [--json]
rusterm config auto-nudge [on|off] [--json]

rusterm ws list [--json]
rusterm ws create <folder> [--name <name>] [--worktree-layout grouped|alongside] [--bg] [--json]
rusterm ws update [workspace] [--name <name>] [--worktree-layout grouped|alongside] [--folder <dir>] [--auto-nudge inherit|on|off] [--json]
rusterm ws select <workspace> [--json]
rusterm ws pin <workspace> [--unpin | --toggle] [--json]
rusterm ws unpin <workspace> [--json]
rusterm ws move <workspace> (--up | --down | --to <index>) [--json]
rusterm ws sort <manual|status|name|recent> [--json]
rusterm ws discover [workspace] [--json]

rusterm tab list [--ws <ws>] [--json]
rusterm tab open [--ws <ws>] [--auth-source native|oauth|api_key] [--cwd <dir>]
                [--role console|worker|reviewer|planner]
                [--agent claude|agy|codex] [--model <model>] [--effort <level>]
                [--prompt <text> | --prompt-file <file>]
                [--worktree <name>] [--branch <br>] [--base <ref>] [--cmd <cmd>]
                [--session-name <name>] [--reuse] [--bg] [--json]
rusterm tab focus <id> [--json]
rusterm tab pin <id> [--unpin | --toggle] [--json]
rusterm tab unpin <id> [--json]
rusterm tab move <id> (--left | --right | --to <index>) [--json]
rusterm tab sort [--ws <ws>] <manual|status|name|recent> [--json]
rusterm tab close <id> [--force] [--json]
rusterm tab reopen [--json]
rusterm tab closed [--json]
rusterm tab status <id> [--json]
rusterm tab read <id> [--lines <n>] [--json]
rusterm tab send <id> <text> [--no-enter] [--paste] [--json]
rusterm tab wait <target> [--json]
rusterm tab auto-nudge <target> <inherit|on|off> [--json]

rusterm msg send <to> <message> [--when-idle] [--json]
rusterm msg history [--ws <workspace>] [--session <id>] [--limit 50] [--json]
rusterm msg queue [--json]
rusterm msg next [--json]
rusterm msg withdraw <id> [--json]
rusterm daemon <run|status|stop>
rusterm mcp
```

### A question for the user

`rusterm ask [--timeout SECONDS] [--to <tab>]` reads the questions as JSON from stdin, shows them below the terminal of the tab that runs it (or the workspace's live console tab when configured; see [question-forwarding.md](question-forwarding.md)), and writes the answer as JSON to stdout. The MCP tool `rusterm_ask_user` does the same with an optional `to` field. Both are for choices only, never for a permission. See [ask-user.md](ask-user.md).

### Interactive terminal

`rusterm tty -- PROGRAM [ARGS...]` calls `tty.run` over the control socket. It passes an argument vector, the caller's working directory and search path, and the originating Rusterm session ID when available. An explicit ID selects the caller even if focus moved. The program runs directly in a fresh foreground PTY owned by the GUI. A pipeline requires an explicit shell. The `>_` action uses `/bin/sh -c` for the suggested command. Shell aliases, functions and other caller-specific environment variables are not transferred. No screen scraping, history file, pasted return message or second execution is needed.

The CLI waits on the connection. The GUI stays responsive and ordinary control requests keep their normal timeout. Only a fixed summary and the termination status return to the caller. A normal exit propagates the command's code, a signal returns 128 plus the signal number, and closing the temporary tab cancels with 130. Launch and connection errors return 125. An interrupted connection is never retried automatically.

Rusterm never submits an additional chat message. Claude Code itself controls what happens after a `!` command. With Claude Code 2.1.351 in an isolated `--bare` session, a local test endpoint received the command and its status in the next model request for success, failure and cancellation. Neither the TTY prompt, the typed test value nor the command output appeared in that request. Other clients and versions may handle shell results differently. Keep credentials out of the command itself.

Temporary tabs do not enter saved layouts, session restore or the undo stack. They always have Auto-Ask disabled. `tab.status` is the only control method that may name one: every other method, including `tab.close`, `tab.focus`, `tab.move` and `tab.wait`, is refused. To cancel, close the tab in the window or end the `rusterm tty` process. The user should enter credentials in the PTY only. When the temporary tab closes, Rusterm restores the caller only if the temporary tab is still selected.

### Workflow 1: GitLab Group / Multi-Repo `1+N` Orchestration

Run an orchestrator agent in the group root workspace, discover all child repos, spin up background worker tabs in target repos, and monitor/interact with them:

```bash
# 1. Discover child repos and already-open session IDs in the current workspace
rusterm ws discover --json
# -> { "kind": "group", "root": "/Users/you/repos/platform",
#      "repos": [ { "name": "api-gw", "path": ".../api-gw", "branch": "main", "open_session_ids": [] }, ... ] }

# 2. After checking existing tabs, launch workers in new background tabs.
# --reuse with --cmd can submit a command to an existing live program.
# --reuse starts a saved Claude tab that has not started, and resumes its conversation. The answer has its
# "tab_id" and "name", and "session_id": null until its shell is there. With --cmd it fails and starts nothing.
rusterm tab open --cwd ~/repos/platform/api-gw --cmd "claude" --bg --json
# -> { "session_id": 12, "workspace": "platform", "index": 1, "folder": "~/repos/platform/api-gw", "reused": false }

rusterm tab open --cwd ~/repos/platform/worker --cmd "claude" --bg --json
# -> { "session_id": 13, "workspace": "platform", "index": 2, "folder": "~/repos/platform/worker", "reused": false }

# 3. Poll status, read recent terminal output, and send follow-up instructions
rusterm tab status 12 --json
rusterm tab read 12 --lines 60 --json
# Only when the intended agent is ready and the user requested delegation
rusterm msg send 12 "Run cargo test and summarize failures" --json
```

### Workflow 2: Single Repo + Milestone Sibling Worktrees

Keep the main checkout clean while spawning isolated sibling worktree tabs under `../<repo>-wt/<name>`:

```bash
# 1. Create or reuse ../rusterm-wt/m1-auth on branch feat/m1-auth from main, and start claude in background
rusterm tab open --worktree m1-auth --branch feat/m1-auth --base main --cmd "claude" --bg --json
# -> { "session_id": 21, "workspace": "rusterm", "folder": "m1-auth",
#      "path": "/Users/you/faberline/rusterm-wt/m1-auth", "branch": "feat/m1-auth", "reused": false }

# 2. Inspect worktrees and open sessions in the workspace
rusterm ws discover --json

# 3. Check progress or bring tab #21 to the foreground when ready
rusterm tab read 21 --lines 40
rusterm tab focus 21
```

## 4. Zero-Dependency MCP Stdio Server (`rusterm mcp`)

`rusterm mcp` (`src/mcp.rs`) runs a newline-delimited JSON-RPC 2.0 Model Context Protocol server on `stdin`/`stdout` (supporting protocol versions `2024-11-05`, `2025-03-26`, `2025-06-18`) and forwards tool calls directly over `RUSTERM_SOCKET`.

Register it in Claude Code:

```bash
claude mcp add rusterm -- ~/.local/bin/rusterm mcp
```

### Exposed MCP Tools

See `tool_definitions()` in `src/mcp.rs` and `tools()` in `src/hive/cli.rs` for the authoritative tool list. The [Hive tools](hive.md) are hidden unless Rusterm runs with `RUSTERM_HIVE=1`. They connect directly to the local `rustermd` socket, including while the GUI is detached. The other tools use the GUI control socket (`rusterm_new_worktree` runs git locally and calls several RPC methods). `rusterm_ask_user` is not offered when the integration is turned off (`RUSTERM_AGENT_CONTEXT=0`).

| MCP Tool | Backing RPC Method |
|---|---|
| `rusterm_list_profiles` | `profile.list` |
| `rusterm_new_worktree` | CLI `wt new` (`workspace.list`, `tab.list`, `tab.open`, `tab.status`) |
| `rusterm_current_profile` | `profile.current` |
| `rusterm_select_profile` | `profile.select` |
| `rusterm_config_auto_nudge` | `config.auto_nudge` |
| `rusterm_list_workspaces` | `workspace.list` |
| `rusterm_create_workspace` | `workspace.create` |
| `rusterm_update_workspace` | `workspace.update` |
| `rusterm_select_workspace` | `workspace.select` |
| `rusterm_pin_workspace` | `workspace.pin` |
| `rusterm_sort_workspaces` | `workspace.sort` |
| `rusterm_discover_workspace` | `workspace.discover` |
| `rusterm_list_tabs` | `tab.list` |
| `rusterm_open_tab` | `tab.open` |
| `rusterm_focus_tab` | `tab.focus` |
| `rusterm_pin_tab` | `tab.pin` |
| `rusterm_rename_tab` | `tab.rename` |
| `rusterm_move_tab` | `tab.move` |
| `rusterm_sort_tabs` | `tab.sort` |
| `rusterm_close_tab` | `tab.close` |
| `rusterm_reopen_tab` | `tab.reopen` |
| `rusterm_list_closed_tabs` | `tab.closed` |
| `rusterm_tab_status` | `tab.status` |
| `rusterm_read_screen` | `tab.read` |
| `rusterm_send_input` | `tab.send` |
| `rusterm_wait_session` | `tab.wait` |
| `rusterm_set_tab_auto_nudge` | `tab.auto_nudge` |
| `rusterm_send_message` | `msg.send` |
| `rusterm_message_history` | `msg.history` |
| `rusterm_ask_user` | `ask.user` |
| `rusterm_pipeline_profiles` | `pipeline` / `profiles` |
| `rusterm_pipeline_submit` | `pipeline` / `submit` |
| `rusterm_pipeline_list` | `pipeline` / `list` |
| `rusterm_pipeline_status` | `pipeline` / `status` |
| `rusterm_pipeline_pause` | `pipeline` / `pause` |
| `rusterm_pipeline_resume` | `pipeline` / `resume` |
| `rusterm_pipeline_cancel` | `pipeline` / `cancel` |
