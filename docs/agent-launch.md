# Unified interactive agent launch

Epics and issues: [#439](https://github.com/chrischeng-c4/rusterm/issues/439), [#440](https://github.com/chrischeng-c4/rusterm/issues/440), [#422](https://github.com/chrischeng-c4/rusterm/issues/422), [#441](https://github.com/chrischeng-c4/rusterm/issues/441), [#444](https://github.com/chrischeng-c4/rusterm/issues/444), [#494](https://github.com/chrischeng-c4/rusterm/issues/494), and [rush#366](https://github.com/chrischeng-c4/rush/issues/366).

## Goal and rationale

Rusterm stays agent-agnostic while giving all three interactive coding agents — `claude`, `agy`, and `codex` — one shared launch model:

- **Tab environment isolation**: `agy` starts with `--no-server` and `codex` starts with `--no-daemon` so hooks and agent shell commands inherit this tab's `RUSTERM_SESSION_ID` instead of a shared background server ([codex.md](codex.md#the-shared-server), [agy.md](agy.md)).
- **Once-only task and brief delivery**: prompts pass through a private `0700` launch folder and `rusterm wt exec` instead of being typed into a shell, so long text, newlines, quotes, leading `-`, and subcommand words arrive byte-for-byte once. Start briefs come through each agent's hook (or Claude's `wt exec` system prompt with `RUSTERM_START_HOOK` removed), never twice, and respect the integration switch (`RUSTERM_AGENT_CONTEXT=0`).
- **Permission boundary**: Rusterm never answers folder-trust, hook-trust, sign-in, or tool-permission prompts, never writes trust hashes or approval settings into an agent's config, and never passes bypass flags (`--dangerously-bypass-hook-trust`, `--dangerously-bypass-approvals-and-sandbox`, `--dangerously-skip-permissions`).

## Usage

### New worktree and branch (`rusterm wt new` / `rusterm_new_worktree`)

Creates a fresh Git worktree and branch from `origin/main` (or `--base`), opens a tab, and starts the requested agent ([new-work.md](new-work.md)):

```sh
rusterm wt new <name> --agent claude [--model <model>] [--effort <level>] [--prompt-file <file>] [--bg] [--json]
rusterm wt new <name> --agent agy    [--model <model>] [--effort <level>] [--prompt-file <file>] [--bg] [--json]
rusterm wt new <name> --agent codex  [--model <model>]                    [--prompt-file <file>] [--bg] [--json]
```

All agents can read the full offline workflow via `rusterm help wt` (which embeds `plugin/skills/new-wt/SKILL.md` without opening a window or reading agent settings). In Claude Code the same skill is also loaded as `/rusterm:new-wt`. Rusterm does not claim native skill auto-discovery for Codex or `agy`.

### Existing directory (`rusterm tab open --cwd <dir> --agent` / `rusterm_open_tab`)

Opens a fresh tab in an existing directory — including a linked Git worktree or a plain folder outside Git — without invoking `git` or creating a folder, branch, or worktree ([control-plane.md](control-plane.md)):

```sh
rusterm tab open --cwd <dir> --agent claude|agy|codex [--ws <ws>] [--auth-source native|oauth|api_key]
                 [--model <model>] [--effort <level>] [--session-name <name>]
                 [--prompt <text> | --prompt-file <file>] [--bg] [--json]
```

Ordinary `tab open` / `rusterm_open_tab` without `--agent` (including raw `--cmd`, `--reuse`, and `--worktree`) is unchanged.

## Shared design across the three agents

### Per-agent launch rules (`src/new_work.rs`)

