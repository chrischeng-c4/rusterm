# Profile role defaults and `--role` launch

Issue: [#519](https://github.com/chrischeng-c4/rusterm/issues/519), [#543](https://github.com/chrischeng-c4/rusterm/issues/543) (part of [#517](https://github.com/chrischeng-c4/rusterm/issues/517)). Code: `src/roles.rs`, `src/profiles.rs`, `src/new_work.rs`, `src/cli.rs`, `src/mcp.rs`.

Each Rusterm Profile stores optional defaults for four agent roles (`console`, `worker`, `reviewer`, `planner`), each with `agent`, `model`, and `effort`. `src/roles.rs` is the single source of truth for the list of roles; CLI help, error messages, and MCP schemas derive their lists from it. Launching a tab with `--role` (or MCP `role`) resolves those defaults before calling `agent_catalog` validation and checking executable availability.

## Built-in defaults

| Role | Default `agent` | Default `model` | Default `effort` | Current write mode |
| --- | --- | --- | --- | --- |
| `console` | `claude` | `opus` | `low` | writable |
| `worker` | `agy` | `gemini-helium` | `high` | writable |
| `reviewer` | `codex` | `gpt-6.3-astra` | `persistent` | read-only when agent supports it (`codex` via per-session MCP unless a rule file allows a command outside the short list, `claude` via sandbox; `agy` refused without `--writable`, [#515](https://github.com/chrischeng-c4/rusterm/issues/515)) |
| `planner` | `claude` | `opus` | `high` | writable (`read_only: false`; not a read-only role) |

The `console` built-in default effort is `low` because careful judgment moves to `planner` before the work and to `reviewer` after it; `console` hands out work, follows progress, and passes questions on. A saved `console` entry keeps its own effort.

Every supported agent (`claude`, `agy`, `codex`) can fill any role. These are defaults, not restrictions. The `planner` profile of Hive (`src/hive/config.rs`) stays separate.

## Storage and compatibility (`workspaces.json` v2)

- Role defaults are stored as an optional `roles` field on `Profile` inside `workspaces.json` v2 (`src/profiles.rs`). When unset, `roles` is omitted so older versions see no new field.
- Future workspace-level overrides can add the same optional `roles` field on `SavedWorkspace` without bumping the `workspaces.json` version.
- Future per-profile sign-in bindings for `agy` ([#427](https://github.com/chrischeng-c4/rusterm/issues/427)) and `codex` ([#536](https://github.com/chrischeng-c4/rusterm/issues/536)) live alongside `roles` as optional fields on `Profile`; neither is implemented in this change.
- Hive configuration (`src/hive/config.rs`) and `console_tab_id` ([#499](https://github.com/chrischeng-c4/rusterm/issues/499)) remain completely separate.
- `roles` is preserved as raw JSON values inside `RoleDefaults`. Old v1/v2 files without `roles` load cleanly with built-in defaults, and a v2 file with only the three earlier roles (`console`, `worker`, `reviewer`) loads without a warning, uses the built-in default for `planner`, and is not changed by loading. Unrecognized role names, extra fields inside role objects, invalid agent/model/effort strings, explicit `null`, and non-object `roles` values emit a warning on load and **never** quarantine `workspaces.json`, never drop the raw value on round-trip, and never silently substitute a different agent.
- **Downgrade risk**: a build with only three roles keeps an unknown `planner` entry and warns. Older versions of Rusterm (before [#519](https://github.com/chrischeng-c4/rusterm/issues/519)) ignore `roles` when loading `workspaces.json` (so they do not crash or quarantine the file), **but they drop `roles` (and any unknown fields) the next time they save `workspaces.json`**.
- Changes to role defaults affect new tabs only. Running tabs are never modified or interrupted.

## Precedence and validation

When `--role <console|worker|reviewer|planner>` (or MCP `role`) is supplied:

1. **Resolution order**: CLI/MCP flags (`--agent`, `--model`, `--effort`) override Profile defaults, which override built-in defaults.
2. **Changing `--agent` drops prior model and effort**: if `--agent` differs from the resolved role's agent, the role's saved/default `model` and `effort` are discarded unless explicitly passed as flags on the same command. If `--agent` matches the resolved role's agent, the role's `model` and `effort` are kept unless overridden.
3. **Partial saved entries**: a saved role with `agent` and no `model`/`effort` leaves `model`/`effort` unset (it does not mix in another agent's built-in defaults). A saved role with `model` or `effort` and no `agent`, or a malformed entry/map, stops with a clear error instead of silently guessing an agent.
4. **Unified catalog validation**: every resolved `(agent, model, effort)` goes straight through `agent_catalog::validate` ([agent-catalog.md](agent-catalog.md)). There is no separate compatibility table and no validation special case for `persistent`.
5. **Pre-launch executable check**: when `--role` is used, Rusterm checks executable availability from the caller's environment/`PATH` (and for non-native `claude` profiles also checks the real Claude Code installation via `auth::binary()`) before running `git`, creating a worktree, or calling `tab.open`. If missing, the command stops and explains why. Note that if the caller's `PATH` contains the agent while the new tab's `PATH` does not, pre-launch checking cannot reliably see the tab's future `PATH`; `wt exec` detects it after the worktree/tab are created and leaves them in place with an error.
6. **`persistent` queuing warning**: when `--role` resolves to `codex` with effort `persistent`, Rusterm emits a warning that `persistent` can stay busy for a long time and messages sent to that tab will queue ([#510](https://github.com/chrischeng-c4/rusterm/issues/510)). Validation itself still follows `agent_catalog` uniformly.
7. **Read-only `reviewer` and writable `planner` ([#515](https://github.com/chrischeng-c4/rusterm/issues/515))**: `src/roles.rs` holds one table (`read_only_support`) derived from `docs/agents.md`:
   - `claude` (measured `2.1.358`): **supported** — launched with `--permission-mode dontAsk --tools Read,Glob,Grep,Bash --settings <json>` (`sandbox.enabled: true`, `autoAllowBashIfSandboxed: true`, `failIfUnavailable: true`, `allowUnsandboxedCommands: false`, `excludedCommands: ["gh pr view *", "gh pr diff *", "gh pr checks *"]`, `filesystem.denyWrite: [<worktree>]`, `network.allowUnixSockets: [<control_socket>]`, and `permissions.allow: ["Bash(gh pr view *)", "Bash(gh pr diff *)", "Bash(gh pr checks *)"]`), reporting `read_only: true`. Unpiped `gh pr view`, `gh pr diff`, and `gh pr checks` run without prompting; `gh pr comment`, pipes, chained commands, and every write stay in the sandbox and fail (`docs/agents.md`). Existing `RUSTERM_CLAUDE_SETTINGS` (such as `statusLine`) is merged without weakening `sandbox` (including `excludedCommands`) and preserves existing `permissions.allow` entries while appending the three `gh` read rules once.
   - `codex` (measured `0.180.0`, A10): **supported** — launched with `--no-daemon --sandbox read-only --ask-for-approval never` plus per-session `-c mcp_servers.rusterm_reviewer...` (a dedicated server name so single-key `-c` overrides do not merge with a user's `[mcp_servers.rusterm]` in `config.toml`) exposing only `rusterm_send_message`, `rusterm_message_history`, `rusterm_ask_user`, `rusterm_list_tabs`, `rusterm_tab_status`, and `rusterm_read_screen` (each with `approval_mode="approve"`, `RUSTERM_SOCKET=<control_socket>`, no tab-opening or typing tools), reporting `read_only: true`. Because Codex has no flag to skip rule files for one start and `decision = "allow"` runs outside the sandbox (even a prefix like `git diff` allows `git diff --output=<file>`), Rusterm strictly checks `$CODEX_HOME/rules/*.rules`, project `.codex/rules/*.rules` up to the repository root, and `/etc/codex/rules/*.rules` before starting. Every `allow` rule (including rules that omit `decision`) must match the short list in `src/roles.rs` (`CODEX_READ_ONLY_ALLOW_PREFIXES`: read-only `gh` commands and `rusterm` message, question, and reading commands — no `git`, `cargo`, or scripts). Non-literal/computed entries (such as loops or variables), symlinks, and unreadable files are refused. The error names the file and how many rules block the start (never rule text) and tells the user to rerun `rusterm setup permission` when it is Rusterm's managed file (see `#578`), remove the rule, choose another agent, or pass `--writable`. Network access was not measured for Codex and experimental Codex network options are **not** enabled, so a read-only Codex reviewer uses local `git diff` on this Mac and has no `gh`; do not ask it to run `gh`, and have `console` name the branch and commit.
   - `agy`: **unsupported** — can run `git` outside its sandbox with allowed `git` rules and cannot report over a Unix socket inside the sandbox. Refused without `--writable`.
   - **Version check (Rule 5)**: before starting a read-only reviewer, Rusterm runs `<agent> --version` and accepts the measured version and newer versions in the same major line (`claude`: `>= 2.1.358, < 3`; `codex`: `>= 0.180.0, < 1`). Newer versions are **assumed and not measured**. Older versions, another major version, unreadable versions, or failing/timed-out `--version` calls are refused before any `git` work or `tab.open` RPC (`--writable` remains available). A refused option or missing sandbox ends the start and never falls back to a weaker mode.
   - **`--writable` (MCP `writable: true`)**: explicit user opt-in allowing an unsupported `reviewer` agent to launch with write access (`read_only: false` in text and `--json`). Agents must set it only when the user explicitly asked for it. Refused without `--role reviewer`.
   - **Limits**: read-only protects local files against mistakes and is **not a security boundary**. It does not block GitHub actions (beyond Claude's sandbox keeping `gh pr comment`, pipes, chained commands, and writes inside the sandbox) or anything the user explicitly allows in the agent afterwards.
   - **Control socket guard (Rule 12)**: `CONTROL_METHODS_READ_ONLY_TABLE` in `src/roles.rs` classifies every control-socket method. A tab marked `read_only: true` may read tabs/workspaces/profiles, send/read messages, and ask questions; methods that start programs, type into tabs, or mutate window/workspace/profile state (and any unknown method) are refused before anything happens. Until `#446` authenticates the caller tab from the OS connection, the guard reads `params["_caller"]`, so a process that changes its environment variable can bypass it; a request without a tab identity cannot be attributed and passes through.
   - **Persistence and resume (Rules 6–8)**: `SavedTab::read_only` and `SavedTab::read_only_sessions` save the read-only mark and the exact conversation IDs that belong to read-only launches (Claude IDs or `agy:<id>` keys; omitted when `false`/empty; older files load without them; an older Rusterm ignores them and drops them on its next save). The mark binds to the first conversation seen after a read-only launch and follows continuations; inner Claude Code sessions are ignored (`#573`). A conversation started by hand in the same tab has no read-only mark, and ending a read-only conversation clears the tab's active `read_only` flag while keeping its ID in `read_only_sessions` so resuming that specific conversation stays read-only. Reattaching to `rustermd` and reopening closed tabs keep the mark. Both automatic restart (`src/resume_once.rs`, `Rusterm::resume_command`) and manual resume (`src/start_claude.rs`) write `--settings` into `<channel_data_dir>/read-only/<hash>.json` (mode `0600`) and pass `--permission-mode dontAsk --tools Read,Glob,Grep,Bash --settings '<file>'`; if the settings file cannot be written or the folder is unknown, the conversation stays waiting rather than resuming writable. A read-only `agy` tab does not auto-resume with write access.
   - **Not proven yet**: the sandbox, `gh` reads, and MCP reporting were measured in **separate runs** (`docs/agents.md`), not combined together and not combined after a resume. That combined behavior must be tried with real agents before release.
   - A `planner` writes files (such as screen designs in Folio, approved by the owner before tests and code) and uses `gh` to draft, correct, and publish agreed issues; it is not a read-only role, and `--role planner` keeps reporting `read_only: false`.
8. **Unchanged without `--role`**: omitting `--role` keeps the exact existing behavior (no `profile.current` call, no extra fields in text/JSON output, same pre-existing launch path).

## Inspection and user-controlled updates

```text
rusterm profile roles [--profile <name-or-id>] [--json]
rusterm profile roles set <console|worker|reviewer|planner> --agent <claude|agy|codex> [--model <model>] [--effort <level>] [--profile <name-or-id>] [--json]
rusterm profile roles reset <console|worker|reviewer|planner> [--profile <name-or-id>] [--json]
```

- `profile.current` and `profile.list` expose read-only `roles` (showing `source`: `"default"` or `"profile"`, resolved fields, `read_only` / `read_only_supported` / `read_only_reason` or `read_only_measured_version` for `reviewer`, `read_only: false` for `planner`, and raw/warning metadata for invalid saved entries).
- `profile.roles` (read-only when no `action` is supplied) returns the profile's roles and any warnings. Passing `profile: null` is treated as omitted, matching other RPCs.
- `profile roles set` validates `(agent, model, effort)` through `agent_catalog::validate` in the CLI before sending `profile.roles` (`action: "set"`) over the control socket; the server performs syntax validation via `agent_catalog::check_syntax` without blocking the UI thread.
- `profile roles reset` removes the saved override for that role so it falls back to the built-in default.
- Updating role defaults via `rusterm profile roles set|reset` is an **instruction for agents**, not a permission boundary: Rusterm cannot reliably distinguish an agent running a shell command inside a tab from a user typing the command. Bundled agent skills instruct agents not to edit defaults, and MCP intentionally exposes no role-mutation tool.
- Managed callers inside a tab may only inspect or update their own profile; passing `--profile` for another profile is refused.

### Profile settings UI

Profile settings (`src/profile_view.rs`, `src/profile_roles_ui.rs`) is a second way to inspect and edit the same `RoleDefaults` values shown by `rusterm profile roles`. It displays the four roles in design order (`Console`, `Planner`, `Worker`, `Reviewer`) below Auto-Ask Nudge, while `AgentRole::ALL` keeps its CLI order.

- Reads options exclusively from in-memory `agent_catalog` results (`visible_models()` for choices, `find_model()` to check saved names). Nothing runs on the UI thread; `agy` and Codex catalogs load on background threads using the sign-in search folders (`PATH` is `None` when empty).
- Never overwrites saved values during load, refresh, check, sign-in, or sign-out. Only an explicit user choice calls `RoleDefaults::set` for that role (preserving unknown fields).
- **Choosing a new agent** writes once with the first visible model of its list and effort `high` if supported, else the model's default effort, else none. With no list loaded, only the agent is saved (`model` and `effort` unset, displayed as `Default`). Choosing the already-selected valid agent does nothing.
- **Choosing a new model** keeps the current effort (even if unsupported, so it is marked rather than swapped). Models with no efforts or unknown efforts save without an effort and disable the effort selector; if a saved entry still carries an effort there, it is kept, marked, and offers `Default`.
- **Changes via `profile.roles`** while Profile settings is open appear immediately in the window. See [design/profiles.md](../design/profiles.md) for the exact marks, banners, and keyboard rules.

## Launch syntax

```text
rusterm wt new <name> --role console|worker|reviewer|planner [--writable] [--agent <agent>] [--model <model>] [--effort <level>] [--prompt-file <file>] [--bg] [--json]
rusterm tab open --cwd <dir> --role console|worker|reviewer|planner [--writable] [--agent <agent>] [--model <model>] [--effort <level>] [--prompt-file <file>] [--bg] [--json]
```

MCP tools `rusterm_new_worktree` and `rusterm_open_tab` accept optional `role` (`"console"`, `"worker"`, `"reviewer"`, `"planner"`) and optional `writable` (`boolean`, allowed only with `role: "reviewer"` when the user explicitly agreed to write access). For `tab open`, `--role` obeys the same restrictions as `--agent`: it requires an existing `--cwd` and cannot be combined with `--cmd`, `--reuse`, `--worktree`, `--branch`, or `--base`.
