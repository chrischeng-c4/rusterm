# Codex CLI (`codex`) tabs

Goal: a tab that runs `codex` is as useful as a tab that runs Claude Code. The
owner agreed to the order of work below on 2026-12-27 (epic
[#439](https://github.com/chrischeng-c4/rusterm/issues/439)).

Rusterm stays agnostic about agents. What `codex` and `agy` can share is built
once ([agy.md](agy.md)).

## Order of work

Each part is useful alone. Code starts after
[#428](https://github.com/chrischeng-c4/rusterm/pull/428) and
[#422](https://github.com/chrischeng-c4/rusterm/issues/422) are in `main`.

| Part | What the user gets |
|---|---|
| 1. New work ([#440](https://github.com/chrischeng-c4/rusterm/issues/440)) | `rusterm wt new --agent codex` |
| 2. Typed `codex` ([#441](https://github.com/chrischeng-c4/rusterm/issues/441)) | A `codex` that the user types runs without the shared server |
| 3. State and messages ([#442](https://github.com/chrischeng-c4/rusterm/issues/442), after [#438](https://github.com/chrischeng-c4/rusterm/issues/438)) | Messages between tabs work |
| 4. Resume ([#443](https://github.com/chrischeng-c4/rusterm/issues/443), with [#412](https://github.com/chrischeng-c4/rusterm/issues/412)) | A tab comes back to its conversation |
| 5. Start text and skills ([#444](https://github.com/chrischeng-c4/rusterm/issues/444), after #422) | Codex knows that it runs in Rusterm |

Nothing here has a new screen. If a part gets one, it goes to Claude Design first.

## The shared server

`codex` starts a server in the background (`app-server`, one for each
`CODEX_HOME`) and its tabs use it. Hooks and the shell commands of the model then
run in the server, **with the environment of the tab that started it**. In a
measurement, the second tab got the `RUSTERM_SESSION_ID` of the first one, so
`rusterm` in that tab would act as another tab. Upstream report:
[openai/codex#64518](https://github.com/openai/codex/issues/64518).

With `--no-daemon` a tab gets its own environment, also while the server runs.

Decided by the owner on 2026-12-27: Rusterm starts `codex` with `--no-daemon`,
and for a typed `codex` it adds it through a command of its own that only tabs
see. Settings of the user do not change.

## Measured with `codex` 0.180.0 on macOS, 2026-12-27

Each run was in a terminal without a window, with a temporary `HOME` and
`CODEX_HOME`, an empty folder and a stand-in model on the same Mac. No sign-in and
no real model.

| Question | Result |
|---|---|
| Environment of hooks and shell commands, shared server | that of the first tab, also in the second |
| The same with `--no-daemon` | that of the tab |
| Reports (OSC 7501, `app=codex`) | `idle`, `working`, `done`; `blocked` with `kind=permission` at the folder trust, the hook review and a command approval |
| Command approval | "Yes, proceed" is selected: Enter approves |
| Text and Enter in one write | not submitted; Enter became a new line |
| Bracketed paste of several lines, then Enter by itself | one message |
| A paste that ends in `\`, then Enter | sent as it is |
| A message sent while working | delivered as the next request. Once in three tries Enter did not submit; the cause is not known |
| Ctrl+C in an empty box | `codex` ends |
| Conversation of a tab with `--no-daemon` | the process holds `sessions/…/rollout-…-<id>.jsonl` and `thread-writer-locks/<id>.lock` open, after the first turn, or at once on resume |
| The same on the shared server | the process of the tab holds neither |
| The lock file | held (`flock`) while it runs; after `kill -9` the file stays and is free |
| `codex resume <id> --no-daemon` | resumes |
| First run of hooks | at the first turn, not at the start |

## Hooks

A hook runs only after the user approves it in Codex. The approval is kept in
`config.toml` of `CODEX_HOME`, and it covers the definition of the hook, not the
contents of the script: a changed script keeps it, a changed command asks again.
Text that a `SessionStart` hook returns as `additionalContext` reaches the model.

There are two ways to bring a hook in. Both were measured, except `hooks.json`
together with a change of the command.

| | `hooks.json` in `CODEX_HOME` | `-c 'hooks.SessionStart=[…]'` at the start |
|---|---|---|
| Files that Rusterm writes | `hooks.json` | none |
| Approval of the user | once | once, also written to `config.toml` |
| Also in a `codex` outside Rusterm | yes (the script does nothing there) | no |
| The user's own hooks | stay, if Rusterm merges into the file | run beside it |

The help of 0.180.0 marks `-c` as deprecated. From the source, not measured: the
approval of a hook that comes with `-c` is keyed on its place, not on the program
that passed it, so two programs that both pass a `SessionStart` hook would replace
each other's approval.

The owner chose `hooks.json` on 2026-12-27, before `-c` was measured. The choice
between the two is open again.

## Other facts

From the help and the source of 0.180.0, not measured:

- There is no start parameter for a skills folder. Skills are found in
  `.agents/skills` of the project, `~/.agents/skills` and `CODEX_HOME`, and in
  plugins.
- The interactive command has `--model` and no `--effort`; the setting is
  `model_reasoning_effort`.
- `codex queue` can add a message to a conversation from outside. It is not used
  here.
