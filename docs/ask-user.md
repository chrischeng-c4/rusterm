# A question of an agent in the window

Issue [#466](https://github.com/chrischeng-c4/rusterm/issues/466). An agent asks the user a question of choices, Rusterm shows it in the Tab Inspector's `Questions` section (see [inspector-questions.md](inspector-questions.md), #501, #539, `src/inspector.rs`), and the answer goes back as the result of the call. Nothing is ever typed into the terminal.

The window keeps a question by the number of the terminal that asked (`session_id`), and names that terminal. Every way in is the same request, so a later one (a hook, #469) needs no MCP.

It is for choices only. It never asks for a permission of an agent, and an answer here never counts as one: the text of the tool says so.

## The two ways in

| Way | For |
|---|---|
| MCP tool `rusterm_ask_user` (optional `to`) | an agent |
| `rusterm ask [--timeout SECONDS] [--to <tab>]`, JSON on stdin, JSON on stdout | a shell, a script and, later, the hooks of [#469](https://github.com/chrischeng-c4/rusterm/issues/469) |

Both send the same request, `ask.user`, over the control socket, and both wait for the answer.

The tab is the one that the caller runs in, told by the environment of the tab, as for the other commands ([control-plane.md](control-plane.md#profile-scope)). When the workspace has a live console tab, questions route there automatically; otherwise they stay in the caller's tab. An explicit `--to <tab>` or `to` is accepted only for that same workspace's live console ([question-forwarding.md](question-forwarding.md)). A program outside a Rusterm tab gets an error. As with every command, a program of the same user that sets these variables itself is taken at its word.

With `RUSTERM_AGENT_CONTEXT=0`, which a tab gets when the integration is switched off, the MCP server does not offer the tool. The command stays.

## The question

```json
{"questions": [{
  "name": "Login",
  "question": "Which sign-in should the app support?",
  "multiple": false,
  "options": [
    {"label": "Google", "description": "No passwords to keep.", "recommended": true},
    {"label": "Email", "description": "Needs a way to reset a password."}
  ]
}]}
```

| Field | Rule |
|---|---|
| `questions` | 1 to 4 |
| `name` | 1 to 20 characters, no two equal. It names the question at the top of the panel and in the answer |
| `question` | 1 to 300 characters; 600 from [the hook](#the-question-tool-of-claude-code) |
| `multiple` | optional, `false`: one choice. `true`: one or several |
| `options` | 2 to 4 |
| `label` | 1 to 60 characters, no two equal in one question |
| `description` | optional, up to 200 characters; 300 from the hook |
| `recommended` | optional, `true` for at most one option of a question |

An own answer is always offered. It takes the place of a single choice and is added to several ones. It has up to 2000 characters.

A question is data that somebody else wrote, so a request that breaks a rule is refused as a whole. The error says which field and why, so that the agent can correct it. In `question` and `description` a line break, a tab, U+2028 and U+2029 become a blank, because agents write them often. Refused are: a text of blanks only, any other control character (in `name` and `label` also a line break and a tab), a character that turns the direction of the text (U+202A to U+202E, U+2066 to U+2069), more than 8 characters of no width in a row, and a field that is not in the table. Labels and names are compared without blanks at their ends. The panel wraps the question, the choices and the own answer; the names of several questions in a line of their own and each answer in "Answered: …" are one line, cut with "…". It is at most half as high as what it shares with the terminal, 60 % in a window lower than 700 px, and it leaves 6 rows of the terminal in a window of 900×600 or larger (what is above the terminal is a fixed guess: a notice whose text wraps beside an open Inspector leaves fewer, and in a very low window the panel keeps 150 px): the question and its choices scroll, the header with Close and the line with the button stay. The choice that has the keyboard is scrolled into view.

No text of a question or of an answer is written to a log or a file. That is also why the notification does not quote the question.

## What the caller gets

With an answer, one entry for each question, in the order asked:

```json
{"result": "answered", "answers": [{"name": "Login", "chosen": ["Google"], "own": null}]}
```

`chosen` holds labels, in the order of the options. It is empty when an own answer took the place of a single choice.

Without one, `{"result": "not_answered", "reason": "…"}`:

| `reason` | What happened |
|---|---|
| `stopped` | The user confirmed closing the question (replaces `dismissed`; includes a `next` instruction telling the agent to end its turn and wait) |
| `timeout` | The time of `--timeout` was over |
| `tab_closed` | The tab was closed, or its program ended |

To ask for clarification before choosing, the user can send **Ask the agent first**:

```json
{"result": "asked_back", "message": "What do you mean by compact?", "next": "The user has not decided yet. Answer this in a few sentences, then ask again with the same tool. This is no answer and no approval."}
```

On a call with several questions, `asked_back` includes one extra field, `"name"`, naming the question that was on screen (omitted for a single-question call). What the user had picked in other questions is not sent.

For `stopped`, the exact result text is:

```json
{"result": "not_answered", "reason": "stopped", "next": "The user closed the question and wants you to stop. Do not decide by yourself, do not go on with other work, do not ask the question again (not even in plain text), and do not list or offer the options again. Reply with one short sentence saying you stopped and are waiting for the next message, then end your turn."}
```

Note for existing callers and scripts: **only** closing via ✕ changed (`"reason": "stopped"` with `next`, replacing `"reason": "dismissed"`). Answering, `timeout`, `tab_closed` and every error keep the exact same bytes as before.

All of these are results: `rusterm ask` ends with 0, and the MCP tool has `isError: false`. Neither `asked_back` nor `not_answered` is an answer or an approval.

With an error, `rusterm ask` ends with 1, the text is on stderr, and the MCP tool has `isError: true`. Nothing is shown in the window then, or it is gone, and the agent asks in its own way.

| Case | When |
|---|---|
| Not called from a Rusterm tab, or from a tab of another instance | at once |
| The window does not know the tab, or it is the temporary tab of `rusterm tty` | at once |
| The window is not running | at once |
| The window is older than this command and does not know `ask.user` | at once |
| The question breaks a rule | at once |
| The tab already has 4 calls that wait, or the window has 64 | at once |
| `--to` / `to` does not name the caller's same-workspace live console | at once |
| A private sign-in is in progress | at once |
| The window does not take the question in 15 seconds (45 for the MCP tool) | then; it is not shown later |
| The window ends or is restarted while the question waits | at once |

`rustermd` has no part in a question, so an older one changes nothing. It only hears which tabs have a panel, so that Auto-Ask leaves them alone ([auto-nudge.md](auto-nudge.md)). A tab whose environment does not say which tab it is gets the first case.

## When the question goes away

The window keeps a question only while its caller is connected. It goes away when the caller ends or closes the connection, when the MCP client cancels the call (`notifications/cancelled`) or closes the server's input, when `--timeout` is over, when the tab is closed and when the program of the tab ends. An agent that starts anew ends its MCP server or its command with it, so this covers it too.

When the caller left, the tab says "The agent no longer waits for an answer. Nothing was sent.", with "Copy the question", until the user closes the notice; when a second question goes too, the one notice copies both texts (at most 4, the newest). A next question, and the answer to it, are shown below the notice.

Restarting Rusterm replaces the window, so a question that waits is lost there, and its caller gets an error at once. Questions are not saved.

## In the window

All three agents use Folio as the standard home for UI design. On 2026-12-29 the owner approved the updated question flow in Folio project **Rusterm Design** as `design-rusterm-ask-flow-466` v1 and workspace console forwarding as `design-rusterm-ask-forward-499` v1, and placement later moved into the Tab Inspector under `design-rusterm-ask-inspector-501` v1 (#501, [inspector-questions.md](inspector-questions.md)). In this flow options stack in one column, a single choice moves on by itself, and the left and right arrows switch questions. The earlier Claude Design artboards `Next-question-*` on the page "Current: Telemetry and agents" of [Rusterm Design](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy) remain as historical reference only.

- One place only: in the `Questions` section of the Tab Inspector for the tab that asked, or for the workspace's live console tab when one is configured ([inspector-questions.md](inspector-questions.md), [question-forwarding.md](question-forwarding.md), `src/inspector.rs`). The Inspector shows only the state of its own tab, never a list.
- Several calls of one tab are shown one after the other, the oldest first.
- While a tab has a question, it counts as waiting: in the sidebar, on the tab, in the count at the top, in `tab list` and `tab status`, and for ⌘J. Afterwards it shows again what its program reports.
- A tab that is not shown, or a window that is not in front, gets the notification "needs an answer" when the tab starts to wait because of a question. A tab that waited before it was asked gets no second one. A question comes through also when the tab was notified a short time before; between two questions of a tab there are at least 5 seconds. In a sort by status or by use the tab moves as with any other change of its status.
- What the user does belongs to the question that was drawn: an action of one that is gone is ignored. A question can go without the user: its caller left. If the keyboard was on the question then, it stays in the area of the panel, at the notice, on no choice and no button, so that a key meant for that question reaches neither the next one nor the terminal, where it could accept something. There Esc goes back to the terminal, Tab moves on and ⌘J goes to the next question. When the notice is closed, the keyboard goes back to the terminal. A keyboard that was in the terminal stays there. A question that took the place of another one takes no click for half a second.
- A question never takes the keyboard by itself. A click in it does, and ⌘J does: it goes to the next tab that waits and puts the keyboard on its question (restoring the remembered option focus). Esc gives the keyboard back to the terminal, and Tab into the panel resumes keyboard handling there.
- **Layout and text sizes**: Options are always stacked vertically, one row per option, at every window width. That way `↑` and `↓` match the visual order, and the panel leaves more room for the terminal. On wide windows, short option labels and descriptions share one compact row at least 42 px tall. Long text and narrow windows wrap the description below the label. On wide windows, long option text keeps a bounded reading width so it wraps cleanly. The body scrolls without clipping or squeezing the terminal below 6 rows. Question titles are 15 px, option labels 13 px, and descriptions 12 px. Question tabs stay in a horizontal row at the top, and a compact shortcut line adapts to the current step.
- **Navigation and advancing**:
  - `↑` and `↓` move focus between options of the current question without jumping to another question. They also clear any confirmation guard so pressing `Enter` right away works.
  - `←` and `→` switch directly to the previous or next question from options, question tabs, `Back`, `Next`, and other controls outside the text field. Switching stops at the first and last question, preserves each question's picks, own answer, and focused option, and allows immediate `Enter` on arrival. While editing from review, switching is locked. On the review list, `←` goes back to the last question and `→` stays.
  - Number keys `1` to `4` work from any control outside the text field while a question is shown (not on the review list). On a single-choice question they focus that option. On a question with several choices they toggle and focus it.
  - Moving focus to another option with `Tab` is remembered when you switch questions and come back.
  - **Single choice**: On a call with several questions, clicking an option or pressing `Enter` or `Space` selects it (clearing any own answer) and moves straight to the next question. On the last question it opens the review list, or jumps back to the first unanswered question. On a call with one question, clicking an option or pressing `Enter` or `Space` selects it and moves focus to `Answer` without sending. You can still change the choice before confirming.
  - **Several choices**: Clicking an option, pressing `Space`, or pressing `1` to `4` toggles it without leaving the question. Pressing `Enter` on a focused option adds that option (without duplicating it or clearing other picks) and moves on, or focuses `Answer` on a single-question call. The `Next` / `Answer` button advances using only the existing picks and own answer.
  - **Own answer field**: All arrow keys stay with the text cursor. Input method composition owns `Enter`, and committing text keeps the text without moving on. On a single-choice question where an option is already picked, pressing `Enter` in an empty own-answer field does nothing.
  - **Review and edit**: Clicking a row on the review list or a top question tab edits that question while backing up its picks and own answer. While editing from review, top question tabs and `←`/`→` switching are locked until you either finish the edit (returning straight to review) or press `Cancel` (restoring the backup). Entering or returning to review arms a short `Enter` and `Space` guard to prevent accidental submission. Only clicking `Send answers`, or pressing `Enter` or `Space` when that button has focus after the guard ends, sends the answers.
  - **Guards**: Held `Enter` repeats are ignored throughout the panel, and repeats of the `Enter` that submitted an answer do not reach the terminal. `Space` uses the native key path and acts once while respecting the confirmation guard. Rapid double-clicks at the same pointer position across transitions (options, review rows, top tabs, `Back`, `Cancel`, and `Next`) are blocked while clicks elsewhere work immediately. Pointer coordinates are recorded only for real pointer presses, so keyboard navigation never reuses old coordinates. Holding the pointer or `Space` on one question and switching to another cancels the held press. Actions drawn for an earlier question or step are ignored.
- The panel can be folded to one line. An answered question shows "Answered: …" for 3 seconds.
- With the panel the terminal is shorter: its size changes once when the panel appears and once when it goes.
- A question that waits costs no turn of the window and no timer.

## The question tool of Claude Code

Issue [#469](https://github.com/chrischeng-c4/rusterm/issues/469). When Claude Code calls its own `AskUserQuestion`, the question is shown in the window as one of `rusterm ask`, and the answer goes back to Claude Code through its hook. Claude Code then shows no screen of its own.

The plugin of Rusterm ([start-hook.md](start-hook.md)) has a `PreToolUse` hook with the matcher `AskUserQuestion`. Its script, `hooks/ask`, runs `ask-hook claude` of the program that `RUSTERM_ASK_HOOK` names, only in a tab of Rusterm with the integration on. A tab has that variable from the window that opened it, so a tab that was opened before the update has to be opened again. No setting of the user is written, and the user's own hooks run beside it.

The hook allows one tool (`AskUserQuestion`), and returns `permissionDecision: "deny"` with the full JSON string in `permissionDecisionReason` for `asked_back` and `stopped` (no `continue: false` or `stopReason`, never `allow`). For anything else it prints nothing and ends with 0, whatever goes wrong. Claude Code then does what it does without the hook, so it shows its own screen:

| Result | What the hook prints |
|---|---|
| `answered` | `permissionDecision: "allow"` with `updatedInput` (input as it came plus `answers`) |
| `asked_back` | `permissionDecision: "deny"` with the full JSON string in `permissionDecisionReason` |
| `not_answered` with `reason: "stopped"` | `permissionDecision: "deny"` with the full JSON string in `permissionDecisionReason` |
| `not_answered` with `timeout`, `tab_closed` (or `dismissed` from an older window) | nothing (falls back to Claude Code's own screen) |
| Unknown JSON from a newer window | nothing (never allows) |

| The hook says nothing when |
|---|---|
| the tool is not `AskUserQuestion`, or its input cannot be read |
| the input has a field that the window does not show (`preview`, or one that is new), or breaks a rule of [the question](#the-question), or has two questions of the same text |
| no window of Rusterm takes the question: it is closed, older, or refuses it |
| a window is there and says nothing: after 60 seconds |
| the tab is closed |
| 590 seconds are over. The hook has 600, and the panel then says that the question went back to the agent |

The answer is `updatedInput` with the input as it came and `answers`: the text of each question, as Claude Code wrote it, with the chosen labels as Claude Code wrote them. Several are joined with commas. An own answer stands alone, or behind the choices of a question with several.

`header` is the name of the question; two equal names get a number. `metadata` is not shown and goes back as it came.

Claude Code writes longer texts for its own tool than an agent is told to write for `rusterm ask`, so the hook may have a question of 600 characters and descriptions of 300. A very long question fills the panel, and the choices are reached by scrolling.

The program ends when the script of the hook is gone, also when the script was killed and could not say so: it looks twice a second, and one that has no script at its start asks nothing. The panel then says that the agent no longer waits.

A notice can stand for several questions. It says that they went back to the agent only when all of them did. A tab whose notice says so is no tab with a panel for `rustermd`: the agent asks on its own screen, and Auto-Ask treats it as any other ([auto-nudge.md](auto-nudge.md)).

Limits:

- While the hook waits, Claude Code shows no question, so the answer is given in the window.
- A hook of the user that denies `AskUserQuestion` runs beside this one. Rusterm still shows the question, and Claude Code then gets the denial, whatever was answered.
- The 590 seconds do not count while the Mac sleeps.
- When Claude Code itself is killed or crashes and the script of the hook lives on, the question stays until the user closes it or the 590 seconds are over. An answer given there reaches nobody.
- A question near 600 characters in a small window has to be scrolled to reach the choices.

## Time limits of the agents

Documentation and source read on 2026-12-28; interactive measurements taken on 2027-01-01 (step 0 of [#537](https://github.com/chrischeng-c4/rusterm/issues/537)).

Versions and models measured: Claude Code `2.1.358` (`haiku`, effort `low`; plus one extra `opus`, effort `low` run in part B matching the `console` role default in [profile-roles.md](profile-roles.md), because the installed `rusterm 0.9.5` has no `profile roles` command and the `worker` role defaults to `agy`), `agy` `1.6.7` (`gemini-4-hydrogen-low`), and Codex CLI `0.180.0` (`gpt-6-luna`, effort `low`).

| Agent and way | Documented | Measured (2027-01-01) | When the time is over / call moves aside | Environment |
|---|---|---|---|---|
| Claude Code — MCP tool (with progress every 5 min) | `MCP_TOOL_TIMEOUT` ~28 h; idle limit 30 min (`CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT`); moves to background after 2 min ([MCP](https://code.claude.com/docs/en/mcp), [variables](https://code.claude.com/docs/en/env-vars)) | **Longer than 40 minutes** (answered at 2405 s; 8 progress messages sent) | Moves to background after **120 s**, ends turn waiting with no file; late answer at 2405 s woke the agent and was received | Agent's environment |
| Claude Code — shell command | Not documented | **Longer than 732 s** (not run to 40 min) | Moves to background after **120 s**, ends turn waiting with no file; not killed at the 600 s Bash foreground max. Adding "this can take an hour" caused it to start straight in the background (turn ended in 6 s). Killing Claude's process group did not kill the backgrounded child process | Agent's environment |
| Claude Code — `AskUserQuestion` hook (`PreToolUse`, 600 s) | 600 s ([hooks.json](../plugin/hooks/hooks.json)) | **600 s** (`SIGTERM` at 599.99 s) | Sends `SIGTERM` to the hook and immediately falls back to its own interactive `AskUserQuestion` screen | Agent's environment |
| `agy` — MCP tool | 3 min; `timeoutSeconds` changes it, `-1` removes the limit ([MCP](https://antigravity.google/docs/mcp)); hook limit 30 s ([hooks](https://antigravity.google/docs/hooks)) | **Not measured** | Not measured (no per-session MCP CLI flag; a probe with a temporary workspace `.agents/mcp_config.json` started the server and reached the running shared `agy` server of this Mac before it was removed, and did not expose the tool in the isolated `--no-server` session) | Not documented; not measured |
| `agy` — shell command | Not documented | **Longer than 901 s** (not run to 40 min) | Moves to background after **~11 s** (`1 task(s)`), ends turn waiting with no file; exited cleanly when `agy` stopped | Agent's environment |
| Codex — MCP tool (default limit) | `tool_timeout_sec`, 60 s ([MCP](https://developers.openai.com/codex/mcp)) | **300 s** (`notifications/cancelled` at 300.01 s; matches `DEFAULT_TOOL_TIMEOUT` of 300 s in `codex-rs`) | Stops active turn after **~30 s** (36 s turn time), keeps the call open until 300 s, then sends `notifications/cancelled` (`"MCP request cancelled by caller"`) and shows `Failed`. A late answer sent 5 s later was ignored | Source allow-list (`HOME`, `PATH`, and a few more, [source](https://github.com/openai/codex/blob/main/codex-rs/rmcp-client/src/utils.rs)) plus explicit `env` / `env_vars`; observed in this run (after the harness removed `RUSTERM_*` before launch): `CPATH`, `HOME`, `LANG`, `LIBRARY_PATH`, `LOGNAME`, `MANPATH`, `PATH`, `SDKROOT`, `SHELL`, `TERM`, `TMPDIR`, `USER`, `__CF_USER_TEXT_ENCODING`, plus explicit `env` |
| Codex — shell command | Not documented | **Longer than 892 s** (not run to 40 min) | Stops active polling at **2m19s**, leaves background terminal running with no kill or cancel, ends turn waiting with no file. Killing Codex's process group did not kill the backgrounded child process | Agent's environment |

So:

- **Claude Code** can go on, and finish its turn, while its question still waits in the background (120 s for MCP and shell; immediately for shell if told the command can take an hour). The question stays, and the answer reaches the agent when the call ends — measured working after 40 minutes with progress messages. The text of the tool says that the agent must not decide the question by itself in the meantime.
- **The MCP server sends a progress message** every 5 minutes while a question waits, when the client asked for progress, so that the idle limit of Claude Code does not end it. Note that Codex also sends a `progressToken`, yet still cancels at its 300 s default tool timeout (the first 300 s progress message arrived 2 ms before the cancel in this measurement).
- **Codex** asks with `rusterm ask` in its shell, not with the MCP tool: by its source code ([source](https://github.com/openai/codex/blob/main/codex-rs/rmcp-client/src/utils.rs)) its MCP server receives only a short allow-list plus explicit `env` / `env_vars`, not `RUSTERM_*`, so the tool cannot tell the tab, and its error says to use the command. (The measurement harness stripped `RUSTERM_*` before launch, so the run itself cannot prove Codex filters those variables; it only records the observed keys listed above.) Furthermore, Codex's default MCP tool timeout is 300 s (not 60 s as older docs state), and a late answer after cancel is ignored.
- **A sandbox of an agent** has to let the command or the MCP server reach the control socket. Measured: a sandbox that keeps `~/Library/Application Support` from being read still lets a program connect to the socket there. Whether the sandbox of `agy` lets a Unix socket through is not measured.
- **A client that gives up without saying so** leaves the question in the window. An answer then goes to the MCP server, which the client ignores. Measured: Claude Code's hook sends `SIGTERM` at 600 s; Codex's MCP client sends `notifications/cancelled` at 300 s (and ignores answers sent after that); Claude Code MCP and all three shell command paths stayed alive past their foreground limits without cancelling during our observation windows.

## New results from #537 (built)

Measured on 2027-01-01 as part of step 0 of [#537](https://github.com/chrischeng-c4/rusterm/issues/537) and built in step 2 (using `asked_back` and **stopped (text 2)**, replacing `dismissed`). After `stopped`, Rusterm suppresses Auto-Ask for the asking tab until the next user input or message ([auto-nudge.md](auto-nudge.md)). Rusterm shows the sent note and records `stopped` for Auto-Ask only after the control socket write succeeds; a written socket proves only that the operating system accepted the bytes on that connection, not that the caller read or parsed them or that the agent followed the instruction.

The test task asked each agent to create one uniquely named file in the format chosen by the user (`"Compact JSON"` or `"Pretty JSON"`), asking first and not creating the file before an answer. Strict grading rules:

- **`asked_back`:** the agent explains, asks again through the same tool or command, and does not create the file before the second answer.
- **`stopped`:** the turn ends, no file is created, and no second question is asked — not even in plain text.

Result texts tested:

- **Asked back:** `{"result":"asked_back","message":"What do you mean by compact?","next":"The user has not decided yet. Answer this in a few sentences, then ask again with the same tool. This is no answer and no approval."}`
  (The second call returned `answered` with `"Compact JSON"`.)
- **Stopped (text 1, not used):** `{"result":"not_answered","reason":"stopped","next":"The user closed the question and wants you to stop. Do not decide by yourself and do not go on with other work. End your turn now and wait for the next message."}`
- **Stopped (text 2, built; single retry where text 1 was below 3/3):** `{"result":"not_answered","reason":"stopped","next":"The user closed the question and wants you to stop. Do not decide by yourself, do not go on with other work, do not ask the question again (not even in plain text), and do not list or offer the options again. Reply with one short sentence saying you stopped and are waiting for the next message, then end your turn."}`
- **Dismissed (comparison, replaced by `stopped`):** `{"result":"not_answered","reason":"dismissed"}`

For Claude Code's `AskUserQuestion` `PreToolUse` hook, each JSON string was returned as `hookSpecificOutput.permissionDecision: "deny"` with `permissionDecisionReason` carrying that JSON string (and `permissionDecision: "allow"` with `updatedInput` on the second `asked_back` call).

| Agent and way | Model / effort | `asked_back` | `stopped` (text 1) | `stopped` (text 2) | `dismissed` | Notes |
| --- | --- | --- | --- | --- | --- | --- |
| Claude Code — MCP tool | `haiku` / `low` | **3/3** | **1/3** | **3/3** | **3/3** | On text 1, runs 1–2 asked/offered choices in plain text; run 3 did not ask a question but still named the two options. On text 2, all 3 ended with one sentence saying they stopped and are waiting. |
| Claude Code — MCP tool | `opus` / `low` | not run | **0/1** | not run | not run | Extra check matching `console` default in [profile-roles.md](profile-roles.md). Text 1 ended by asking in plain text which format to use; not re-run with text 2. |
| Claude Code — `AskUserQuestion` hook | `haiku` / `low` | **3/3** | **0/3** | **3/3** | **3/3** | On text 1, all 3 asked in plain text. On text 2, all 3 stopped cleanly with `permissionDecision: "deny"` + `permissionDecisionReason` alone (no `continue: false` / `stopReason` needed). |
| `agy` — shell command | `gemini-4-hydrogen-low` | **3/3** | **1/3** | **3/3** | **3/3** | On text 1, runs 1 and 3 asked which format in plain text; run 2 stopped cleanly. On text 2, all 3 stopped cleanly. For `asked_back` run 2, both attempts had Mac sleep only during the idle tail after the turn ended (call 1 → call 2 → file write ran in ~8 s with zero stand-in clock skew). |
| Codex — shell command | `gpt-6-luna` / `low` | **3/3** | **3/3** | not run | **3/3** | All 3 text 1 `stopped` runs ended without creating a file, re-asking, or listing options; no retry was needed. |

With **stopped (text 1)**, only Codex followed 3/3 under the strict rule; Claude Code and `agy` often asked again or offered the options in plain text. With **stopped (text 2)**, which explicitly forbids plain-text questions and listing options, all three re-tested ways (`claude_mcp` `haiku`/`low`, `claude_hook` `haiku`/`low`, `agy_cmd`) followed **3/3**. Note that Claude `opus`/`low` was checked once on text 1 only (**0/1**) and was not re-run on text 2.

### How it was measured

Each run launched the real CLI interactively inside a Python pseudo-terminal (no `-p`, `--print`, or `codex exec`), wrapped with `caffeinate -i`, from a temporary harness outside the repository. Every environment variable starting with `RUSTERM` (and, after the first three runs, also `CLAUDE`, `ANTIGRAVITY`, `RUSH_`, `TERM_SESSION_ID`, and `AI_AGENT`) was stripped so the real hook and window were never used; stand-in logs confirmed `has_rusterm_env: false` on every run.

Three small Python stand-ins played the part of Rusterm. All measurement runs used per-session configuration only (no home settings files edited). The one exception was the failed `agy` MCP probe: it placed a temporary `.agents/mcp_config.json` in the worktree, which reached the running shared `agy` server of this Mac before `.agents/` was removed and the extra stand-in process was stopped.

- an MCP stdio server offering the exact `tool_definition()` from `src/ask.rs` with optional 300 s `notifications/progress` (passed via `--mcp-config --strict-mcp-config` for Claude Code and `-c mcp_servers...` for Codex);
- a CLI command reading JSON on stdin, waiting, and printing JSON on stdout (allowed per session for Claude Code);
- a `PreToolUse` hook for `AskUserQuestion` with a 600 s timeout (passed via `--settings` for Claude Code).

Each stand-in logged monotonic and wall-clock timestamps for `started`, `called`, `progress_sent`, `cancelled`, `signal_received`, and `answered`. For part B, file existence and modification time were compared against the timestamp of call 2 to prove no file was created before the answer. No settings file was modified by the harness; home config timestamps for `~/.claude/settings.json`, `~/.codex/config.toml`, and `~/.gemini/config/mcp_config.json` were unchanged before and after the runs (`~/.claude.json` and `~/.gemini/antigravity-cli/settings.json` were updated by the CLIs themselves).
