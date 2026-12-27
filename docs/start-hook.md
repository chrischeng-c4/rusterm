# The start text comes by a hook (#422)

Issue [#422](https://github.com/chrischeng-c4/rusterm/issues/422), epic
[#411](https://github.com/chrischeng-c4/rusterm/issues/411). The text is
[agent-context.md](agent-context.md). Decided by the owner on 2026-12-27: Claude
Code, `agy` and Codex get it through a hook that is brought in when the agent
starts. Rusterm writes to no settings of an agent.

## What Rusterm tells Rush

A specification for Rush. Nothing of it needs a change in a released Rusterm:
without the variable Rush behaves as before.

Rusterm starts no `agy` or `codex` that the user types, so Rush adds the
arguments that bring the hook in. Which arguments, and which command lines get
them, is data in one variable of the tab. A new agent or a new option of an agent
then needs no new Rush.

### `RUSTERM_AGENT_ARGS`

A JSON object. Each key is the name of a program.

```json
{
  "agy": {
    "args": ["--add-dir", "<folder of Rusterm>"],
    "flags": ["-c", "--continue"],
    "values": ["--model"],
    "task": false
  },
  "codex": {
    "args": ["--no-daemon", "-c", "hooks.SessionStart=[…]"],
    "flags": ["--search"],
    "values": ["-m", "--model"],
    "task": true,
    "commands": {
      "resume": { "flags": ["--last", "--all"], "values": [], "words": 2 }
    }
  }
}
```

| Key | Type | Meaning |
|---|---|---|
| `args` | strings, required | What Rush adds |
| `flags` | strings | Known options without a value |
| `values` | strings | Known options with one value: the next argument, or `--name=value` for a long option |
| `task` | boolean, default `false` | One argument that is a task is allowed. A task is what Rush already takes for a task of `claude`: it does not start with `-` and has a character other than ASCII letters, digits, `-` and `_` |
| `commands` | object | Subcommands that start a session. The key is the word |
| `commands.<word>.flags`, `.values` | strings | Known options of this command, **besides** those of the program |
| `commands.<word>.words` | number, default `0` | How many arguments that are not options may follow the word. Any text, also a plain word such as a session id |

### When Rush adds them

All of this:

1. The command is the plain name of a key: no `/`, no alias, no function, no
   builtin and no guarded program of Rush. Aliases and functions of the user come
   first.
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

An option that the user can also give, and that the agent refuses a second time,
is left out of the lists by Rusterm, so the line of the user wins.

### Where they go

- Without a command: directly after the name of the program.
- With a command: directly **after the word of the command**.

So `codex resume <id>` becomes `codex resume <args> <id>`, where `codex resume`
takes the same options as `codex` does.

The arguments go to the program as they are: no expansion, no split, no shell.

### Reading and limits

- Read once, when an interactive Rush starts, before the profile files. A later
  change in the shell has no effect. Not for `rush -c`, scripts and shims.
- Taken only when `RUSTERM_SESSION_ID` is a whole number.
- It stays in the environment of child programs, like `RUSTERM_CLAUDE_SETTINGS`.
  It holds no secret.
- Limits: 16 KiB in all; 8 programs; `args` 16 entries of at most 4 KiB each, no
  NUL byte; `flags` and `values` 64 entries each; 8 commands; `words` at most 8.
  A name of a program or a command is `[a-z][a-z0-9_-]{0,31}`.
- A value that is not valid JSON, or is over a limit, or has a wrong type: all of
  it is ignored and the shell starts as usual, without a message on each prompt.
- A key that Rush does not know, in the entry of a program or a command: that
  program is ignored. A later Rusterm can then add a condition without an older
  Rush adding arguments where it must not.
- **Rusterm answers for the content.** Nothing from a repository, the name of a
  workspace or tab, or output of a terminal goes into it.
- `claude` is not in it. It stays with `RUSTERM_CLAUDE_SETTINGS`.

### `RUSTERM_START_HOOK`

Rusterm sets it to the id of the tab when the hook gives the text in this tab. It
then also sets `RUSTERM_AGENT_BRIEF` to an empty string, which Rush v0.9.1 takes
as "no text". One case is left: a second interactive Rush that is started inside
the tab finds no `RUSTERM_AGENT_BRIEF` (the first one removed it) and adds the
text that Rush has built in. So: **when `RUSTERM_START_HOOK` is equal to
`RUSTERM_SESSION_ID`, Rush adds no `--append-system-prompt`.**

### An older Rush

It does not know `RUSTERM_AGENT_ARGS`: `agy` and `codex` start as they were typed,
without the start text, and `codex` without `--no-daemon`
([codex.md](codex.md#the-shared-server)).

### What Rusterm puts in it

From `agy --help` of 1.6.4 and `codex --help` of 0.180.0. `codex` comes with
[#441](https://github.com/chrischeng-c4/rusterm/issues/441) and
[#444](https://github.com/chrischeng-c4/rusterm/issues/444).

**`agy`**, `task` false.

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

- `flags`: `--oss`, `--strict-config`, `--approve-for-me`,
  `--dangerously-bypass-approvals-and-sandbox`, `--dangerously-bypass-hook-trust`,
  `--worktree`, `--search`, `--no-alt-screen`.
- `values`: `-c`, `--config`, `--enable`, `--disable`, `-m`, `--model`,
  `--local-provider`, `-p`, `--profile`, `-s`, `--sandbox`, `-C`, `--cd`,
  `--add-dir`, `-a`, `--ask-for-approval`.
- `commands`: `resume` with the flags `--last`, `--all`,
  `--include-non-interactive` and `words` 2; `fork` with the flags `--last`,
  `--all` and `words` 2.
- Left out: `--no-daemon` (the user gave it, and Rusterm would give it again);
  `--remote`, `--remote-auth-token-env`, `--cloud`, `--env`, where the session is
  not on this Mac; `-i`, `--image`, which takes several values.
