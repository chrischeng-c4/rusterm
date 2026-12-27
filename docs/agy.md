# Antigravity CLI (`agy`) tabs

Goal: a tab that runs `agy` is as useful as a tab that runs Claude Code. The owner
agreed to the order of work below on 2026-12-27 (epic #411; the parts are #412 to #416, in the order of the table).

Rusterm stays agnostic about agents. There is no large refactor first: each part
takes the one thing it needs out of the Claude-only code into a form that another
agent can fill in. What an agent cannot do is left out, and its tab behaves as a
plain terminal there.

## Order of work

| Part | What the user gets | Visible |
|---|---|---|
| 1. Resume | An `agy` tab comes back to its conversation after a restart or a closed tab | yes |
| 2. New work | `rusterm wt new --agent agy` | no (command line) |
| 3. State and messages | The state of the tab is reliable, Auto-Ask and messages work | to be decided |
| 4. Inspector | Model and context of the conversation | yes |
| 5. Skills | The skills of Rusterm are there in an `agy` tab | no |

Messages of the Ember bridge to `agy` stay in [ember-bridge.md](ember-bridge.md)
(#106).

## Measured with `agy` 1.6.4 on macOS, 2026-12-27

Each run was an interactive session in a terminal without a window, in an empty
folder, with `--no-server`.

| Question | Result |
|---|---|
| `app` of the OSC 7501 report | `antigravity` |
| States reported | `idle`, `working`, `done`; `blocked` with `kind=permission` at the trust dialog and at a tool permission |
| At the start of a signed-in session | `blocked` with `kind=auth` for about a second |
| Shift+Enter as `CSI 13;2u` | a new line in the box. `agy` turns the keyboard protocol on |
| Conversation of a running session | the process holds `conversations/<id>.db` and `presence/<id>.lock` open, below `~/.gemini/antigravity-cli/` |
| Before the first prompt | there is no conversation id |
| `/clear` | a new id; the open files change with it. No hook runs; the status line command gets the new id |
| `--conversation <id>` | resumes, also from another folder |
| `--conversation` with an unknown id | a warning, and a new conversation |
| One conversation opened twice | the second one warns "Conversation already open" and opens it anyway |
| On `/exit` | prints `agy --conversation=<id>` |
| `--add-dir <folder>` with `.agents/hooks.json` | the hooks load and run for that session only |
| Hook environment | the environment of the tab, and `ANTIGRAVITY_CONVERSATION_ID` |
| `--settings` with `statusLine` and `title` | both commands run. Their input has the model, the context use in percent and the state; no cost field |
| Shell command of the agent | not seen among the descendants of the `agy` process. To be checked again before #106 relies on it |

Not measured: ⌘V of a picture (#301) and of files (#305), skills in an `--add-dir`
folder, whether `--conversation` keeps the model, what files a session with
subagents holds open.

## Decisions

**The conversation id is read from the open files of the `agy` process.** Rusterm
writes nothing to the settings of `agy`, and it works also for an `agy` that the
user typed into a shell tab. Two other ways were not chosen: hooks in the global
`hooks.json` change the user's setup and miss `/clear`; a status line command
given with `--settings` exists only when Rusterm starts `agy`, and it takes the
place of the user's own status line.

This rests on an internal layout of `agy`, which a later version can change. When
no id can be read, the tab keeps the id it had, and a tab without one starts as a
shell, as today.

**Rusterm itself refuses to open one conversation twice**, because `agy` does not.

**Rusterm does not mark a folder as trusted.** A new worktree shows the trust
dialog of `agy`, the tab is shown as waiting, and the user answers it.
