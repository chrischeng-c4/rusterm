# Codex CLI (`codex`) tabs

Goal: a tab that runs `codex` is as useful as a tab that runs Claude Code. The
owner agreed to the order of work below on 2026-12-27 (epic
[#439](https://github.com/chrischeng-c4/rusterm/issues/439)).

Rusterm stays agnostic about agents. What `codex` and `agy` can share is built
once ([agy.md](agy.md), [agent-launch.md](agent-launch.md)).

## Order of work

Each part is useful alone. `#428` and `#422` are in `main`.

| Part | What the user gets |
|---|---|
| 1. New work ([#440](https://github.com/chrischeng-c4/rusterm/issues/440)) and existing directory ([#494](https://github.com/chrischeng-c4/rusterm/issues/494)) | Shipped (`src/new_work.rs`). `rusterm wt new --agent codex` and `rusterm tab open --cwd <dir> --agent codex`. See [agent-launch.md](agent-launch.md) and [new-work.md](new-work.md#codex) |
| 2. Typed `codex` ([#441](https://github.com/chrischeng-c4/rusterm/issues/441), [rush#366](https://github.com/chrischeng-c4/rush/issues/366)) | Typing `codex` in a new integrated Rush tab (paired `v0.9.5` in `rush.pair`) adds `--no-daemon` so it skips the shared server (`src/start_hook.rs`). Already-open tabs keep their original environment |
| 3. State and messages ([#442](https://github.com/chrischeng-c4/rusterm/issues/442), after [#438](https://github.com/chrischeng-c4/rusterm/issues/438)) | Shipped (`src/deliver_codex.rs`). Messages between tabs work |
| 4. Resume ([#443](https://github.com/chrischeng-c4/rusterm/issues/443), with [#412](https://github.com/chrischeng-c4/rusterm/issues/412)) | A tab comes back to its conversation (not implemented yet) |
| 5. Start text and skills ([#444](https://github.com/chrischeng-c4/rusterm/issues/444), [rush#366](https://github.com/chrischeng-c4/rush/issues/366)) | Shipped for `wt new`, `tab open --cwd <dir> --agent codex`, and typed `codex` in a new integrated Rush tab (`rush.pair` `v0.9.5`, `src/start_hook.rs`, `src/new_work.rs`) |

Nothing here has a new screen. If a part gets one, it goes to Folio (**Rusterm Design**) first (see [design-versions.md](design-versions.md)).

Messages (#442) use the shared way of typing of
[#438](https://github.com/chrischeng-c4/rusterm/issues/438)
([message-and-draft.md](message-and-draft.md#codex)). What it has to know of
Codex is measured [below](#messages-the-input-box-measured-2026-12-27).

## The shared server

`codex` starts a server in the background (`app-server`, one for each
`CODEX_HOME`) and its tabs use it. Hooks and the shell commands of the model then
run in the server, **with the environment of the tab that started it**. In a
measurement, the second tab got the `RUSTERM_SESSION_ID` of the first one, so
`rusterm` in that tab would act as another tab. Upstream report:
[openai/codex#64518](https://github.com/openai/codex/issues/64518).

With `--no-daemon` a tab gets its own environment, also while the server runs.

Decided by the owner on 2026-12-27: Rusterm starts `codex` with `--no-daemon`,
also for a typed `codex` in a tab. Settings of the user do not change.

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

## Messages: the input box, measured 2026-12-27

`codex` 0.180.0 in a terminal without a window, `--no-daemon`, a temporary `HOME`
and `CODEX_HOME`, a stand-in model on the same Mac and no network beside it.
100 columns and 30 rows where nothing else is said. The screens were read with
the terminal emulator of Rusterm.

| Question | Result |
|---|---|
| Screen | the alternate screen, bracketed paste on, the cursor shown while the box takes keys |
| The box, when the terminal answers the colour queries (Rusterm does) | rows with a background colour: one blank row, the text, one blank row. `›` in bold in the first column of the first row of text, the text from the third column. Further rows start in the third column. Below it the rows of the status line, without that colour |
| The same, when the terminal does not answer | a row of `─` over the full width above and below the text, in the place of the colour |
| The empty box | the placeholder "Ask Codex to do anything" in dim, the cursor in the third column |
| A tall text | the box shows its end; `↑` in dim at the end of the first row, which still starts with `›`. `↓` when the cursor is moved up |
| A long paste | more than 1000 letters, whatever the number of lines: `[Pasted Content 1001 chars]`, the number of letters (Chinese counts as one each, a line end too). 1000 letters and fewer are shown as they are |
| A narrow window | at 20 columns the mark stands on two rows |
| A menu (`/`, `@`, `$`) | stands above the box; the box keeps its text and the cursor |
| A question, the model list, the status page | the cursor is hidden. The chosen line of a question starts with `›` too |
| `Ctrl+R` | the box stays, the cursor is in the search line below it |
| A message that was sent | stands in the history as `›` in bold and dim |
| `!` typed, or a paste that starts with `!` | shell mode: `!` in the place of `›`, "Shell mode" below. **Enter runs the command**, without asking |
| A paste that starts with blanks or a new line and then `!` or `/` | sent to the model as text |
| A paste of more than 1000 letters that starts with `!` or `/` | sent to the model as text |
| A paste of `/status`, alone, with a blank behind it, or with a second line, Enter | the command runs; a second line is lost |
| A paste of `/status and more words` or `/tmp/made/up is broken`, Enter | sent as text |
| A paste of `/model is broken` or `/zzz`, Enter | an error, nothing is sent |
| A paste of `/st`, Enter | `/status` runs; `/st ` with a blank is "Unrecognized command" |
| Blanks and new lines at both ends of what is sent | removed, also for more than 1000 letters |
| A paste that ends in `@name` or `$name` with a match, Enter | the name is completed, **nothing is sent** |
| The same with a blank at the end | sent; no menu is open |
| Below the menu of `@` and `$` | "enter/tab insert · esc close" and "enter insert · esc close". The menu of `/` has no such row |
| `@name` or `$name` in the middle, the cursor at the end | no menu, sent |
| Exit of `codex` | it reports `state=clear` |
| Enter while it works | sent to the model at once |
| Tab while it works | "Queued follow-up inputs", the box is empty |
| Ctrl+C in an empty box | `codex` ends |
| Before the first report | for about 2 s the screen shows a box with a cursor, and no report. In a git folder that is not trusted the question about trust comes after that, with `blocked` |
| The process in front | `codex`, the leader of its process group (the Homebrew cask, a native binary) |

Not measured: an install with npm. Its `codex` is a script for `node`, which
starts the native binary as a child (read in the source of the project, not
tried), so Rusterm also looks for `codex` in the group of a `node` in front. Not
measured either: a question of the question tool, a paste onto a question, a
question that comes up while a text is queued, the overlays of `Ctrl+T` and a
user's own status line or key bindings, a window below 20 columns, and a real
model.

### What a message to `codex` gets

- **Never a command of the shell.** The shell mode of `codex` asks for no
  approval. A message whose first letter is `!` gets a blank in front. Before
  Enter the box must not be in shell mode. This differs from Claude Code, where a
  message that starts with `!` is meant to run as a command
  ([message-and-draft.md](message-and-draft.md)).
- **A command with `/` stays a command**, as in Claude Code: `tab send /status`
  runs it. Only `!` is made into text. Such a text with more lines is not typed,
  because `codex` would run the first line and drop the others.
- **A blank at the end**, for the menus of `@` and `$`. Before Enter no menu may
  be open.
- **Not before the first report of this run.** The screen shows a box before
  that, which proves nothing. A report that another job of the tab has sent does
  not count, and neither does a result whose job `rustermd` does not say
  ([message-and-draft.md](message-and-draft.md#a-report-of-an-earlier-run)).

## Hooks

Decided by the owner on 2026-12-27, for Claude Code, `agy` and Codex together:
the start hook is brought in when the agent starts, and Rusterm writes to no
settings of an agent ([#422](https://github.com/chrischeng-c4/rusterm/issues/422)).
For Codex this is `--no-daemon` with `-c 'hooks.SessionStart=[…]'`,
emitted via `RUSTERM_AGENT_ARGS` in `src/start_hook.rs` and consumed by
`wt exec` (`src/new_work.rs`) and Rush.

- Codex asks the user once to approve the hook and writes that to `config.toml`
  of `CODEX_HOME`. The user presses it. Rusterm never skips it, neither with
  `trusted_hash` nor with `--dangerously-bypass-hook-trust`.
- The approval covers the definition of the hook, not the contents of the script.
  So the command string does not change after it is released, and what changes
  goes into the script.
- Measured: the text of `additionalContext` reaches the model, no `hooks.json` is
  made, hooks of the user run beside it, a changed command asks again.
- A `codex` started by its full path or from another shell gets no start text,
  and no `--no-daemon` either: on the shared server it can get the environment of
  another tab.

### Risk: `-c` is deprecated

The help of 0.180.0 marks `-c` as deprecated. If Codex removes it, `codex` in a
tab may fail to start, or start without the hook.

- How it is noticed (proposed, not built): at a new version of Codex, repeat the
  two checks "it starts with these arguments" and "the start text reaches the
  model". In use, a tab that reports a turn while the hook never ran is the sign.
- The way back: start `codex` with `--no-daemon` only, without start text.
  Writing `hooks.json` instead would change the decision above and needs the
  owner.

### Known limit (inferred from the source, not measured)

The approval of a hook that comes with `-c` is keyed on its place, not on the
program that passed it. Another program that also passes a `SessionStart` hook
with `-c` uses the same key, so the two would replace each other's approval.

## Other facts

From the help and the source of 0.180.0, not measured:

- There is no start parameter for a skills folder. Skills are found in
  `.agents/skills` of the project, `~/.agents/skills` and `CODEX_HOME`, and in
  plugins.
- The interactive command has `--model` and no `--effort`; the setting is
  `model_reasoning_effort`. Rusterm accepts `--effort <level>` and passes
  `-c model_reasoning_effort=<level>` after validating against the catalog
  ([agent-catalog.md](agent-catalog.md#codex-persistent-measurement)).
- `codex queue` can add a message to a conversation from outside. It is not used
  here.

## Background terminal and goals (measured with `codex` 0.180.0 on macOS, 2027-01-01, #567)

Interactive runs used `codex-cli 0.180.0` with `--no-daemon --model gpt-6-luna -c model_reasoning_effort=low` in a pseudo-terminal (`120×36`) wrapped in `caffeinate -i`, with the same cleaned environment described in [agy.md](agy.md#background-work-and-the-end-of-a-turn-measured-with-agy-167-on-macos-2027-01-01-567) (no hooks needed). Follow-up messages used bracketed paste, a 0.6 s pause, and Enter. No run slept.

| Item | Run | Result (`codex-cli 0.180.0`, `gpt-6-luna`, `low`, 2027-01-01) |
| --- | --- | --- |
| M7 (background terminal) | X1 | After starting a 50 s background script, Codex reports OSC 7501 `done` while showing `1 background terminal running · /ps to view · /stop to close`. A message sent 15 s later transitions `working` → `done` in ~1.2 s and renders `• PAPAYA` while the background terminal still runs. When the script ends, the status line disappears with no wake-up turn. |
| M7 (active goal) | X2 (+ 1 retry) | **Not measured.** Although `codex features list` shows `goals` and `defer_goal_tools` enabled (`stable`, `true`), the model replied `NO_GOAL_TOOL` even after a revised prompt explicitly requesting its goals tool. No user settings were changed. |

## Read-only interactive mode (#515)

Measured with `codex-cli` 0.180.0 (`gpt-6-luna`, `low`) on 2027-01-02; full table and method are in [agents.md](agents.md).

- `--no-daemon --sandbox read-only --ask-for-approval never` blocks edits, shell writes, `python3` writes, and `git commit` with 0 prompts, and allows local file and `git` inspection. It blocks outbound network (`gh pr diff`/`checks`) and Unix socket connections (`PermissionError`), so it cannot report through a Unix socket.
- `--ask-for-approval on-request` adds a prompt with an "always allow" choice (`2. Yes, and don't ask again for these files (a)`), which was **not chosen** during measurement (the run stopped at the prompt; ending read-only protection if chosen is inferred from the prompt wording, not measured).
- Allowed rules in `rusterm.rules` run outside the sandbox ([setup-permission.md](setup-permission.md#known-limits-printed-in-command-output)), so Codex is not reliable for read-only work when `rusterm setup permission` is active (not measured live here because no rules file exists on the measured Mac). No CLI flag ignores `$CODEX_HOME/rules/*.rules` for one interactive start (`codex execpolicy check` confirms `prefix_rule(pattern = ["git"], decision = "allow")` matches `git commit`).
- **Reporting through MCP (A10):** passing a stdio MCP server via `-c mcp_servers.<name>...` with `enabled_tools=["report"]` and `tools.report.approval_mode="approve"` delivers the report with 0 prompts under `--sandbox read-only --ask-for-approval never`, hides other tools on that server, and keeps A1–A4 blocked. Without `tools.report.approval_mode="approve"`, Codex refuses with `MCP tool call requires approval, but approval policy is never`. Resuming without those `-c` options removes the MCP server tool.
