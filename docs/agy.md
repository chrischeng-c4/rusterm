# Antigravity CLI (`agy`) tabs

Goal: a tab that runs `agy` is as useful as a tab that runs Claude Code. The owner
agreed to the order of work below on 2026-12-27 (epic
[#411](https://github.com/chrischeng-c4/rusterm/issues/411); the parts are #412 to #416, in the order of the table).

Rusterm stays agnostic about agents. There is no large refactor first: each part
takes the one thing it needs out of the Claude-only code into a form that another
agent can fill in. What an agent cannot do is left out, and its tab behaves as a
plain terminal there.

## Order of work

Decided by the owner on 2026-12-27: the messages of part 3 (#414) are built now,
so that agents of different kinds can write to each other through
`rusterm msg send`. Part 1 (#412) changes the same files as the fixes of
[#376](https://github.com/chrischeng-c4/rusterm/issues/376), [#125](https://github.com/chrischeng-c4/rusterm/issues/125), [#289](https://github.com/chrischeng-c4/rusterm/issues/289), [#281](https://github.com/chrischeng-c4/rusterm/issues/281), so its code starts when they are merged.
Parts 4 and 5 follow.

| Part | What the user gets | Visible |
|---|---|---|
| 1. Resume | An `agy` tab comes back to its conversation after a restart or a closed tab | yes |
| 2. New work | `rusterm wt new --agent agy` | no (command line) |
| 3. State and messages | The state of the tab is reliable and messages work | to be decided |
| 4. Inspector | Model and context of the conversation | yes |
| 5. Skills | The skills of Rusterm are there in an `agy` tab | no |

Auto-Ask is not in this: see [#414](https://github.com/chrischeng-c4/rusterm/issues/414).

Messages of the Ember bridge to `agy` stay in [ember-bridge.md](ember-bridge.md)
([#106](https://github.com/chrischeng-c4/rusterm/issues/106)).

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
| A turn with one subagent | the process held one presence lock all along (one run, sampled every second) |
| Shell command of the agent | not seen among the descendants of the `agy` process. To be checked again before #106 relies on it |

Not measured: ⌘V of a picture (#301) and of files (#305), skills in an `--add-dir`
folder, whether `--conversation` keeps the model, what files a session with
the agent view holds open.

**Not measured: the shared server** (`agy` 1.6.0 and later). Every run above had
`--no-server`. A shared server is off unless the user turns it on (`Shared Server`
in `/config`, `--server`, `agy agentview`; read in the documentation). With it,
which process holds the conversation files, which environment the agent's commands
get, and whether work goes on after the tab is closed are all unknown.

A risk to measure first: Codex 0.180.0 with its shared daemon gave the hooks and
commands of a second tab the `RUSTERM_SESSION_ID` of the first one. If the server
of `agy` does the same, `rusterm inside` and the hook of #422 name the wrong tab
there.

## Decisions

**Rusterm starts `agy` with `--no-server`**, for new work and for a resume. Then
the session is the process of the tab, which is the case that was measured.

**Rusterm's hook is given at start** (#422, decided by the owner on 2026-12-27,
for Claude Code, `agy` and Codex alike): for `agy` it is in a folder of Rusterm
that is added with `--add-dir`. Nothing is written below `~/.gemini`. An `agy`
that is started around Rush gets no text.

**The conversation id is read from the open files of the `agy` process.** Rusterm
writes nothing to the settings of `agy`. For an `agy` that runs without a shared
server this also works when the user typed it into a shell tab. With a shared
server it is not promised: when no id can be read, the tab is not resumed.

Two other ways were not chosen for the id: hooks in the global `hooks.json` change
the user's setup and miss `/clear`; a status line command given with `--settings`
exists only when Rusterm starts `agy`.

The Inspector (#415) does need such a status line command, because the model and
the context use are nowhere else. It is given only to an `agy` that Rusterm
starts, and it must still show the line that the user has set up.

This rests on an internal layout of `agy`, which a later version can change. The
id is kept while `agy` runs and cannot be read; it is forgotten when `agy` ends, as
for Claude Code. A closed tab keeps it, to be reopened.

**Rusterm itself will refuse to open one conversation twice**, because `agy` does
not.

**Rusterm does not mark a folder as trusted.** A new worktree shows the trust
dialog of `agy`, the tab is shown as waiting, and the user answers it.
