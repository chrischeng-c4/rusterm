# New work: `rusterm wt new` and the skill `/rusterm:new-wt`

Issues: #203, #413 (`agy`), #440 (`codex`). Code: `src/new_work.rs`. Shared launch rules and boundaries: [agent-launch.md](agent-launch.md).

One command makes a new worktree on a new branch, opens a tab in it and starts an agent there.

```text
rusterm wt new <name> [--ws <ws>] [--branch <br>] [--base <ref>]
               [--role console|worker|reviewer|planner] [--writable]
               [--agent claude|agy|codex] [--model <model>] [--effort <level>]
               [--session-name <name>]
               [--prompt <text> | --prompt-file <file>] [--bg] [--json]
```

The MCP tool `rusterm_new_worktree` does the same, with `name`, `workspace`, `branch`, `base`, `role`, `writable`, `agent`, `model`, `effort`, `session_name`, `prompt`, `prompt_file` and `background`. See [profile-roles.md](profile-roles.md) for role defaults, precedence, read-only reviewer launch and `--writable` opt-in (`#515`), and the writable `planner` note (`read_only: false`).

The command (`rusterm wt new`) and skill (`new-wt`) have shipped; the command words are constants in `src/new_work.rs` and the skill lives in `plugin/skills/new-wt/`.

## Which repository

The first rule that applies:

1. The repository of the command's current folder, when it belongs to the workspace: the workspace folder is inside one of its checkouts, or its main checkout is inside the workspace folder. So a linked worktree and a workspace with several repositories work.
2. The repository of the workspace folder.
3. None: an error, and nothing is made.

A repository that is not related to the workspace is never used. "Inside" compares real paths, links resolved, part by part, so `~/repos/rush-x` is not inside `~/repos/rush`. The output, `--json` and the errors name the repository that was used, because with `--ws` from a folder of another repository rule 2 applies.

For the MCP tool the current folder is that of the `rusterm mcp` process.

## Branch and base

- The branch is `<name>`, or `--branch`.
- With `--base <ref>`, nothing is fetched.
- Without it, `main` is fetched from `origin` and the branch starts at `origin/main`. A fetch that fails, or takes longer than 60 seconds, is an error and nothing is made: starting from an old `main` without saying so is what this command is there to avoid. A repository without any remote uses its local `main`. A repository with remotes but none called `origin` needs `--base`.
- git never asks for a password here: `GIT_TERMINAL_PROMPT=0`, no terminal (git runs in its own session, so ssh cannot ask for a host key or a passphrase) and `GIT_ASKPASS` and `SSH_ASKPASS` are `/usr/bin/false`. An `ssh` option of the user (`GIT_SSH_COMMAND`, `core.sshCommand`) is not changed. Known limit: a credential helper of git, for example the keychain, can still answer without a question.
- The new branch tracks nothing, so a plain `git push` cannot reach `main`.

## Always new

The folder and the branch must not exist. The command looks first, then claims the folder itself before git fills it (git would accept an empty folder of somebody else), and lets git create the branch (`git worktree add -b`), which fails when it exists. `rusterm tab open --worktree` stays the command that can reuse a worktree.

The place is the worktree layout of the workspace, as for `tab open`.