| Rule | `claude` | `agy` | `codex` |
|---|---|---|---|
| Isolation flag | None | `--no-server` | `--no-daemon` |
| Session / pane name | Pane gets `session_name`; `claude` also gets `--name=<name>` when set | Pane only (no `--name` argv) | Pane only (no `--name` argv) |
| `--model` | `--model=<model>` | `--model=<model>` | `--model=<model>` |
| `--effort` | `low`, `medium`, `high`, `xhigh`, `max` | Same 5 levels (`none` refused) | Refused before any RPC or `git` call |
| First task (`--prompt` / `--prompt-file`, <= 256 KiB, no NUL) | `-- <task>` (single lowercase ASCII word refused) | `--prompt-interactive=<task>` | `-- <task>` (leading `-` and subcommand words like `resume`/`fork` stay one prompt) |
| Program lookup in `wt exec` | `$RUSTERM_CLAUDE` when `RUSTERM_AUTH_SOURCE != native`, else `PATH` | `PATH` only | `PATH` only |
| Start brief (`RUSTERM_AGENT_CONTEXT != 0`) | `wt exec` injects `--append-system-prompt` + optional `--settings` and unsets `RUSTERM_START_HOOK` | `wt exec` prepends `launch_args_for` (`--add-dir <data>/agent-start/agy`, deduplicating `--no-server`) | `wt exec` prepends `launch_args_for` (`-c hooks.SessionStart=...`, deduplicating `--no-daemon`) |
| Integration off (`RUSTERM_AGENT_CONTEXT=0`) | No brief, no `--settings` | Keeps `--no-server`, no `--add-dir` | Keeps `--no-daemon`, no `-c` hook |
| Waiting / failure reporting | Returns once `program == "claude"` or after `settle` (5 s) | Returns immediately on `running`/`done`, errors on `failed`, waits up to `3 * settle` (15 s) and reports `waits_for_user: true` on `waiting` | Same as `agy` |

### Launch handoff and cleanup ordering

- `Launch::new` writes `agent` (`0600`) **before** `launch.json` (`0600`).
- `Launch::drop` removes `launch.json` **before** `remove_dir_all`.
- `wt exec` reads `agent` **before** reading and removing `launch.json` (one-time consumption).
- An older `rusterm mcp` (pre-`#413`) that wrote no `agent` file still falls back to `claude`, while timeout cleanup on a new launch can never remove `agent` ahead of `launch.json` and mis-start `claude`.

### Existing-directory `cwd` resolution (`#494`)

- `--cwd <dir>` is required whenever `--agent` is set; `--cmd`, `--reuse` (`reuse_existing: true`), `--worktree`, `--branch`, and `--base` are refused before any RPC, as are `--model`/`--effort`/`--prompt`/`--prompt-file` without `--agent`.
- Absolute (`/...`) and tilde (`~`, `~/...`) paths are validated locally via `expand_dir_path` before any RPC (`~//tmp` stays under `$HOME`, never `/tmp`; raw or symlink-resolved paths with leading/trailing whitespace are rejected so `tab.open` cannot trim them into a sibling folder).
- Relative paths skip `workspace.list` and go directly to `tab.open` in a single RPC, so the window selects the workspace once (preserving integer index vs. string name and avoiding focus/sort races) and resolves against `workspace.folder.or(HOME)`. `OpenedAgentTab.cwd` records the canonical `path` returned by `tab.open`. Leading/trailing whitespace on the raw relative `cwd` is rejected before the RPC.

### Typed shell commands and Rush (`#422`, `#441`, `#444`, `rush#366`)

