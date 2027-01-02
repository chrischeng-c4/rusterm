# The start text comes by a hook (#422)

Issue [#422](https://github.com/chrischeng-c4/rusterm/issues/422), epic
[#411](https://github.com/chrischeng-c4/rusterm/issues/411). The text is
[agent-context.md](agent-context.md). Decided by the owner on 2026-12-27: Claude
Code, `agy` and Codex get it through a hook that is brought in when the agent
starts. Rusterm writes to no settings of an agent.

The plugin for Claude Code also has a hook for its question tool
([ask-user.md](ask-user.md#the-question-tool-of-claude-code)) and turn-boundary
hooks for background-work handover
([message-queue.md](message-queue.md#3-queue-behavior)).

## Turn-boundary hooks (#567)

When only background work remains after an agent turn, Rusterm checks a
hook-written turn-boundary file in a private `0700` folder (`turn-over/`) below
the channel data folder, without calling the window or touching user settings:

| Agent | Hooks added | Script location | Output |
|---|---|---|---|
| Claude Code | `UserPromptSubmit` (`timeout: 5`), `Stop` (`timeout: 5`) | `plugin/hooks/turn` (`claude-plugin/hooks/turn`) | Nothing (exit `0`) |
| `agy` | `PreInvocation` (`timeout: 5`), `Stop` (`timeout: 5`) | `agent-start/turn` (outside `agy/`) | `{}` (exit `0`) |

- Existing `SessionStart` and `PreToolUse` hook commands stay byte for byte unchanged.
- Each agent process writes its own `0600` files named `<session_id>-<ppid>.start` and `<session_id>-<ppid>.over`, keeping only timestamps (nanoseconds since epoch), process number, agent name, and Claude Code background task `type` values. No conversation text is logged or stored, and nothing is written through a symlink.
- The scripts exit `0` outside a Rusterm tab or with `RUSTERM_AGENT_CONTEXT=0`, and do **not** require `RUSTERM_START_HOOK` (so `wt exec` tabs still get them).
- On turn start (`UserPromptSubmit`, or `PreInvocation` when the ids match, are missing, or cannot be read), the script removes `.over` directly with `/bin/rm -f` (working on a full disk and without Rusterm's binary) before invoking `turn-hook` to record `.start`. On Claude Code `UserPromptSubmit`, stdin is not parsed.
- If `turn-hook` is missing, cannot start, or exits non-zero (for example on a crash, unsupported binary, or write error), `plugin/hooks/turn` drains stdin and removes `.over` directly with `/bin/rm -f` while still exiting `0`.
- `agy` `PreInvocation` and `Stop` set `"timeout": 5` (seconds, per the `agy` `hooks.json` schema; omitted defaults to 30 s). Existing `SessionStart` stays unchanged.
- On `Stop`, `turn-hook` parses JSON up to `1 MiB` (never substring-matching text) and writes `.over` with the timestamp captured when `turn-hook` began only when allowed background work remains (`background_tasks` for Claude Code; `conversationId == rootConversationId` and `fullyIdle: false` for `agy`). Otherwise it removes `.over`. Subagent events of `agy` (differing ids) do nothing.
- Full paths are used for system tools (`/bin/rm`, `/bin/cat`) so a tab's `PATH` cannot hijack them.
- `rustermd` and Rush need no changes. Tabs started before the update, older agents, and disabled hooks have no files and wait as before.

Measured with a release build on macOS (1 warm-up run, 20 timed runs each):

| Hook | Median | Min | Max |
|---|---|---|---|
| Claude Code `UserPromptSubmit` (`start`) | 7.63 ms | 6.69 ms | 9.56 ms |
| Claude Code `Stop` (`stop`) | 8.68 ms | 8.44 ms | 9.36 ms |
| `agy` `PreInvocation` (`start`) | 8.72 ms | 8.34 ms | 9.45 ms |
| `agy` `Stop` (`stop`) | 8.55 ms | 8.35 ms | 9.16 ms |

## How the hook comes in

| Agent | What brings it in | Who adds it |
|---|---|---|
| Claude Code | `hooks/hooks.json` in the plugin that Rusterm already loads with `CLAUDE_CODE_PLUGIN_DIRS` ([new-work.md](new-work.md)) | nobody: every shell |
| `agy` | `--no-server --add-dir <data folder>/agent-start/agy`, which holds `.agents/hooks.json` | Rush ([rush#366](https://github.com/chrischeng-c4/rush/issues/366)), and `wt exec` for its own `agy` |
| Codex | `--no-daemon -c 'hooks.SessionStart=[{hooks=[{type="command",command="..."}]}]'` | Rush ([rush#366](https://github.com/chrischeng-c4/rush/issues/366)), and `wt exec` for its own `codex` ([#441](https://github.com/chrischeng-c4/rusterm/issues/441), [#444](https://github.com/chrischeng-c4/rusterm/issues/444)) |

**One script** (`plugin/hooks/start`) is in the plugin and in
`<data folder>/agent-start/`. Its argument is the name of the agent, and it
prints the file `<agent>.json` beside it, which Rusterm writes with the text of
this build in the shape that the agent reads. It prints `{}` outside of a
Rusterm tab, with `RUSTERM_AGENT_CONTEXT=0`, and when the file is missing. It
asks the app nothing, needs no `rusterm` on the `PATH`, and ends with 0.

**The command of the hook does not change after a release**, because Codex asks
the user again for a changed command. What changes goes into the script and the
files beside it.

### Once, never twice

Rush v0.9.1 to v0.9.3 add the text to a `claude` themselves. So each tab is told
which way it has:

- When `rustermd` (or the window, for a tab of its own) starts a shell whose
  plugin folder of Rusterm holds the hook, it sets `RUSTERM_START_HOOK` to the id
  of the tab and `RUSTERM_AGENT_BRIEF` to an **empty string**. Rush then adds no
  text and still passes `RUSTERM_CLAUDE_SETTINGS`, so the status line works.
- The script gives Claude Code the text only when `RUSTERM_START_HOOK` is equal to
  `RUSTERM_SESSION_ID`.
- A tab that was started before the update has no `RUSTERM_START_HOOK`: the hook
  in the rewritten plugin folder says nothing, and Rush adds the text as before.
  The same with a `rustermd` from before this change.
- `wt exec` adds the text to the system prompt of its `claude` as before, and takes
  `RUSTERM_START_HOOK` away from it.
- The `settings.json` of Claude Code that the tab uses can turn hooks off
  (`disableAllHooks`, `allowManagedHooksOnly`) or set `CLAUDE_CODE_PLUGIN_DIRS`
  itself. Then the tab keeps the old way. The same when such a file is there and
  cannot be read to tell: it is no regular file, or is larger than 1 MiB. Reading
  it never waits.

### Claude Code: what the hook does

Measured with 2.1.358, `-p`, a plugin from `CLAUDE_CODE_PLUGIN_DIRS`, a temporary
`HOME` and `CLAUDE_CONFIG_DIR` and a stand-in model on the same Mac: at a start,
after a resume and after `/compact` the request holds the text **once**. The hook
runs again at each of them; a resume does not add the same text a second time, and
a compaction drops the old copy and gets a new one. A fork is from
the [documentation](https://code.claude.com/docs/en/hooks#sessionstart) only.

`/clear` was tried in an interactive session with the same stand-in: the request
after it holds the text once. In a folder that is not trusted yet, the hook runs
after the user answers the trust dialog, and the text is in the first request.

**The text weighs less by its place.** Before, it was in the system prompt; now it
is a message of the conversation (role `system`). The documentation does not say
how much that matters for a hook.

### Counted with Rush v0.9.1 and v0.9.2

With both releases built from their tags, and a stand-in `claude` that counts the
text on its line and from the hook of its plugin:

| Tab | Copies |
|---|---|
| new: `claude`, `claude --continue`, `claude "a task"` | 1, by the hook; `--settings` is passed |
| old `rustermd`, or a tab from before the update | 1, by Rush |
| the same, `claude "a task"` | 0, as before |
| switch off, or `RUSTERM_AGENT_CONTEXT=0` typed | 0 |
| a shell that is not Rush (zsh), new / old | 1 / 0 |

### Who gets the text now and did not before

A `claude` in a tab with a shell that is not Rush, with a task on its line, with
`-p`, with a system prompt of the user, or with an option that Rush does not know.

### The folder that `agy` gets

`--add-dir` makes the folder part of the workspace of the agent, so the agent may
be able to write there, and a changed hook would run at the next start. The added
folder `agent-start/agy/` holds only `.agents/hooks.json`; the script and the texts
are beside it. For `agy` only, `agy.json` appends one short paragraph after
[agent-context.md](agent-context.md) saying that inside the sandbox of `agy`,
`git` in a worktree, `gh`, `rusterm` and builds that download fail, and to run
them outside of the sandbox from the start, in their plain form, without going
around a refused permission ([#456](https://github.com/chrischeng-c4/rusterm/issues/456),
[#475](https://github.com/chrischeng-c4/rusterm/issues/475)).

Both this folder and the plugin folder of Claude Code are compared and written
again **at each tab that opens**, and nothing is written through a link.

- A folder with something in it that Rusterm did not write, or with a part that
  cannot be listed, gives way to a clean one. The old one is kept beside it as
  `.<name>-kept-<id>`; nothing is deleted. Rusterm does not remove these folders
  later either: they hold what somebody else wrote, and a removal cannot be undone.
  They are moved, not copied, and one appears only when something was added to
  the folder.
- A `.DS_Store` that Finder leaves does not count.
- One exception for the plugin folder: a text file of the user, directly in it,
  stays while every file of Rusterm is as written. At an update it moves with the
  old folder.
- A folder is given to an agent only when every file in it that Rusterm writes is
  as this build writes it, is a file itself, and nothing else stands there but such
  a note. Otherwise the tab gets none and is not marked, and Rush adds the text as
  before.

A tab gets `RUSTERM_START_HOOK` only when the hook in the plugin folder is what
Rusterm writes.

### The switch in Settings

Off: no plugin folder, no `RUSTERM_START_HOOK`, no `RUSTERM_AGENT_ARGS` in tabs
that are opened from then on. The files in the data folder of Rusterm stay, because
a tab that is open keeps what it has and an `agy` started there with a missing
folder could fail. Nothing was written to the settings of an agent.

### Known limits

- The text is a message of the conversation, not part of the system prompt, so it
  may weigh less than before.
- A Claude Code older than 2.1.280 does not load the plugin folder. It got the text
  from Rush before and gets none now.
- Hooks turned off by the settings of an organisation, by those of a project that
  is not read (below), or `--bare`: no text.
- `agy` started by its full path or from another shell: no text.
- `codex` with any hook on the line, for example only a `PreToolUse`: no text.
- A second interactive Rush that is started inside a tab: with Rush v0.9.1 to
  v0.9.3, a `claude` there gets the text twice. Seen with Rush v0.9.1 and
  v0.9.2. Rush v0.9.4 reads `RUSTERM_START_HOOK` and avoids the duplicate
  ([rush#366](https://github.com/chrischeng-c4/rush/issues/366)). Already-open
  tabs keep their original environment.
- With the shared server of `agy` or `codex`, the hook would decide by the
  environment of the server, not of the tab ([agy.md](agy.md)). Rusterm does not
  add its arguments to a line with `agy --server`.
- `disableAllHooks` in the settings of a project is read only for the folder that
  the tab opens in, not for a folder that the shell goes to later. Project settings
  cannot set `CLAUDE_CODE_PLUGIN_DIRS`.
- A `CLAUDE_CONFIG_DIR` that a shell startup file sets: its settings are not read.
- A shell startup file that sets `CLAUDE_CODE_PLUGIN_DIRS` without keeping what is
  there: Claude Code does not load the plugin, and the tab has no text. This cannot
  be seen when the tab opens.
- `disableAllHooks` or `allowManagedHooksOnly` from `managed-settings.d`, device
  management or the server: not read.
- `agy`: whether it asks to trust the added folder is not measured, and not whether
  the text comes again after a resume or `/clear`.

## What Rusterm tells Rush

Implemented in Rush v0.9.4 ([rush#366](https://github.com/chrischeng-c4/rush/issues/366)). Without the variable, Rush behaves as before. In a new integrated Rush 0.9.4 tab, typing `agy` or `codex` gets the launch arguments automatically. For an existing directory, use `rusterm tab open --cwd <dir> --agent <agent>`. For a new worktree, use `rusterm wt new`. Rush v0.9.3 and older do not add arguments from `RUSTERM_AGENT_ARGS`. Already-open tabs keep their original environment. See [agent-launch.md](agent-launch.md) for the shared launch rules.

Rusterm starts no `agy` or `codex` that the user types, so Rush adds the
arguments that bring the hook in. Which arguments, and which command lines get
them, is data in one variable of the tab. A new agent or a new option of an agent
then needs no new Rush.

### `RUSTERM_AGENT_ARGS`

A JSON object. Each key is the name of a program.

```json
{
  "agy": {
    "args": ["--no-server", "--add-dir", "<folder of Rusterm>"],
    "once_flags": ["--no-server"],
    "flags": ["-c", "--continue", "--no-server"],
    "values": ["--model"],
    "task": false
  },
  "codex": {
    "args": ["--no-daemon"],
    "once_flags": ["--no-daemon"],
    "more": { "args": ["-c", "hooks.SessionStart=[{hooks=[{type=\"command\",command=\"sh '<script>' codex\"}]}]"], "unless": ["hooks"] },
    "flags": ["--no-daemon", "--search"],
    "values": ["-m", "--model"],
    "task": true,
    "commands": {
      "resume": { "flags": ["--last", "--all"], "values": [], "words": 2 },
      "fork": { "flags": ["--last", "--all"], "values": [], "words": 2 }
    }
  }
}
```

| Key | Type | Meaning |
|---|---|---|
| `args` | strings, required | What Rush adds |
| `once_flags` | strings, optional | Flags listed in **both** `args` and `flags` (for example `--no-server` or `--no-daemon`). When the command line already contains such a flag (before `--`, never a task/value), Rush omits that same flag from the injected `args` and still adds the rest of `args` and `more` |
| `flags` | strings | Known options without a value |
| `values` | strings | Known options with one value: the next argument, or `--name=value` for a long option |
| `task` | boolean, default `false` | One argument that is a task is allowed. A task is what Rush already takes for a task of `claude`: it does not start with `-` and has a character other than ASCII letters, digits, `-` and `_` |
| `more` | object | A second group of arguments: `args` (strings) are added after `args`, **unless** a value of an option on the line, without its leading spaces, starts with one of the strings of `unless`. Then only `args` of the program are added |
| `commands` | object | Subcommands that start a session. The key is the word |
| `commands.<word>.flags`, `.values` | strings | Known options of this command, **besides** those of the program |
| `commands.<word>.words` | number, default `0` | How many arguments that are not options may follow the word. Any text, also a plain word such as a session id |

### When Rush adds them

All of this:

1. The command **after aliases are expanded** is the plain name of a key, without
   a `/`. A function of that name comes first and gets nothing; a `codex` that a
   function runs gets the arguments.
2. Standard input and output are terminals, after redirections and pipes.
3. `RUSTERM_SESSION_ID` is a whole number, `RUSTERM_SOCKET` is set and
   `RUSTERM_AGENT_CONTEXT` is not `0` (with the assignments of this command).
4. The whole line is known:
   - **Without a command:** each argument is a flag, an option with its value, or
     (with `task`) one task.
   - **With a command:** options of the program may stand before the word. The
     first argument that is not an option and not a value is the word. After it,
     each argument is a flag or an option with a value (of the program or of the
     command), or one of at most `words` other arguments.
   - A value is not empty and does not start with `-`.
   - Anything else adds nothing: an unknown option, `--`, a word that is not in
     `commands` and is not a task.

Except for flags listed in `once_flags` (such as `--no-server` and
`--no-daemon`, which Rusterm keeps in both `args` and `flags` so Rush omits the
duplicate flag when already present and still adds the rest of `args` and
`more`), an option that the user can also give and that the agent refuses a
second time is left out of the lists by Rusterm, so the line of the user wins.

### Where they go

- Without a command: directly after the name of the program.
- With a command: directly **after the word of the command**.

So `codex resume <id>` becomes `codex resume <args> <id>`, where `codex resume`
takes the same options as `codex` does.

The arguments go to the program as they are: no expansion, no split, no shell.

### Reading and limits

- `RUSTERM_AGENT_ARGS` and `RUSTERM_START_HOOK` are read once, when an interactive
  Rush starts, before the profile files. A later change in the shell has no
  effect. Not for `rush -c`, scripts and shims.
- Taken only when `RUSTERM_SESSION_ID` is a whole number.
- It stays in the environment of child programs, like `RUSTERM_CLAUDE_SETTINGS`.
  It holds no secret.
- Limits: 16 KiB in all, which holds whatever the other limits allow; 8 programs;
  `args` 16 entries of at most 4 KiB each, no NUL byte; `once_flags` 16 entries,
  each present in both `args` and `flags`; `flags` and `values` 64
  entries each; 8 commands; `words` at most 8. A name of a program or a command is
  `[a-z][a-z0-9_-]{0,31}`. `more.args` has the limits of `args`; `unless` holds
  at most 64 strings, none of them empty.
- **All of it is ignored** when it is not valid JSON, has a key twice, has a name of
  a program or command that is not as above, is over a limit or has a wrong type.
  The shell starts as usual, without a message on each prompt.
- **Only that program is ignored** when Rush implements the name itself or guards it
  (for example `git`, `gh`, `rm`, `sudo`), and when its entry or one of its
  commands has a key that Rush does not know. A later Rusterm can then add a
  condition without an older Rush adding arguments where it must not.
- **Rusterm answers for the content.** Nothing from a repository, the name of a
  workspace or tab, or output of a terminal goes into it.
- `claude` is not in it. It stays with `RUSTERM_CLAUDE_SETTINGS`.

### `RUSTERM_START_HOOK`

Rusterm sets it to the id of the tab when the hook gives the text in this tab. It
then also sets `RUSTERM_AGENT_BRIEF` to an empty string, which Rush v0.9.1 takes
as "no text". One case is left: a second interactive Rush that is started inside
the tab finds no `RUSTERM_AGENT_BRIEF` (the first one removed it) and adds the
text that Rush has built in. So: **when `RUSTERM_START_HOOK` is equal to
`RUSTERM_SESSION_ID`, Rush takes the start text as an empty string. The
`--settings` of the status line are not affected.**

### An older Rush

It does not know `RUSTERM_AGENT_ARGS`: `agy` and `codex` start as they were typed,
without the start text, and `codex` without `--no-daemon`
([codex.md](codex.md#the-shared-server)).

### Measured with `codex` 0.180.0, 2026-12-27

In a terminal without a window, with a temporary `HOME` and `CODEX_HOME` and a
stand-in model on the same Mac. The hooks of this test ran without the approval
question (`--dangerously-bypass-hook-trust`, which Rusterm never passes).

| Line | Start hooks that ran |
|---|---|
| a `SessionStart` hook in the user's `config.toml`, none on the line | the user's |
| the same, and `-c 'hooks.SessionStart=[ours]'` | both: ours does **not** replace the hooks of `config.toml` |
| `codex resume --no-daemon -c ours <id>`, and the same with `fork` | ours and the user's: the arguments work directly after the word |
| `-c ours -c theirs` | theirs: the later one replaces the earlier |
| `-c theirs resume -c ours <id>` | **ours**: a `-c` after the word wins over one before it |
| `-c 'hooks={SessionStart=…}'`, and `-c ' hooks.SessionStart=…'` with a leading space | theirs: both spellings are taken |
| `-c '"hooks".SessionStart=…'`, `'hooks'.SessionStart`, `hooks."SessionStart"` | none: `codex` ends with "unknown configuration field" |

The row with `-c` on both sides is why `more` has `unless`: a user who gives hooks
on the line keeps them, and gets no start text of Rusterm. That is so for every
hook, also one that is not `SessionStart`.

For `agy`: that options work in front of the others is read in its help only, and
that two `--add-dir` both load their hooks is **not measured** (a run needs a
signed-in `agy`).

### What Rusterm puts in it

From `agy --help` of 1.6.4 and `codex --help` of 0.180.0. Rusterm emits both
`agy` and `codex` entries when the integration switch is on (`#422`, `#441`,
`#444`). Rush 0.9.4 applies them to typed `agy` and `codex` commands in new
integrated tabs via [rush#366](https://github.com/chrischeng-c4/rush/issues/366).
See [agent-launch.md](agent-launch.md).

**`agy`**, `task` false.

- `args`: `["--no-server", "--add-dir", "<data folder>/agent-start/agy"]`.
- `once_flags`: `["--no-server"]` (so `agy --no-server --conversation <id>` and a
  user-typed `agy --no-server` omit the duplicate `--no-server` and still get
  `--add-dir`).
- `flags`: `-c`, `--continue`, `--dangerously-skip-permissions`, `--new-project`,
  `--no-server`, `--remote-control`, `--sandbox`.
- `values`: `--add-dir`, `--agent`, `--conversation`, `-r`, `--resume`,
  `--effort`, `--log-file`, `--mode`, `--model`, `--project`,
  `-i`, `--prompt-interactive`, `--settings`.
- Left out: print mode (`-p`, `--print`, `--prompt`, `--input-format`,
  `--output-format`, `--json-schema`, `--print-timeout`,
  `--disable-slash-commands`); `--server`, `--remote-agent` and `--hub`, where the
  session is not in this tab.

**`codex`**, `task` true.

- `args`: `["--no-daemon"]`.
- `once_flags`: `["--no-daemon"]` (so a user-typed `codex --no-daemon` omits the
  duplicate `--no-daemon` and still gets the `SessionStart` hook).
- `more`: `args: ["-c", "hooks.SessionStart=[{hooks=[{type=\"command\",command=<TOML string>}]}]"]`,
  `unless: ["hooks"]`. The command is `sh '<shell-quoted script>' codex`, escaped
  for both POSIX `sh` single-quoting and TOML 1.0 basic string syntax (including
  `U+007F` as `\u007F`) so spaces, quotes and special characters in the data
  folder path survive both parsers.
- `flags`: `--no-daemon`, `--oss`, `--strict-config`, `--approve-for-me`,
  `--dangerously-bypass-approvals-and-sandbox`, `--dangerously-bypass-hook-trust`,
  `--worktree`, `--search`, `--no-alt-screen`.
- `values`: `-c`, `--config`, `--enable`, `--disable`, `-m`, `--model`,
  `--local-provider`, `-p`, `--profile`, `-s`, `--sandbox`, `-C`, `--cd`,
  `--add-dir`, `-a`, `--ask-for-approval`.
- `commands`: `resume` with the flags `--last`, `--all`,
  `--include-non-interactive` and `words` 2; `fork` with the flags `--last`,
  `--all` and `words` 2.
- Left out: `--remote`, `--remote-auth-token-env`, `--cloud`, `--env`, where the
  session is not on this Mac; `-i`, `--image`, which takes several values.
