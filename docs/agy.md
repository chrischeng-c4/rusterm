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

### Not measured for the resume (#412)

Left out on 2026-12-28, with `agy` 1.6.4. The resume (part 2 of #412) is designed
so that none of these has to be known:

| Not measured | What the code does because of that |
|---|---|
| Which process holds the lock and the conversation file with a shared server | When it is not clear who holds a lock, nothing is resumed and the tab says so |
| Whether the agent view makes one process hold two locks | With two locks on one process no single id can be read: the id that the tab had is kept. When it cannot be told whether a conversation is open, nothing is resumed and the tab says so |
| How long after `--conversation <id>` the lock is held | When no lock of the id appears after the typed command, nothing is typed again and the id stays |

## Messages: the input box and the state, measured 2026-12-27

`agy` 1.6.4 in a terminal without a window, 100 columns, `--no-server`, an empty
folder that was trusted for this run, seven turns. Every permission was answered
with no.

| Question | Result |
|---|---|
| The box | Two rows of `─` over the full width in one colour, and between them `>` in the first column and the text from the third. Further rows of the text start in the third column. The cursor stands behind the text |
| The empty box | Below the box stands `? for shortcuts`. With a text in the box it does not. The box can show a hint in grey ("Auto mode: …"), with the cursor in front of it |
| A long pasted text | 40 lines: `[Pasted text #1 +40 lines]`. One line of 3000 letters: `[Pasted text #1 3000 chars]`. 10 lines are shown as they are |
| The empty box at 40 columns | `? for shortcuts` still stands below |
| A pasted text that starts with `/`, `!` or `@` | stays text in the box: no menu, no shell mode (no Enter was pressed) |
| A typed `!` | shell mode: the sign is `!`, and below stands `activated bash mode` |
| Ctrl+C with a text in the box | does **not** empty it. `agy` asks for Ctrl+C once more to end |
| Escape, twice | the text of the box stayed |
| Backspace | empties the box |
| A bracketed paste of 26 lines with Chinese, and Enter right behind it | sent once, whole. No pause was needed |
| Several lines typed with `\n`, without a paste, up to 32 bytes, and Enter right behind them | sent once, as several lines |
| A text pasted while `agy` works, without Enter | stays in the box. The empty box has no hint then, and `esc to cancel` below |
| Enter while `agy` works | the text is queued: `▸ … (alt+m to send immediately)`, the box is empty, and `Press up to edit queued messages` stands below. It is handled once, after the turn |
| At a tool permission | `blocked`, `kind=permission`. The box is gone, the cursor is hidden, and `1. Yes, run command` is chosen: an Enter allows |
| At a question of the question tool | `blocked`, `kind=question` |
| After an answer, or a question that was skipped | `idle` or `done` |
| `env` run by the agent | ran without asking in the default agent mode ("auto"), and had `RUSTERM_SESSION_ID` and `RUSTERM_SOCKET` |
| `rusterm msg send` run by the agent | asks for permission |
| `blocked`, `kind=auth` at the start of a signed-in session | seen in one of four starts, for 0.9 s |

An agent in `agy` gets the start text of Rusterm by a [hook](start-hook.md).
With Rusterm 0.9.4 and Rush 0.9.4, typing `agy` in a new integrated tab applies
it automatically. Older Rush versions do not add arguments from
`RUSTERM_AGENT_ARGS`, and already-open tabs keep their original environment. Its
`rusterm msg send` still asks for permission, so the user must allow it once or
configure it in `agy`.

Not measured: a window narrower than 40 columns, a `\r` in a
typed text, Enter on a text that starts with `/`, `!` or `@`, or ends with a
backslash, a paste onto a question, a question that comes up while a message is
queued, the text below the box with a status line of the user or in other modes.

## Seen with `agy` 1.6.5 on macOS (2026-12-30, #512)

Two layouts from issue #512 were not covered by the 1.6.4 measurement above:

- **Background task list below the box.** While one or more commands run in the
  background, `agy` draws the task list (`● [HH:MM:SS] … running`) and a second
  full-width `─` edge below the input box, and appends `N task(s) · /tasks` to
  the footer line (for example
  `? for shortcuts                      auto · … · medium · 1 task(s) · /tasks`).
  `agy` also keeps reporting `working` until the background task ends, even
  after its turn is over, so a queued message waits for the duration of the
  task and is delivered once after it finishes.
- **Box taller than its visible height.** At 80 columns, when a pasted message
  needs more lines than the box shows (seen with about 14 lines), `agy` keeps
  the `>` sign on the first content row and replaces the first line with
  `↑ N more lines` (seen as `↑ 1 more lines` for one hidden line).

More on what reaches the agent, and on hooks:

| Fact | Where it comes from |
|---|---|
| A permission question comes with `Yes` selected | measured |
| A `SessionStart` hook, a `PreInvocation` hook with `injectSteps`, and a rule in `.agents/rules/` with `trigger: always_on`, all below an `--add-dir` folder, reach the agent | measured |
| A skill in `.agents/skills/` of that folder loads | measured |
| Injected text stays in the history of the conversation | documentation |
| Hooks for every session are in `~/.gemini/config/hooks.json` and in `hooks.json` of a plugin below `~/.gemini/config/plugins/`; hooks in `settings.json` are not loaded | documentation |

Rusterm's hook uses `SessionStart` only. It adds no `PreToolUse` hook.

Not measured: ⌘V of a picture (#301) and of files (#305), whether `--conversation` keeps the model, what files a session with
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

**Rusterm starts `agy` with `--no-server`** for `rusterm wt new`, `rusterm tab open --cwd <dir> --agent agy`, and resume. It also puts `--no-server` in `RUSTERM_AGENT_ARGS` with `once_flags: ["--no-server"]`. In a new integrated Rush 0.9.4 tab, typing `agy` adds it automatically via [rush#366](https://github.com/chrischeng-c4/rush/issues/366). Already-open tabs keep their original environment. See [start-hook.md](start-hook.md) and [agent-launch.md](agent-launch.md). Then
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

**Where the id is saved** ([#412](https://github.com/chrischeng-c4/rusterm/issues/412)):
in a field of the tab of its own, `other_agent: {kind, session_id}`, never in the
fields of Claude Code, which an older version types into `claude --resume`. An
older version ignores the field and drops it at its next save, so only this id is
lost. `kind` is a text, so that another agent fits.

**When it is read and forgotten.** The scan looks at the processes on the terminal
of each tab that `rustermd` runs, at its own interval and off the drawing thread.
The `agy` in the foreground counts, and the lock that it holds, or that the
program that it started itself holds. An `agy` that the agent runs comes through a
shell and does not count. The id is taken only while the tab reports
`antigravity`. It is kept while no single id can be read, and while `agy` is
stopped or in the background. It is forgotten when no `agy` has been on the
terminal for 2 seconds, so that a stop, which ends `agy` a moment before its
shell, forgets nothing; and when another `agy` comes to the front that has no
conversation yet. The end of the shell forgets nothing. A tab that got a new
shell keeps its id until an `agy` is seen there (`waits` in the field). An
`agy` without a conversation that reports there was started by the person: the
id of the tab goes then, so that nothing resumes it later. A stopped `agy` that
a second one had replaced has its id again when that one has ended. A shape of
the field that a later version writes is left out, and the file loads.

A limit: which process an id was read from is known only to the window that read
it. After a restart of the window, another `agy` without a conversation that was
started meanwhile leaves the old id until it has one.

**The resume** ([#412](https://github.com/chrischeng-c4/rusterm/issues/412)). A
tab whose new shell waits for a conversation types
`agy --no-server --conversation <id>` into it, by the rules of the resume of
Claude Code: when the tab is first shown, at the start of the window when it is
pinned, and when a closed tab is reopened; only while the user has typed nothing
there. It does so only when:

- `agy` has the conversation (`conversations/<id>.db`). Else the tab says that it
  no longer has it, and stays a shell.
- No process holds `presence/<id>.lock`. A lock that is left behind is held by
  nothing. When a process holds it, or that cannot be told, the tab says so.
- No other tab has the conversation, or was just given it.

While such a tab starts, its first look says "Its saved agy conversation is
resumed." below "Starting this tab…", and it takes no keys. When both Claude Code
and `agy` were in the tab, neither line is shown until it is known which of the
two is resumed.

The notices are those of the [approved design](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Next-agy-notices).
"Resume" of the notice that could not check types the command all the same: the
user has read that it could not be told. When both Claude Code and `agy` were in
a tab, the one whose conversation was written last is resumed and the other waits
in the tab; Claude Code comes first when the times cannot be read. After the
command is typed the id is kept until `agy` is seen with its lock, also when it
ends before, and nothing is typed again. That holds for a window that starts
again too: the tab keeps that the command was typed. What was seen of the tab
before the command does not count, and for 30 seconds after it no `agy` on the
terminal is no end of one, as long as none was there.

A window that attaches to a shell that ran on says why an `agy` tab waits, with
the same notices; it types nothing by itself. A tab whose typed command showed no
`agy` in those 30 seconds says it then, and so does a tab whose `agy` came without
a lock, at its end. The check reads files and processes, so
it runs off the thread that draws, and the notice comes with its answer.

Two tabs in which one `agy` conversation runs say so, as for Claude Code
([restart-window.md](restart-window.md#a-conversation-in-two-tabs-291)).

Limits: a window that ends between the new shell of a tab and the command types
nothing into that shell by itself later, and the id stays. An `agy` that the typed
command starts only after those 30 seconds is taken for one that the person
started: the id of the tab goes when it reports without its lock, and it is lost
if that `agy` ends before the lock. Two installations
(Rusterm and Rusterm Preview) that check the same conversation before either
`agy` holds its lock can both type the command. When the conversation of `agy`
was used last and cannot be resumed, the conversation of Claude Code is not
resumed in its place.

**Before a stop** ([#412](https://github.com/chrischeng-c4/rusterm/issues/412)).
The question of "Stop all", of a restart that ends tabs and of "Stop all and
update" names the running `agy` tabs whose conversation will not come back, and
`rusterm update` lists the same ones. An `agy` with no conversation yet has
nothing to lose and is not named: that is known only when it holds no lock and was
started with `--no-server`, so one that was typed without it is named also when
nothing was sent. The count of the tabs that resume says how many are `agy`; a tab
with a conversation of both counts as the one that the resume takes. The window of
a new build that meets an older `rustermd` looks at each terminal once and reads
the ids from the saved file.

An `agy` that is stopped or in the background, in a tab that shows a shell, is
named too when the tab keeps no id of it. A conversation that two tabs have is
counted once.

Limits: a first prompt that is sent just before the stop is confirmed, and a typed
`agy --no-server -c` before its lock shows, can be taken for an `agy` with no
conversation. An id whose `conversations/<id>.db` is gone is still counted as saved. As
for Claude Code, the question of a restart names also the tabs that do not end.

**Rusterm itself will refuse to open one conversation twice**, because `agy` does
not.

**Rusterm does not mark a folder as trusted.** A new worktree shows the trust
dialog of `agy`, the tab is shown as waiting, and the user answers it.

## The sandbox and the Rush shell

The macOS sandbox of `agy` 1.6.x denies reading `~/Library/Application Support`
by default, unless a rule of the user allows it. Up to Rusterm 0.9.2 the shims
of the Rush shell were there, so no command ran. Rusterm 0.9.3 moved them to
`~/.<channel>/rush` ([rush-runtime.md](rush-runtime.md),
[#456](https://github.com/chrischeng-c4/rusterm/issues/456)), **but moving the
folder was not enough**: measured on 2026-12-30 with `agy` 1.6.5
(`--no-server --sandbox -p`, Rusterm 0.9.4, Rush 0.9.4), the sandbox still
refuses to execute the shims from `~/.<channel>/rush` without read rules for
both the shim folder and the `rush` binary folder behind it.

When Rusterm starts `agy` through `wt exec` (`rusterm wt new --agent agy` or
`rusterm tab open --agent agy`), it reads only the CLI's
`~/.gemini/antigravity-cli/settings.json`, without writing anything to it.
Shared rules and project rules of `agy` are not read, and their effect on the
sandbox has not been measured.

- If `permissions.allow` allows reading both the shim folder and the real `rush`
  folder behind the symlinks (with no matching `deny` or `ask` `read_file` rule),
  or if the sandbox is surely off (`enableTerminalSandbox: false`, `agentMode`
  present and not `"auto"`, and neither `--sandbox` nor `--mode` on the command
  line), Rusterm keeps Rush on `PATH`.
- Otherwise (including when `--settings` is passed, or the settings file is
  missing, unreadable, invalid, or too large), Rusterm leaves the Rush shim
  folder out of `PATH` (and resets `SHELL` only if it points into the shim
  folder) for that single `agy` process. `agy` then falls back to `/bin/zsh`
  inside its sandbox.

**What is lost without the two rules:** commands of `agy` do not go through
Rush, so Rush's deletion guard and short output do not apply there. To keep
`agy` going through Rush with its sandbox on, add both rules to
`permissions.allow` in `~/.gemini/antigravity-cli/settings.json` (example with
a made-up home folder):

```json
"read_file(/Users/alice/.rusterm/rush/shims)",
"read_file(/Users/alice/.rusterm/rush/bin)"
```

Inside the sandbox of `agy`, `git` in a worktree, `gh`, `rusterm` and builds
that download fail. The start text for `agy` ([start-hook.md](start-hook.md))
tells the agent to run them outside of the sandbox from the start, in their
plain form, and never to go around a refused permission.

**An open `agy` tab keeps the settings of its start.** Restart the tab to pick
up newly added rules or a new shim folder. An `agy` typed directly by the user
or resumed in a shell is not covered yet (that belongs to a separate change in
Rush).

**An `agy` tab that was opened before the update has to be opened again.** Its
environment names the old folder.
The folder is chosen by `rustermd`: while the one from before the update runs
(“Restart Rusterm” replaces only the window), new tabs get the old folder too.
Quit with “Stop all” once.

## Sign-in report at the start

Issue [#414](https://github.com/chrischeng-c4/rusterm/issues/414). A signed-in
`agy` reports `blocked` with `kind=auth` for about a second when it starts. So for
`agy` this report raises no notification at once. When the tab still waits to
sign in 5 seconds later, it does, unless the user looks at the tab then. Another
report in the meantime takes its place: a permission question notifies at once,
also within the 5 seconds. The tab is shown as waiting all along, as before.
Claude Code and Codex notify at once, as before.