When the integration switch is on, `start_hook::agent_args` emits `RUSTERM_AGENT_ARGS` with both `agy` and `codex` entries ([start-hook.md](start-hook.md#what-rusterm-tells-rush)):

- `agy`: `args: ["--no-server", "--add-dir", "<data>/agent-start/agy"]`, `once_flags: ["--no-server"]`, keeping `--no-server` in `flags` (so `agy --no-server --conversation <id>` and typed `agy --no-server` omit the duplicate flag and still get `--add-dir`).
- `codex`: `args: ["--no-daemon"]`, `once_flags: ["--no-daemon"]`, `more: { args: ["-c", "hooks.SessionStart=[{hooks=[{type=\"command\",command=<TOML 1.0 basic string>}]}]"], unless: ["hooks"] }`, `commands: { resume, fork }`. The hook command is escaped for both POSIX `sh` single-quoting and TOML 1.0 basic strings (including `U+007F` as `\u007F`).
- `wt exec` uses the same `once_flags` rule (`launch_args_for`), scanning only arguments before `--` so a task word such as `--no-daemon` is never mistaken for a flag.

**Rush version requirement**: paired **Rush 0.9.4** (with [rush#366](https://github.com/chrischeng-c4/rush/issues/366)) reads `RUSTERM_AGENT_ARGS` and `RUSTERM_START_HOOK`, so typing `agy` or `codex` directly in a new integrated Rush tab injects the isolation flags and start hooks automatically (and nested interactive Rush deduplicates `RUSTERM_START_HOOK`). Earlier releases (**Rush 0.9.3** and older) do not read `RUSTERM_AGENT_ARGS` or `RUSTERM_START_HOOK`. Already-open shells keep their existing environment; how an upgrade restarts running services follows `rusterm update`'s own check rather than guaranteeing that old services are always preserved.

## Acceptance cases and verification

### Rusterm unit and integration suites (`--locked`, headless stand-ins)

- **`tests/new_work.rs`**: CLI/MCP/help/skill parity for `claude`, `agy`, `codex`; `wt new --agent codex` (`--no-daemon`, `--model`, `-- <prompt>`, `--effort` refused before `git` or RPC, waiting/failure/timeout/unknown reporting); `wt exec` once-only consumption, cleanup ordering, `once_flags` deduplication, and `--` task boundary; `rusterm help wt` offline `SKILL.md` consistency; `#494` `tab open --cwd --agent` and `rusterm_open_tab` (plain folder & linked worktree without `git`, integer vs. same-named workspace, single-RPC focus-race avoidance, no-folder `HOME` fallback, `~//tmp`, raw/symlink trailing-whitespace rejection, waiting, immediate exit, timeout without retry, missing binary, `Outcome::Unknown`, and ordinary `tab open` regression).
- **`src/start_hook.rs`**: `RUSTERM_AGENT_ARGS` schema and 16 KiB limit for `agy` and `codex`; `once_flags` invariant; real `toml_edit` parsing and `/bin/sh -c` execution of hook paths containing spaces, quotes, backslashes, `$HOME`, and `U+007F`; `launch_args_for` edge cases; `AGENT_BRIEF` guidance checks.
- **`tests/cli_mcp.rs`**: offline `help agent` and `AGENT_BRIEF` <= 1500 bytes budget, CLI/MCP parsing and socket behavior.

### Joint Rusterm + Rush headless PTY verification

Verified **10/10 passed** with Rusterm `5ab173f3` (actual `start_hook::agent_args()` and `claude_tab::write_plugin()` output, path containing spaces and a single quote) paired with an unreleased Rush build (`f1d78482`, `rush#366`) in isolated headless PTYs (`HOME`, `PATH`, `RUSH_DAEMON_DIR`, stand-in `agy`/`codex`/`claude` binaries only):

1. Typed `agy` -> `--no-server`, `--add-dir <dir>`, hook emits brief once.
2. Typed `agy --no-server --conversation <uuid>` -> one `--no-server`, `--add-dir`, hook once.
3. Typed `agy --server` -> untouched.
4. Typed `codex` -> `--no-daemon`, `-c hooks.SessionStart=...`, TOML + `/bin/sh -c` hook emits brief once.
5. Typed `codex --no-daemon` -> one `--no-daemon`, `-c` hook once.
6. Typed `codex resume <id>` and `codex fork <id>` -> injected args placed after subcommand and before `<id>`, hook once.
7. Typed `codex -c 'hooks.PreToolUse=[]'` -> `--no-daemon` only, Rusterm hook suppressed (`more.unless=["hooks"]`).
8. Integration off (`RUSTERM_AGENT_CONTEXT=0`, no `RUSTERM_AGENT_ARGS`/plugin) -> typed `agy`, `codex`, `claude` untouched, 0 brief copies.
9. Nested interactive Rush -> `claude` with `RUSTERM_START_HOOK == RUSTERM_SESSION_ID` -> 0 Rush `--append-system-prompt` copies, 1 plugin hook copy.

## Known limits and out-of-scope boundaries

- **Stand-in verification only**: real `claude`, `agy`, `codex` binaries and the `Rusterm.app` GUI window were not launched during automated or joint PTY verification; first-run interactive trust/hook-approval prompts on real agents remain manual checks.
- **Older Rush (0.9.3 and earlier) and open shells**: tabs running Rush 0.9.3 or older (or shells opened before updating) do not receive `RUSTERM_AGENT_ARGS` for typed `agy`/`codex` commands; open a new tab after updating to Rusterm 0.9.4 with paired Rush 0.9.4 (restarts follow `rusterm update`'s judgment and do not guarantee preserving old services in every case).
- **Non-Rush shells and full paths**: starting `agy` or `codex` by full path or from a non-Rush shell bypasses Rush and receives no `RUSTERM_AGENT_ARGS`.
- **Trailing-whitespace directory paths in `tab open --agent`**: rejected before opening a tab so `tab.open`'s `raw.trim()` cannot silently open a sibling directory.
- **Separate work**: Codex conversation resume (`#443`), Codex cross-tab messaging (`#442`), and the Inspector Start panel (`#75`) are tracked separately.
