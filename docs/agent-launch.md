# Unified interactive agent launch

Status: **`#440` complete (`d86c14da`); `#441`/`#444`/`#422` Rusterm side complete (`9ceb70cb`); `#494` in progress** (approved 2026-12-29).
Epics and issues: [#439](https://github.com/chrischeng-c4/rusterm/issues/439) (Codex tabs), [#440](https://github.com/chrischeng-c4/rusterm/issues/440) (`wt new --agent codex`), [#422](https://github.com/chrischeng-c4/rusterm/issues/422) (start hook), [#441](https://github.com/chrischeng-c4/rusterm/issues/441) (typed `codex --no-daemon`), [#444](https://github.com/chrischeng-c4/rusterm/issues/444) (Codex start hook), [#494](https://github.com/chrischeng-c4/rusterm/issues/494) (`tab open --cwd --agent`), and external dependency [rush#366](https://github.com/chrischeng-c4/rush/issues/366).

Typed-command injection in an interactive shell still requires Rush to implement [rush#366](https://github.com/chrischeng-c4/rush/issues/366). Items marked **planned** or **not yet implemented** (`#443`, Inspector Start panel `#75`) remain out of scope here.

## Goal

Give all three interactive coding agents — `claude`, `agy`, and `codex` — one set of launch rules in Rusterm while keeping Rusterm agent-agnostic:

1. **Phase 1 (`#440`)**: introduce a shared launch specification for interactive agents in `wt new` / `rusterm_new_worktree` / `wt exec`, add `--agent codex` (`--no-daemon`, `--model`, first prompt delivered exactly once, waiting and failure reporting), and preserve existing `claude` and `agy` behavior (`agy --no-server`, start brief via hook, pane naming).
2. **Permission boundary**: Rusterm never answers user permission, folder-trust, hook-trust, or sign-in prompts, never writes trust hashes or approval settings into an agent's config, and never passes bypass flags (`--dangerously-bypass-hook-trust`, `--dangerously-bypass-approvals-and-sandbox`, `--dangerously-skip-permissions`).
3. **Clear boundaries**: state what is shared across `wt new`, existing-directory launch, typed shell commands, and resume, and where each surface depends on follow-up issues (`#441`, `#444`, `#443`, `rush#366`).

## Current state vs. Phase 1 target

| Surface / capability | `#440` (`d86c14da`) | `#441`/`#444`/`#422` (Rusterm side) | External / later dependencies |
|---|---|---|---|
| `wt new` / `rusterm_new_worktree` agents | `claude`, `agy`, `codex` | Same; `wt exec` injects start hook for `agy` and `codex` once without duplicating isolation flags | — |
| `agy --no-server` + start hook | In `wt new` and `agy_resume`; `RUSTERM_AGENT_ARGS.agy` had `--add-dir` only | `RUSTERM_AGENT_ARGS.agy` emits `args: ["--no-server", "--add-dir", ...]`, `once_flags: ["--no-server"]`, keeping `--no-server` in `flags` | `rush#366` for typed `agy` and `agy --no-server --conversation` |
| `codex --no-daemon` + start hook | `--no-daemon` in `wt new --agent codex`; no `codex` entry in `RUSTERM_AGENT_ARGS` | `RUSTERM_AGENT_ARGS.codex` emits `args: ["--no-daemon"]`, `once_flags: ["--no-daemon"]`, `more: { args: ["-c", "hooks.SessionStart=..."], unless: ["hooks"] }`, `commands: { resume, fork }`; `wt exec` injects `more.args` once when integration is on | `rush#366` for typed `codex`, `codex resume`, `codex fork` |
| Integration switch Off (`RUSTERM_AGENT_CONTEXT=0`) | `wt new` keeps `--no-server`/`--no-daemon` without hook | Preserved: typed commands get no `RUSTERM_AGENT_ARGS`; `wt exec` keeps `--no-server`/`--no-daemon` without hook | — |
| Start brief ([agent-context.md](agent-context.md)) | Static brief | Updated to direct authorized new work to `rusterm wt new --agent claude\|agy\|codex` / `rusterm_new_worktree` / `/rusterm:new-wt`, following `worktree_layout` without agent-private worktrees or `--print` | — |
| Existing-directory launch (`#494`) | `tab open --cmd` raw shell text; Inspector Claude-only | `rusterm tab open --cwd <dir> --agent claude\|agy\|codex` & MCP `rusterm_open_tab` share `wt new`'s validation, `wt exec` handoff, start-hook injection, and wait/failure reporting without calling `git` | Inspector Start panel (`#75`) remains separate |
| Conversation resume | `claude`, `agy` (`#412`) | `agy --no-server --conversation <id>` preserved with `once_flags` | `#443` (`codex resume <id> --no-daemon`) |

## Shared launch rules across the three interactive agents

Every interactive agent launched through `wt new` / `rusterm_new_worktree` follows the same pipeline:

1. **Validate before side effects**: check agent name, worktree name, branch ref format, base ref, model, effort, pane/session name, and prompt (`--prompt` / `--prompt-file`, <= 256 KiB, non-empty, no NUL) before calling the app or running `git worktree add`.
2. **Pane naming**: `<workspace>:<name>` (or `--session-name`), deduplicated against open tabs, passed to `tab.open` as `session_name` for every agent ([pane-names.md](pane-names.md)). Only `claude` also receives `--name=<session_name>` on its command line.
3. **Private launch handoff (`0700` dir under `$TMPDIR`)**: write `agent` (`0600`) **before** `launch.json` (`0600`), then send only the short fixed command `'<rusterm>' wt exec '<dir>'` to `tab.open`. The prompt is never typed into the PTY, never interpreted by a shell, and never duplicated. On cleanup (`Drop`), remove `launch.json` **before** removing the rest of the directory. In `wt exec`, read `agent` **before** reading and removing `launch.json`. This preserves backwards compatibility with an older `rusterm mcp` (pre-`#413`, which wrote only `launch.json` and no `agent` file -> `claude`) while guaranteeing that a timeout cleanup removing `agent` cannot cause `wt exec` to fall back to `claude` and launch `claude` with another agent's arguments.
4. **Program lookup in `wt exec`**:
   - `claude`: `$RUSTERM_CLAUDE` when `RUSTERM_AUTH_SOURCE != "native"`, otherwise `claude` from tab `PATH`.
   - `agy` and `codex`: always looked up in tab `PATH` (never `$RUSTERM_CLAUDE`).
   - Missing executable writes `error <agent> is not installed: ...` to `status` and exits `127`. `exec` failure writes `error cannot start ...` and exits `126`.
5. **Agent-specific arguments and start brief**:

| Rule | `claude` (existing) | `agy` (existing) | `codex` (Phase 1, `#440`) |
|---|---|---|---|
| Isolation flag | None | `--no-server` | `--no-daemon` |
| Session name argv | `--name=<session_name>` | None (pane-only) | None (pane-only) |
| Model argv | `--model=<model>` | `--model=<model>` | `--model=<model>` |
| Effort argv | `--effort=<level>` (`low..max`) | `--effort=<level>` (`low..max`, no `none`) | Refused before side effects (`codex` has no `--effort` flag) |
| First prompt argv | `-- <prompt>` (refuses single lowercase ASCII word) | `--prompt-interactive=<prompt>` (single word allowed) | `-- <prompt>` (`--` separates options so leading `-` and subcommand names such as `resume` or `fork` stay one prompt argument) |
| Start brief (`RUSTERM_AGENT_CONTEXT != 0`) | `wt exec` injects `--append-system-prompt <AGENT_BRIEF>` + optional `--settings $RUSTERM_CLAUDE_SETTINGS` before `--`, and removes `RUSTERM_START_HOOK` so the hook does not emit a second copy | `wt exec` prepends `start_hook::launch_args_for(&RUSTERM_AGENT_ARGS, "agy", &args)` (`--add-dir <data>/agent-start/agy`, omitting duplicate `--no-server` via `once_flags`); `start agy` prints `agy.json` once | `wt exec` prepends `start_hook::launch_args_for(&RUSTERM_AGENT_ARGS, "codex", &args)` (`-c hooks.SessionStart=[...]`, omitting duplicate `--no-daemon` via `once_flags`, never treating task text after `--` as a flag); `start codex` prints `codex.json` once |
| Opt-out (`RUSTERM_AGENT_CONTEXT=0`) | No `--append-system-prompt`, no `--settings` | No `--add-dir` prepended | No hook args prepended (still keeps `--no-daemon`) |
| Permissions / trust | Never answered | Never answered | Never answered; never passes bypass flags or writes `trusted_hash` |

6. **Readiness, waiting, and failure reporting (`wait_for_agent`)**:
   - **Startup errors**: `wt exec` writing `error ...`, process exiting before settle (`!alive(pid)`), or no `pid` within `launch_limit` (60 s) returns an error naming what was left in place (`worktree`, `branch`, `tab`). Nothing is deleted.
   - **Unknown outcome**: if `tab.open` loses its connection or times out, CLI exits `3` (`outcome: "unknown"`) and names what may exist (`and maybe a tab, with or without <agent>`).
   - **`claude` (preserved)**: returns `Ok(waits = false)` once `tab.status` reports `program == "claude"` or after `settle` (5 s) while alive.
   - **`agy` (preserved)**: because signed-in `agy` briefly reports `waiting` (`kind=auth`) at startup, returns `Ok(false)` immediately on `running` or `done`, returns `Err` immediately on `failed` (noting it may still run in the tab and leaving worktree/branch/tab in place), and otherwise waits up to `3 * settle` (15 s) before returning `Ok(waits = (status == "waiting"))` (`waits_for_user: true` in `--json`).
   - **`codex` (Phase 1, `#440`)**: `codex` reports OSC 7501 (`program == "codex"`) with `idle`, `running`, `done`, `waiting` (`blocked`, e.g. folder trust or hook review), and `failed` (`error`). Because a new worktree is commonly untrusted and `codex` takes ~2 s before its first report:
     - `running` or `done` -> returns `Ok(false)` immediately.
     - `failed` -> returns `Err("<agent> reported a failure. It may still run in the tab; read the tab before you start the work again.")` immediately, leaving worktree, branch, and tab in place.
     - `waiting` -> sets `waits = true` and waits up to `3 * settle` (or returns `Ok(true)` once settled / at `launch_limit`), setting `waits_for_user: true` in `--json` and printing the "waits for you" notice in text output. Rusterm never sends Enter or answers the prompt.
     - `idle` (no prompt, or before first turn) -> waits for `settle` (or `3 * settle` once `program == "codex"` is seen, so an untrusted folder's `waiting` report arriving ~2 s after start is not missed) before returning `Ok(false)`.

## Shared boundaries across launch surfaces

### 1. New worktree (`rusterm wt new`, MCP `rusterm_new_worktree`, `wt exec`)

- **Owned by Phase 1 (`#440`)**.
- Always creates a new worktree and new branch, never reuses.
- Uses the private `launch.json` + `wt exec` handoff so arbitrary prompts and agent flags never pass through shell parsing.
- Single source of truth for per-agent argv construction, `wt exec` injection, and `wait_for_agent` semantics.

### 2. Existing-directory launch (`rusterm tab open --cwd <dir> --agent`, MCP `rusterm_open_tab`, `#494`)

- **Owned by `#494`**. Opens a fresh tab in a directory that already exists — including a linked Git worktree or a plain folder outside Git — using the exact same `Agent` specification, pure validation, private `launch.json` + `wt exec` handoff, start-hook injection, and `wait_for_agent` reporting as `wt new`.
- **No Git operations**: never invokes `git`, never creates a folder, branch, or worktree, and never switches branches.
- **Strict validation before opening**:
  - `--cwd <dir>` is required (never falls back to `$HOME` or the workspace folder when missing or empty).
  - Absolute paths (`/...`) and tilde paths (`~`, `~/...`) are validated locally via `expand_dir_path` before any RPC (`~//tmp` stays under `$HOME`, never `/tmp`; raw or symlink-resolved paths with leading/trailing whitespace are rejected so `tab.open` cannot trim into a sibling directory).
  - Relative paths (neither `/...` nor `~`/`~/...`) are passed directly to `tab.open` in a single RPC (no prior `workspace.list` call), so the window selects the target workspace once (preserving integer index vs. string name and avoiding focus/sort races) and resolves the relative path against `workspace.folder` (falling back to `$HOME` when the workspace has no folder). `OpenedAgentTab.cwd` uses the canonical `path` returned by `tab.open`. Leading/trailing whitespace on the raw relative `cwd` is still rejected before any RPC.
  - Refuses conflicting options: `--cmd`, `--reuse` (`reuse_existing: true`), `--worktree`, `--branch`, and `--base`.
  - Refuses `--model`, `--effort`, `--prompt`, or `--prompt-file` when `--agent` is omitted; refuses `--effort` for `codex`, unknown agents, invalid models/efforts/names/prompts, and both `--prompt` and `--prompt-file`.
  - Never sends input to any existing tab and never retries automatically.
- **Backwards compatibility**:
  - Ordinary `tab open` / `rusterm_open_tab` without `--agent` (including raw `--cmd`, `--reuse`, `--worktree`) is unchanged.
  - Preserves existing `tab.open` parameters (`workspace`, `auth_source`, `focus` / `--bg`, `session_name`) and JSON response fields, adding `"agent"` and optional `"waits_for_user": true`.
  - Without `--session-name`, `claude` starts without `--name=...`; with `--session-name`, the pane gets the name for all three agents and `claude` also gets `--name=<name>`.
- The Inspector's Start panel (`src/start_claude.rs`, `#75`) remains separate.

### 3. Typed commands in a shell tab (`claude`, `agy`, `codex`)

- **Rusterm side (`#441`, `#444`, `#422`) is implemented on this branch; end-to-end typed shell injection still depends on [rush#366](https://github.com/chrischeng-c4/rush/issues/366).**
- Rusterm does not wrap or intercept commands typed into an interactive shell directly. Instead, Rusterm passes data in environment variables (`RUSTERM_START_HOOK`, `RUSTERM_AGENT_ARGS`) and **Rush** adds the arguments when the user types a matching interactive command ([start-hook.md](start-hook.md#what-rusterm-tells-rush)).
- **Current state on this branch**:
  - `claude`: gets the start brief once via the plugin's `SessionStart` hook (`CLAUDE_CODE_PLUGIN_DIRS` + `RUSTERM_START_HOOK`), or via Rush v0.9.x's built-in `RUSTERM_AGENT_BRIEF` fallback on older tabs/daemons. Known limit until `rush#366`: a nested interactive Rush inside a tab can add the brief twice because it does not yet check `RUSTERM_START_HOOK`.
  - `agy`: Rusterm writes `<data>/agent-start/agy/.agents/hooks.json` and emits `"agy"` in `RUSTERM_AGENT_ARGS` with `args: ["--no-server", "--add-dir", ...]` and `once_flags: ["--no-server"]` (keeping `--no-server` in `flags`). **Until Rush implements `rush#366`**, a typed `agy` does not receive `--no-server` or `--add-dir`.
  - `codex`: Rusterm emits `"codex"` in `RUSTERM_AGENT_ARGS` with `args: ["--no-daemon"]`, `once_flags: ["--no-daemon"]`, `more: { args: ["-c", "hooks.SessionStart=[...]"], unless: ["hooks"] }`, and `commands: { resume, fork }`. **Until Rush implements `rush#366`**, a typed `codex` runs without `--no-daemon` (so it can attach to the shared daemon and inherit another tab's `RUSTERM_SESSION_ID`) and without the start brief.
- **Boundary with non-Rush shells and full paths**: a command started by full path (`/opt/homebrew/bin/codex`, `/usr/local/bin/agy`) or in a non-Rush shell (`zsh` fallback) bypasses Rush and does not get `RUSTERM_AGENT_ARGS`. `claude` still gets its start hook via `CLAUDE_CODE_PLUGIN_DIRS`.

### 4. Conversation resume

- **Not changed in Phase 1.**
- **Shared boundary**: resume shares each agent's isolation flag and start-hook rules, while conversation-ID tracking, lock checking, and UI notices remain per-agent:
  - `claude`: `claude --resume <id> [--effort <level>]` (existing).
  - `agy` (`#412`, existing): `agy --no-server --conversation <id>` (`src/agy_resume.rs`). Keeps `--no-server`; gets the start hook once `rush#366` reads `RUSTERM_AGENT_ARGS` (note: `--no-server` is currently in `AGY_FLAGS`, so `agy --no-server --conversation <id>` matches `RUSTERM_AGENT_ARGS.agy`).
  - `codex` (`#443`, **not yet implemented**): planned `codex resume <id> --no-daemon` (or `codex resume --no-daemon <id>`), reusing `--no-daemon` and (after `#444` + `rush#366`) `RUSTERM_AGENT_ARGS.codex.commands.resume`.

## Decisions for Phase 1 (`#440`, confirmed 2026-12-28)

1. **`--effort` with `--agent codex`**: refused before any RPC, git, or worktree side effect with a clear error.
2. **`codex` argv**: always `--no-daemon`, optional `--model=<model>`, and optional `-- <prompt>` (separator `--` covers leading `-` and subcommand names like `resume` or `fork`, delivered once). No `--name`, no Claude `--append-system-prompt` or `--settings`.
3. **Launch handoff ordering**: `Launch::new` writes `agent` before `launch.json`; `Launch::drop` removes `launch.json` before `remove_dir_all`; `wt exec` reads `agent` before reading and removing `launch.json`. Preserves pre-`#413` MCP compatibility (no `agent` file -> `claude`) while preventing timeout cleanup from mis-starting `claude`.
4. **Waiting and failure reporting**: `codex` follows the OSC 7501 wait rules above (immediate return on `running`/`done`, immediate error on `failed` leaving worktree/branch/tab in place, extended `3 * settle` wait on `waiting`/`idle` and `waits_for_user: true` when still waiting, never answering trust or permission prompts).
5. **Scope**: Phase 1 delivers `#440` and shared launch rules only. `#441` (typed `codex --no-daemon`), `#444` (Codex start hook in `RUSTERM_AGENT_ARGS` and `wt exec`), and typed `agy --no-server` remain follow-up work after `#440` review.

## Decisions for `#441` / `#444` / `#422` (confirmed 2026-12-28)

1. **`once_flags` contract with Rush (`rush#366`)**: each program entry in `RUSTERM_AGENT_ARGS` may include an optional `once_flags` string array listing only flags present in **both** `flags` and `args` (`["--no-server"]` for `agy`, `["--no-daemon"]` for `codex`). When a command line (before `--`) already contains that flag, only that duplicate flag is omitted from the injected `args`, while the rest of `args` and `more` are still added. This lets both `agy --no-server --conversation <id>` and user-typed `agy --no-server` / `codex --no-daemon` receive their start hooks without duplicating the isolation flag.
2. **Escaping for Codex `-c hooks.SessionStart`**: `start_hook::agent_args` builds `sh '<shell-quoted script>' codex` and encodes the command string as a strict TOML 1.0 basic string (escaping `"`, `\`, controls `U+0000..=U+001F`, and `U+007F` DEL as `\u007F`) inside `hooks.SessionStart=[{hooks=[{type="command",command=<toml-string>}]}]`, with `more.unless = ["hooks"]`. Spaces, single/double quotes, backslashes, `U+007F`, and shell metacharacters in the data folder path are preserved through both `toml_edit` parsing and `/bin/sh -c`.
3. **`wt exec` deduplication and task safety**: `wt exec` uses the same `once_flags` rule when prepending `RUSTERM_AGENT_ARGS` (including `more.args` for `codex`), scanning existing arguments only before `--` so a prompt word like `--no-daemon` is never mistaken for an option. When integration is off (`RUSTERM_AGENT_CONTEXT=0` or `RUSTERM_AGENT_ARGS` absent), `wt exec` keeps `--no-server` / `--no-daemon` and adds no hook.
4. **Offline skill access (`rusterm help wt`) and start brief (`docs/agent-context.md`)**: Codex and `agy` do not auto-discover Claude Code's plugin skills (Rusterm does not claim native skill auto-discovery for them). Instead, `rusterm help wt` prints the embedded `plugin/skills/new-wt/SKILL.md` instructions offline without opening a window or reading agent settings. `docs/agent-context.md` directs all agents to `rusterm help wt` (noting `/rusterm:new-wt` for Claude Code), requires user authorization, preserves the requested `--agent` (explicit `--agent`, no `--effort` for `codex`), follows `worktree_layout`, and forbids agent-private worktrees or `--print`.

## Joint verification plan with Rush (`rush#366`)

Do **not** run Rush from this branch until `rush#366` lands. Once Rush implements `RUSTERM_AGENT_ARGS` (including `once_flags`), `more.unless`, `commands`, and `RUSTERM_START_HOOK`, verify the Rusterm + Rush contract headless with stand-in `agy`, `codex`, and `claude` scripts on a temporary `PATH` (no real agents, no windows, temporary `HOME`):

1. **Generate `RUSTERM_AGENT_ARGS` from Rusterm**: use `start_hook::agent_args(&temp_data)` (including a path with spaces/quotes) and export `RUSTERM_SESSION_ID=7`, `RUSTERM_SOCKET=/tmp/test.sock`, `RUSTERM_AGENT_ARGS=<json>`, `RUSTERM_START_HOOK=7`, `RUSTERM_AGENT_BRIEF=""`.
2. **Verify typed `agy` through interactive Rush**:
   - `agy` -> receives `--no-server --add-dir <data>/agent-start/agy`.
   - `agy --no-server --conversation <uuid>` -> receives `--add-dir <data>/agent-start/agy` and exactly one `--no-server`.
   - `agy --server` / `agy -p "hi"` -> receives no injected arguments.
3. **Verify typed `codex` through interactive Rush**:
   - `codex` -> receives `--no-daemon` and `-c hooks.SessionStart=[...]`.
   - `codex --no-daemon` -> receives `-c hooks.SessionStart=[...]` and exactly one `--no-daemon`.
   - `codex resume <id>` and `codex fork <id>` -> injected args appear immediately after `resume` / `fork`, before `<id>`.
   - `codex -c hooks.PreToolUse=[]` -> receives `--no-daemon` only (`more.unless=["hooks"]` suppresses `-c hooks.SessionStart`).
   - `codex "a task"` -> receives `--no-daemon` and `-c hooks.SessionStart=[...]` before `"a task"`.
   - `codex -- --no-daemon` -> untouched (contains `--`), or task after `--` is never treated as a flag.
4. **Verify integration Off**: unset `RUSTERM_AGENT_ARGS` and set `RUSTERM_AGENT_CONTEXT=0` -> typed `agy` and `codex` receive zero injected arguments; `wt new --agent agy|codex` still passes `--no-server` / `--no-daemon` without hook arguments.
5. **Verify nested interactive Rush (`RUSTERM_START_HOOK`)**: start a second interactive Rush inside the tab with `RUSTERM_START_HOOK == RUSTERM_SESSION_ID` -> `claude` gets zero Rush `--append-system-prompt` copies (only the plugin hook once).

## Acceptance test plan (TDD)

All Phase 1 tests run headless with fake sockets, fake git repos, and stand-in agent scripts in `tests/new_work.rs` (using `tests/support/home.rs` and `alone()`, never touching the real `$HOME`, never opening a window, never starting real `claude`/`agy`/`codex`).

### A. CLI, MCP schema, help text, and skill (`#440`)

| ID | Case | Expected result |
|---|---|---|
| A1 | `rusterm wt new fix --agent codex --model o3 --prompt "fix bug" --bg --json` | Parses into `Command::NewWork` with `agent = Some("codex")`, `model = Some("o3")`, `prompt = Some("fix bug")`, `background = true`, `json = true`. |
| A2 | `rusterm help wt`, `rusterm wt --help`, `rusterm wt new --help` | Usage line lists `[--agent claude|agy|codex]`. |
| A3 | `rusterm_new_worktree` MCP `tool_definitions()` | `agent.enum` is `["claude", "agy", "codex"]`; description mentions Codex CLI alongside Claude Code and Antigravity CLI. |
| A4 | `new_work::request_from_tool` with `{"name": "fix", "agent": "codex", "model": "gpt-5", "prompt": "do it"}` | Returns `Ok(Request)` with matching fields. |
| A5 | Unknown agent (`--agent other`) | Refused before calling the app or creating worktree/branch/tab; error lists `claude, agy, codex`. |

### B. `wt new --agent codex` launch & prompt-once guarantees (`#440`)

| ID | Case | Expected result |
|---|---|---|
| B1 | `wt new fix --agent codex` (no model, no prompt) | Creates new worktree & branch from `origin/main` (`--no-track`), opens tab with `session_name: "ws:fix"`, runs `codex` with `["--no-daemon"]` only, removes `launch.json` and temp dir, returns `Started { agent: "codex", session_name: "ws:fix", waits: false, ... }`. |
| B2 | `wt new fix --agent codex --model gpt-5 --prompt "<multiline + shell metachars + leading ->"` and `--prompt resume` | `codex` receives `["--no-daemon", "--model=gpt-5", "--", "<exact prompt>"]` once as a single argv entry (no shell expansion, no split, no second copy in PTY `cmd` line; leading `-` and subcommand words like `resume` are separated by `--`). |
| B3 | `wt new fix --agent codex --prompt-file <large.md>` (>180 KiB, <=256 KiB) | Full prompt arrives byte-for-byte once; `tab.open` `cmd` remains the short `wt exec` line. |
| B4 | `wt new fix --agent codex --session-name custom` (and duplicate name) | Pane gets `custom` (or `custom-2` on collision); `codex` argv does **not** include `--name`. Older window without `session_name` support clears `Started.session_name` as with `agy`. |
| B5 | `wt new fix --agent codex --effort medium` | Fails before any RPC or git call with a clear error (if refused per Open question 1); worktree, branch, and tab are not created. |
| B6 | Invalid prompt/model (`""`, `" \n"`, NUL byte, >256 KiB, both `--prompt` and `--prompt-file`, `--model=-x`) | Refused before any RPC or git call; nothing created. |
| B7 | `wt exec` environment isolation for `codex` | Even when `RUSTERM_AUTH_SOURCE=oauth`, `RUSTERM_CLAUDE=/fake/claude`, `RUSTERM_CLAUDE_SETTINGS={...}`, `RUSTERM_START_HOOK=7`, `RUSTERM_AGENT_ARGS={"agy":...}` are set in the tab: `wt exec` starts `codex` from `PATH` (never `$RUSTERM_CLAUDE`), passes no `--append-system-prompt`, no `--settings`, and no `agy` args. |
| B8 | `RUSTERM_AGENT_CONTEXT=0` with `codex` | Still passes `--no-daemon`; injects no start-hook args. |

### C. Waiting, failure reporting, and non-interference with permissions (`#440`)

| ID | Case | Expected result |
|---|---|---|
| C1 | `codex` not in tab `PATH` | `wt exec` writes `error codex is not installed: ...`, exits `127`; `wt new` fails immediately naming `codex is not installed` and lists left-in-place worktree, branch, and tab (nothing deleted). |
| C2 | `codex` exits immediately (`exit 1`) | `wt new` fails with `codex ended right after it started.` and lists left-in-place worktree, branch, and tab. |
| C3 | `codex` reports `program: "codex"`, `status: "failed"` | `wt new` fails immediately with `codex reported a failure. It may still run in the tab; read the tab before you start the work again.` and lists left-in-place worktree, branch, and tab. |
| C4 | `codex` reports `program: "codex"`, `status: "waiting"` (e.g. folder trust or permission prompt) through settle / launch limit | `wt new` returns `Ok` with `waits = true`, `waits_for_user: true` in `--json`, and `"The tab waits for you: codex asks something before it goes on."` in text output. No input is sent to the tab to answer the prompt. |
| C5 | `codex` reports `waiting` then `running` (or `done`) before settle expires | `wt new` returns immediately with `waits = false` and no `waits_for_user` field. |
| C6 | Tab never runs `wt exec` line (timeout) | `wt new` fails with `codex did not start in the tab within ...`; temp launch dir is removed so executing the `wt exec` line afterwards fails and starts nothing. |
| C7 | `tab.open` loses connection (`Outcome::Unknown`) | CLI exits `3`, stdout JSON has `{"outcome": "unknown", ...}` mentioning `maybe a tab, with or without codex`; MCP returns `isError: true` with `structuredContent.outcome == "unknown"`. |

### D. Regression checks preserving `claude` and `agy` behavior

| ID | Case | Expected result |
|---|---|---|
| D1 | Existing `tests/new_work.rs` suite for `claude` | `--name`, `--model`, `--effort`, `--append-system-prompt` once, `RUSTERM_START_HOOK` removed, `--settings` passed, `$RUSTERM_CLAUDE` honored for non-native auth, single-word prompt refused, `RUSTERM_AGENT_CONTEXT=0` disables brief/settings. |
| D2 | Existing `tests/new_work.rs` suite for `agy` | `--no-server`, `--model`, `--effort`, `--prompt-interactive`, single-word prompt allowed, pane named without `--name` argv, `RUSTERM_AGENT_ARGS.agy.args` (`--add-dir`) prepended once unless `RUSTERM_AGENT_CONTEXT=0`, `$RUSTERM_CLAUDE` ignored, `waiting` -> `waits_for_user`, `failed` -> error. |
| D3 | Launch dir compatibility (`a_launch_folder_without_an_agent_starts_claude`, `a_launch_folder_with_an_unknown_agent_starts_nothing`) and timeout cleanup ordering | Pre-`#413` launch dir without `agent` starts `claude`; unknown agent writes error and starts nothing; `Launch::drop` removes `launch.json` before `agent` and `wt exec` reads `agent` before removing `launch.json` so cleanup cannot mis-start `claude`. |

### E. `#441` / `#444` / `#422` Rusterm-side acceptance tests (TDD)

| ID | Case | Expected result |
|---|---|---|
| E1 | `start_hook::agent_args` emits both `agy` and `codex` within 16 KiB | `agy` has `args: ["--no-server", "--add-dir", ...]`, `once_flags: ["--no-server"]`, `--no-server` in `flags`. `codex` has `args: ["--no-daemon"]`, `once_flags: ["--no-daemon"]`, `--no-daemon` in `flags`, `more.unless: ["hooks"]`, `more.args: ["-c", "hooks.SessionStart=..."]`, `task: true`, `commands: { resume, fork }`, excluding `--remote`/`--cloud`/`-i`/`--image`. |
| E2 | Special characters in data folder path (`space`, `'`, `"`, `\`, `$HOME`, `U+007F`) | `codex` `more.args[1]` parses cleanly with real `toml_edit::DocumentMut` (`U+007F` escaped as `\u007F`), yields `hooks.SessionStart[0].hooks[0].command`, and executing it via `/bin/sh -c` in a Rusterm tab outputs valid JSON with `hookSpecificOutput.additionalContext == AGENT_BRIEF` (and `{}` outside a tab or with `RUSTERM_AGENT_CONTEXT=0`). Same for `agy` `.agents/hooks.json`. |
| E3 | `start_hook::launch_args_for` with `once_flags` and `--` separator | Deduplicates `--no-server` / `--no-daemon` only when present before `--`; never treats a prompt word after `--` (e.g. `["--", "--no-daemon"]`) as a flag; includes `more.args` for `codex`; ignores malformed JSON or NUL bytes. |
| E4 | `wt new --agent agy` and `wt new --agent codex` with `RUSTERM_AGENT_ARGS` set | `agy` gets `--add-dir <dir>` and exactly one `--no-server`; `codex` gets `-c hooks.SessionStart=...` and exactly one `--no-daemon`, plus `-- <prompt>` once. When `RUSTERM_AGENT_CONTEXT=0`, both keep `--no-server` / `--no-daemon` and get no hook args. |
| E5 | `rusterm help wt` offline skill consistency & `docs/agent-context.md` (`AGENT_BRIEF`) | `rusterm help wt` outputs the embedded `plugin/skills/new-wt/SKILL.md` body offline (no window, no agent config); `SKILL.md` requires user authorization, preserves requested `--agent`, and gives explicit `--agent` examples (omitting `--effort` for `codex`); `AGENT_BRIEF` points all agents to `rusterm help wt` (noting `/rusterm:new-wt` for Claude Code only, without claiming native skill auto-discovery for Codex/`agy`). |

### F. Existing-directory agent launch (`#494`) acceptance tests (TDD)

| ID | Case | Expected result |
|---|---|---|
| F1 | `rusterm tab open --cwd <dir> --agent claude\|agy\|codex` in a plain non-git folder and in a linked Git worktree (with `git` stubbed to fail/record calls) | Opens a new tab at `<dir>`, passes normal per-agent args (`--no-server` for `agy`, `--no-daemon` for `codex`, hooks via `RUSTERM_AGENT_ARGS` once, respected when `RUSTERM_AGENT_CONTEXT=0`), never invokes `git`, creates no folder/branch/worktree, preserves `tab.open` JSON fields (`session_id`, `workspace`, `auth_source`, `reused`, `session_name`, etc.) plus `"agent"`. |
| F2 | Validation before RPC (CLI & MCP) | Rejects missing/empty/whitespace/nonexistent/file `cwd` (never falls back to `$HOME`), `~//tmp` (stays under `$HOME`, never `/tmp`), raw or symlink-resolved trailing-whitespace directory paths (never trims into a sibling dir), relative `cwd` resolves against target `workspace.folder` (not caller cwd), conflicts with `--cmd`, `--reuse`/`reuse_existing: true`, `--worktree`, `--branch`, `--base`, unknown agent, `--effort` with `codex`, `--model`/`--effort`/`--prompt`/`--prompt-file` without `--agent`, bad JSON types on MCP; zero `tab.open` RPCs sent and no existing tab receives input. |
| F3 | Prompt delivery once (long >180 KiB via `--prompt-file`, quotes, newlines, leading `-`, shell metachars) | Arrives byte-for-byte once via `wt exec`; `tab.open` `cmd` stays short; second `wt exec` fails and starts nothing. |
| F4 | Waiting, missing executable, immediate exit, reported failure, timeout, unknown outcome (`Outcome::Unknown`) | `waiting` -> `waits_for_user: true` without sending input; missing bin / immediate exit / `failed` / timeout -> error naming tab & folder left in place, no retry, temp dir cleaned; lost `tab.open` -> exit `3` (`outcome: "unknown"`) on CLI and `structuredContent.outcome == "unknown"` on MCP. |
| F5 | Regression & parity | Ordinary `tab open` (raw `--cmd`, `--reuse`, `--worktree`) unchanged; MCP `rusterm_open_tab` schema includes `agent`, `model`, `effort`, `prompt`, `prompt_file` and matches CLI behavior; `help tab`, `help agent`, `docs/agent-context.md`, and `SKILL.md` updated. |