One worktree at a time is made in each repository, also together with `tab open --worktree` ([window-and-rustermd.md](window-and-rustermd.md#commands-that-start-a-shell-or-make-a-worktree)).

### A worktree that is not complete

git that was killed while it made a worktree leaves the folder, and `tab open --worktree` and the tab picker do not use it. It is known by the state of the worktree's own git folder (`.git/worktrees/<name>`): it has a `locked` file with a reason, and no `index`. git locks a worktree while it makes it and writes the index when all files are there. The words of the reason are not read, because git translates them. git can still be at work there, for example when somebody runs it by hand, so the refusal says that first, and names no command that removes the folder.

A worktree that somebody locked (`git worktree lock`, with or without a reason) has its index and is used. One case is refused that is complete in its own way: a worktree made with `git worktree add --no-checkout --lock --reason <text>` has no index either.

## Where the work happens

git runs in the command process, not in the app: a fetch can take long and the app answers the control socket on the thread that draws. The app only lists workspaces and tabs, opens the tab and reports it.

## The first task

`tab open --cmd` types a line into the shell. A task typed that way would be read by the shell, and a terminal cuts a long line before the shell reads it. So the task is not typed:

1. The command writes the arguments of the agent to a file in a private folder (`0700`) under `$TMPDIR`.
2. It types a short fixed line: `'<rusterm>' wt exec '<folder>'`.
3. `wt exec`, in the tab, reads the file, removes it, and replaces itself with the agent (`exec`). The task is one argument, byte for byte, whatever it holds, in every shell.

When the command gives up, it removes the folder, so a line that the shell reads late starts nothing.

Limits, checked before anything is made:

- The task is at most 256 KiB and holds no NUL byte.
- For `claude` only, a task that is one lowercase ASCII word is refused: `claude` reads `claude -- mcp` as its command `mcp`, also after `--`.

## The agent

`claude` (the default without `--role`), `agy` (the [Antigravity CLI](#agy)), or `codex` (the [Codex CLI](#codex)). When `--role console|worker|reviewer|planner` is given, the agent, model and effort resolve from CLI flags, then the Profile's saved role defaults, then built-in defaults ([profile-roles.md](profile-roles.md)). The arguments of `claude` are `--name=<session name>`, `--model=<model>` and `--effort=<level>` when given, `--append-system-prompt <brief>`, then `--` and the task.

- **Effort** ([#383](https://github.com/chrischeng-c4/rusterm/issues/383)). `--effort <level>` says how much the new session thinks. The levels are those of Claude Code: `low`, `medium`, `high`, `xhigh`, `max` (one list, `src/effort.rs`). Another word is refused before anything is made. Without the option the line is as before, and Claude Code takes its own setting. A choice that works: Haiku 5.5 `medium` for most work, Sonnet 5.6 `medium` for work that needs judgment, Opus 5.6 `low` for the few hard tasks. The effort of a tab is [kept over a resume](restart-window.md#the-effort-of-a-resumed-conversation-384).
- **Brief.** `wt exec` adds the [start text](agent-context.md) to the system prompt of this `claude`, once, and takes `RUSTERM_START_HOOK` away from it, so that the [start hook](start-hook.md) does not give it a second time. `RUSTERM_AGENT_CONTEXT=0` turns both off.
- **Profiles.** A tab with an own sign-in source starts `$RUSTERM_CLAUDE`, as the app does for its other lines.
- **Program.** `claude` is looked up in the `PATH` of the tab. A shell alias or function called `claude` is not used.
- **Name.** `<workspace>:<name>` (#75), or `--session-name`, for every agent. When an open tab has the name, a number is added. The name is that of the pane ([pane-names.md](pane-names.md)); only `claude` also gets it as `--name`.

### `agy`

Its arguments are `--no-server`, `--model=<model>` and `--effort=<level>` when given, and `--prompt-interactive=<task>`. Each value is one word with its flag, so a task that starts with `-`, or is one word, is not read as something else.

- `--no-server` keeps the session in the tab: without it a user setting can attach `agy` to a shared server, and then the agent's commands would not have the environment of this tab. Only this mode was measured.
- The levels of `--effort` are those of Claude Code. `agy` also knows `none`, which is not taken.
- `--session-name` names the pane (as for `claude`); `agy` itself has no `--name` flag, so the name is not passed on its command line.
- The [start text](start-hook.md) comes by the hook: `wt exec` adds the `agy` arguments of `RUSTERM_AGENT_ARGS` in front. It gets no skill. For `agy` only, the start text also says that inside the sandbox `git` in a worktree, `gh`, `rusterm` and builds that download fail, so the agent should run them outside of the sandbox from the start, in their plain form, and never go around a refused permission.
- **Rush shims and the sandbox** ([#456](https://github.com/chrischeng-c4/rusterm/issues/456)). When `wt exec` starts `agy` and `RUSH_SHIM_DIR` is set, it reads `~/.gemini/antigravity-cli/settings.json` (without writing to it). Unless the user's `permissions.allow` lets the sandbox read both the shim folder and the real `rush` folder behind its symlinks (with no matching `deny` or `ask` `read_file` rule), or the sandbox is surely off (`enableTerminalSandbox: false`, `agentMode` set and not `"auto"`, and no `--sandbox` or `--mode` argument), `wt exec` leaves the shim folder out of `PATH` for that `agy` process (and sets `SHELL` to the real shell only when it points into the shim folder). Without those two rules, commands of `agy` do not go through Rush, so Rush's deletion guard and short output do not apply there. Example rules (made-up home folder):
  ```json
  "read_file(/Users/alice/.rusterm/rush/shims)",
  "read_file(/Users/alice/.rusterm/rush/bin)"
  ```
  An open tab keeps the settings of its start. An `agy` typed directly by the user is not covered yet (that is a separate change in Rush).
- Not measured: whether a task whose first line starts with `/` or `!` is read by `agy` as one of its commands.
- A folder that `agy` does not know yet makes it ask whether to trust it. Rusterm does not answer and does not write that setting.

### `codex`

Its arguments are `--no-daemon`, `--model=<model>` when given, `-c model_reasoning_effort=<level>` when `--effort` is given, and `-- <task>` when a task is given. See [agent-launch.md](agent-launch.md) for the shared launch rules and boundaries.

- `--no-daemon` keeps hooks and shell commands in this tab's environment instead of the shared `app-server` ([codex.md](codex.md#the-shared-server)).
- `--effort <level>` is validated against the cached or live model catalog ([agent-catalog.md](agent-catalog.md)) using the single unified rule (refused only when a fresh catalog knows the model and excludes that effort) and passed as `-c model_reasoning_effort=<level>`.
- `--` separates options from the task, so a task that starts with `-` or is a subcommand word such as `resume` stays one prompt argument, delivered once through `wt exec`.
- `--session-name` names the pane only; `codex` gets no `--name` flag.
- Like `agy`, `codex` reports its state: `running` or `done` ends the wait, `failed` ends with an error leaving the worktree, branch and tab in place, and `waiting` (for example a folder trust or permission prompt) returns with `waits_for_user` in `--json`. Rusterm never answers user permissions or passes hook/approval bypass flags.
- The start brief for `codex` comes by the start hook ([#444](https://github.com/chrischeng-c4/rusterm/issues/444)): `wt exec` prepends `-c hooks.SessionStart=[...]` from `RUSTERM_AGENT_ARGS` once (skipping duplicate `--no-daemon` via `once_flags`, and omitted when `RUSTERM_AGENT_CONTEXT=0`). `wt exec` never passes Claude's `--append-system-prompt` or `--settings` to `codex`.

## When it returns

It returns when the agent runs: the app sees `claude` in the tab, or the agent's process is still there after 5 seconds. A new folder can make Claude Code ask whether to trust it; the command cannot see that question, so look at the tab. After 60 seconds without an agent it gives up.

`agy` and `codex` report their state (`agy` says `waiting` for about a second at its start also when it is signed in, and `codex` can show a folder trust prompt after a couple of seconds). So for `agy` and `codex` the command returns when it works (`running` or `done`), and else 15 seconds after the start. When it then waits, the answer says so (`waits_for_user` in `--json`): look at the tab. When it reports a failure, the command ends with an error that says so; the worktree and the tab stay.

An error after the worktree was made says what exists: the worktree, the branch and the tab. Nothing is removed.

The exit codes are those of the other commands ([control-plane.md](control-plane.md#carried-out-not-carried-out-not-known)). It is 3, "not known", when the app does not answer `tab open` in time: the worktree and the branch are there, and a tab may be there or may still open. The agent can have started in it. In a tab that opens later it does not, because the folder with its arguments is gone by then. So look at `rusterm tab list` and at the tab first, and start the agent in the worktree yourself only when none runs there. The same command again is refused, because the folder and the branch exist.

## The skill comes with Rusterm

The plugin `rusterm`, with the skill `new-wt`, is in `plugin/` of this repository and is built into the program. Nobody installs it.

Decided by the owner on 2026-12-22: **one switch** controls both the Rusterm skills and the startup text for Claude. It is the card "Rusterm Skills and Startup Text" in App settings ([artboard](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Dialogs-App-settings-claude-skills)), Off / On, default On. Off means a plain terminal.

**The switch acts on tabs that are opened afterwards**, for both parts. Open tabs and running sessions keep what they have. Tabs that start again after all tabs were stopped, or when the window is opened again, count as opened afterwards. Reason: the startup text is in the environment of a tab, which is fixed when the tab starts, so an open tab cannot get the change without a change in Rush.

| | On | Off |
|---|---|---|
| `CLAUDE_CODE_PLUGIN_DIRS` | the user's folders, then Rusterm's | the user's folders only |
| Startup text | by the [start hook](start-hook.md) | not given; `RUSTERM_AGENT_CONTEXT=0`, so neither a hook, rush nor `wt new` adds it |
| Status line of Claude (`RUSTERM_CLAUDE_SETTINGS`, [context-usage.md](context-usage.md)) | `--settings` for Claude, with the wrapper of Rusterm | not set |

- **An older `rustermd` (0.7.1 from before this change) does not know the new `env_remove` field** and adds the startup text itself. Off is still plain there: the window also sends `RUSTERM_AGENT_CONTEXT=0`, which Rush honours, and an empty `CLAUDE_CODE_PLUGIN_DIRS` where it has no folder of the user's to keep. The variable `RUSTERM_AGENT_BRIEF` may then be in the tab, but nothing reads it. A restart of `rustermd` is not needed.
- Off also wins when the environment of Rusterm itself has these variables, for example when it was started from a Rusterm tab. A `RUSTERM_AGENT_CONTEXT=0` that the user set stays when the switch is on.
- The variable is in the [official list of environment variables](https://code.claude.com/docs/en/env-vars): `:` between paths, absolute or `~` paths, Claude Code 2.1.280 or later. An older version ignores it and starts as before.
- No argument is added to `claude`, and it works in every shell. `--plugin-dir` of the user still works.
- The plugin is in `claude-plugin/` in the data folder of the installation (the Preview app has its own). The app writes it at each start when the switch is on, so an update or a move needs nothing. The new folder is complete before it takes the place of the old one in one step (`renamex_np`), and it is never emptied, so a running session does not lose the skill. Only files that Rusterm writes are removed, and the `.DS_Store` that Finder leaves beside them. A symlink in that place is refused. A folder with something in it that Rusterm did not write gives way to a clean one and is kept beside it; [start-hook.md](start-hook.md) says when it stays as it is.
- An `env` block in the user's `settings.json` that sets the same variable wins over the tab's value.
- Nothing is written to `~/.claude`, and a session outside Rusterm does not get the skill.
- `rusterm mcp` still sends the startup text as its instructions: the user registered it, so that is their choice.

## Not in this

Removing worktrees, and a button in the app (#75). To start an agent in an existing directory without a new worktree, run `rusterm tab open --cwd <dir> --agent <agent>`. In a new integrated Rush tab (paired `v0.9.5` in `rush.pair`), typing `agy` or `codex` adds the isolation flags and start hooks automatically via [rush#366](https://github.com/chrischeng-c4/rush/issues/366). Already-open tabs keep their original environment. See [agent-launch.md](agent-launch.md).
