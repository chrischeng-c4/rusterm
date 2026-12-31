# Context usage of Claude Code (#209)

Issue: #209, part of the 0.8.0 epic #214. Decided by the owner on 2026-12-22. This document settles the open points of #209 before any test or code (step 2 of `AGENTS.md`). The design of the Inspector was changed and approved by the owner on 2026-12-22 (section 8): model and effort, context, and cost have their own rows.

The Inspector shows the model, how full the context of a Claude Code session is, and what the conversation cost. The tab list marks a tab whose context is nearly full. The data comes from the status line of Claude Code. A fallback reads the token counts from the conversation file.

**What 0.8.0 showed (historical note).** The status line reaches Rusterm only when Rush passes `RUSTERM_CLAUDE_SETTINGS` to Claude (section 2.2), and rush 0.8.0 shipped without that. Every paired Rush version now has it (rush#212), so a tab is connected when Rush starts Claude (see exceptions below). The bullets below describe the original 0.8.0 rollout:

- **Rusterm 0.8.0** shows the fallback: the model, the effort, the tokens in the context and TOKENS USED. It does **not** show the percentage, the bar, "Nearly full", the cost or the mark in the tab list yet. The code for them is there and has no data. The one exception is a `claude` that `rusterm wt new` starts, because Rusterm itself adds the argument there.
- **Rusterm 0.8.1 with rush 0.8.1** adds them.

## 1. Sources

### 1.1 The status line (the real percentage)

Claude Code runs the `statusLine` command and writes a JSON object to its standard input. Fields used here, from the [official status line docs](https://code.claude.com/docs/en/statusline) and checked on Claude Code 2.1.354:

| Field | Use | Notes |
|---|---|---|
| `session_id` | Match the data to the conversation of the tab | Changes after `/clear` |
| `context_window.used_percentage` | The percentage | `null` early in a session and after `/compact` until the next answer. Since v2.1.336 it is a percentage of the auto-compact window, so 100 % is about where Claude compacts. Before that it was a percentage of `context_window_size`. A value over 100 is shown as 100 |
| `context_window.total_input_tokens` | The token count | Input including cache reads and writes, from the most recent API response. `0` before the first answer |
| `context_window.context_window_size` | Size of the window | Not used and not kept |
| `model.display_name` | The model name, for example "Opus 5.5" | |
| `effort.level` | The effort, for example "medium" | Absent when the model has no effort levels |
| `cost.total_cost_usd` | The cost of the conversation | Claude Code's own estimate at list price. It can differ from the bill. It starts again at $0 after `/clear` |

`total_input_tokens` and `total_output_tokens` describe the context now, not the whole conversation, so the tokens below the cost come from the conversation file (1.3).

When the command runs (docs): once when a session starts, also when it is resumed; then after each new assistant message, after `/compact`, on a mode change and on an optional timer. Updates are debounced by 300 ms, and a run that is still going is cancelled when a new update comes. The environment of the command has the environment of `claude` (`RUSTERM_TAB_ID` is there, checked), and `COLUMNS`.

The official docs say the main conversation's numbers describe "the live context window from the most recent API response" and name no subagent field in `context_window`. Subagents are handled in section 5 by the fallback rule, and a test with made-up input covers the status line.

### 1.2 The conversation file (the fallback)

The last record with `type: "assistant"` and `isSidechain: false` has `message.usage` with `input_tokens`, `cache_creation_input_tokens` and `cache_read_input_tokens`. Their sum is the number of tokens in the context. The file gives no limit for the window, so the fallback shows a number of tokens and never a percentage (see #209). Records with `isSidechain: true` (subagents) are skipped. Checked on a real conversation file on 2026-12-22, looking at field names and numbers only.

The same record has `message.model` (an id such as `claude-opus-5-5`) and a top-level `effort`. The id is shown as a name ("Opus 5.5") when it has the form `claude-<family>-<version>`, with an optional date at the end; another id is shown as it is.

**A compaction ends the count.** Claude Code writes a record with `type: "system"` and `subtype: "compact_boundary"` when it compacts (checked in real files on 2026-12-22, field names only). Without an answer after it there is no token count, because the one before it is not true any more. The model and the effort stay. The record has a `postTokens` field, which is not documented and is not used. When a long line pushed the last answer out of the part that is read here, the reader of section 1.3 knows it, because it reads every line. While that reader is behind, or gave up, nobody knows whether a compaction came after the answer: then there is no token count, and the model and the effort stay.

### 1.3 The tokens of the whole conversation

They are summed over all main answers of the conversation file:

- **Each answer once.** One answer is written as several records with the same `message.id` and the same usage. The last record of an id counts.
- **Input** is `input_tokens` + `cache_creation_input_tokens`; **output** is `output_tokens`. Input read from the cache is left out, because every request reads the whole conversation again. Input written to the cache counts: Claude Code writes nearly all new input to the cache. In a real file of 7,662 answers `input_tokens` alone was 17 thousand and the cache writes 18.5 million, so without them the number would say nothing.
- **Subagents are not in it.** Their answers are in files of their own.
- **Whole or nothing.** The file is read from its start in steps of at most 32 MiB, and after that only what was added. No total is shown until the end was reached once. There is also no total for a file over 1 GiB, for a line over 16 MiB, or when a whole line of an answer cannot be read, because the sum would be partial. A last line without its line end is not counted yet. A file that became shorter or was replaced is read again from its start.
- **Little is kept.** After a step only the sums, the tokens of each answer and the start of a last line without its line end stay in memory. The buffer of the step is given back: it can be as large as the step, and what was read of 16 conversations or a few more is kept ([#321](https://github.com/chrischeng-c4/rusterm/issues/321)).

### 1.4 What the cost covers

Checked on 2026-12-22 in real conversation files, on numbers only. Claude Code writes `cost-state` records with its running total there:

- **After a resume the cost goes on.** The total never fell from one record to the next in the files that were looked at, with the same start time over many days.
- **Subagents are in the cost.** This is concluded from the size of the totals: some are several times what the tokens of the main conversation can cost. The docs do not say it.

So the cost can cover more work than the token line below it. `cost-state` is not documented and is written only now and then, so Rusterm does not read it: without the status line there is no cost.

## 2. How Rusterm gets the status line data without a change in `~/.claude`

### 2.1 What was tried (2026-12-22)

All runs used Claude Code 2.1.354 in a pseudo terminal with a temporary `HOME`, a temporary `CLAUDE_CONFIG_DIR` and a made-up API key, so no real folder and no real account was touched. A temporary `settings.json` with its own `statusLine` stood for the user's command.

| Try | Result |
|---|---|
| `--settings '{"statusLine":{...}}'` with a command of Rusterm | The command runs at the start of the session and gets the JSON on stdin. The user's own `statusLine` in the config folder is **not** run: `--settings` replaces the key. The docs say the same: the command line is above project and user settings, and the key is not merged |
| `--settings` with a wrapper that saves stdin and the environment, then pipes the same stdin into the user's command | The user's command got a byte-identical input (compared with `cmp`), and its output is the status line on the screen. `RUSTERM_TAB_ID`, `CLAUDE_CONFIG_DIR` and `CLAUDECODE=1` are in the environment of the wrapper |
| An environment variable that sets or adds settings | None exists in the [environment variable list](https://code.claude.com/docs/en/env-vars) |
| A plugin (#203) that sets `statusLine` | The plugin reference lists no `statusLine` among the keys a plugin sets, so the plugin of #203 cannot do it |
| A hook | Hooks get no `context_window` data |

### 2.2 Decision: `--settings` with a wrapper that chains the user's command

- Rusterm adds `--settings <json>` to a Claude launch. The JSON has one key: `statusLine` with `type: "command"` and the command `rusterm statusline-tap`. No file in `~/.claude` or in a project is written or changed.
- **Rush adds the argument.** Rusterm puts the JSON in the environment variable `RUSTERM_CLAUDE_SETTINGS` of the tab, and Rush gives it to Claude as one `--settings` argument, unchanged. This is [rush#211](https://github.com/chrischeng-c4/rush/issues/211), implemented in rush#212: every paired Rush version passes `RUSTERM_CLAUDE_SETTINGS` as `--settings`, so a tab is connected when Rush starts Claude. The rules of Rush:
  - It takes the value when an interactive Rush starts, and only when `RUSTERM_SESSION_ID` and `RUSTERM_SOCKET` are set. A later change in the shell has no effect. It has only this name.
  - Standard input and output are terminals, and the line has only the options that Rush knows for the brief. So nothing is added with `-p`, `--append-system-prompt`, `--system-prompt` or an unknown option, and nothing with `RUSTERM_AGENT_CONTEXT=0`.
  - The one difference from the brief: it is also added when the line has a task. An argument that is not an option counts as a task when it has a character other than ASCII letters, digits, `-` and `_`. There may be only one argument that is not an option, so a command with arguments (`claude mcp add name /path`) stays as it is. One plain word (`claude task`) cannot be told from a command (`claude mcp`), so that tab shows the fallback.
  - An empty variable adds nothing.
- **The variable is not a secret.** It holds the path of the program and three settings of the look. So Rush exports it as usual, and `wt exec` reads it.
- `rusterm wt new` starts `claude` without Rush, so `wt exec` adds the argument itself from the same variable, also with a task, and not with `RUSTERM_AGENT_CONTEXT=0`.
- **Tabs with a sign-in of their own.** There, `claude` is a program of Rusterm (`src/auth.rs`) that refuses `--settings`, because settings can choose another account. It lets the settings of the status line through: `--settings <json>`, once, where the JSON is an object whose only key is `statusLine`, written exactly as Rusterm writes it. Anything else is refused as before: another key, a key twice, a file, `--settings=…`, a second `--settings`. It is taken out wherever it stands before `--`. A line typed by hand with exactly this JSON between an option and its values would join what stands around it; Rush and `wt exec` never put it there. With an API key, Rusterm has settings of its own; both go into one `--settings`, so that neither can replace the other. Rusterm types `"$RUSTERM_CLAUDE"` in these tabs. Rush adds the settings there too, when the command is the value that `RUSTERM_CLAUDE` had when Rush started. rush 0.8.1 is released only after a Rusterm that lets the status line through, because an older one would refuse to start Claude.
- Rush does not add it when the command line already has `--settings`: the user's choice wins, and that tab uses the fallback.
- A tab whose shell is not Rush (zsh fallback) has no argument. It uses the fallback. No shim and no change of `PATH` is made for this.
- `rusterm statusline-tap` does three things in this order, and never fails the status line:
  1. Reads stdin (at most 16 MiB) into memory.
  2. Writes the record (section 3) to the runtime folder of Rusterm with a temporary file and a rename. Any error here is ignored.
  3. Finds the user's own command and runs it with the same stdin, the same environment and the same working directory, and passes its stdout, stderr and exit code on unchanged.
- **Order and ending.** The wrapper reads stdin (at most 16 MiB), writes the record first, and then ends with `exec` of the user's command: no child process, no wait, no time limit of its own. Claude's cancel signal, the output and the exit code are the user's command's own. The record is written before anything that could hang, so a hanging user command cannot keep it from being written. The input is given to the command from an unlinked temporary file in the folder of the records (a pipe would block for input over 64 KiB); if that file cannot be made, the wrapper starts the command as a child with a pipe and passes its exit code on.
- **Finding the user's command: only what Claude Code itself would run.** The `statusLine` of project and local settings comes from the repository, and a cloned repository could bring a command. So the wrapper chains:
  1. The `statusLine` of the **user settings** (`$CLAUDE_CONFIG_DIR/settings.json`, else `~/.claude/settings.json`) always, unless a rule below says nothing runs.
  2. The `statusLine` of local (`.claude/settings.local.json`) and shared project (`.claude/settings.json`) settings, in that order of precedence and above the user one, **only when the folder is trusted**. **When the wrapper cannot be sure, the folder is not trusted**, and only the user-level command is chained (or none). That can drop a project status line that Claude would run: the safe side.
     - The state file of Claude (`$CLAUDE_CONFIG_DIR/.claude.json`, else `~/.claude.json`) has `hasTrustDialogAccepted: true` for a trusted folder. A file that is missing or unreadable trusts nothing. The [official docs](https://code.claude.com/docs/en/permissions#project-allow-rules-and-workspace-trust) (read on 2026-12-22) say which folder that is:
     - **In a git repository** only its root counts, for a worktree the root of the main checkout. A trusted folder above the repository does not count, and neither does a repository around it. So a clone in a trusted `~/code` is not trusted by that.
     - **Outside a repository** the folder and the folders above it count.
     - **A worktree** is one only when its folder is in `.git/worktrees/` of the main repository and names the `.git` file back. Any folder can hold a `.git` file, and can bring a made-up folder for it to point to.
     - **Links.** The docs do not say whether Claude records a path with its links. The wrapper resolves the folder first and compares only the resolved path. A link in a trusted folder to a place outside is therefore not trusted. A folder that Claude recorded by a path with a link is not recognized, and neither is one recorded in another Unicode form than the one on disk: known limits.
     - **`/cd` inside Claude** may leave `workspace.project_dir` at the first folder, and the wrapper then uses the settings of that one. Not checked: a known limit.
     - **Where the files are.** The shared settings are read in `workspace.project_dir`, as the [settings page](https://code.claude.com/docs/en/settings) says. The local ones are read at the root of the repository, for a worktree of the main checkout. They stay beside the shared ones outside a repository, when the root is the home folder, and when the root, its `.git` or its `.claude` does not belong to the user. Claude also reads a local file that a version before 2.1.211 left in the folder where it was started; the wrapper does not: a known limit.
  3. **Nothing runs** (the wrapper only writes the record and prints nothing) when `disableAllHooks` is `true`, or `allowManagedHooksOnly` is `true` in managed settings. In managed settings only `true` counts for `disableAllHooks`; a managed `false` is not read, which is the safe side. Below them, the first of the local, shared and user settings that has it decides. A folder that is not trusted can only switch off: it cannot switch on what the user switched off. The docs say Claude then runs only a managed `statusLine`. Since managed settings are above `--settings`, a managed `statusLine` is run by Claude itself and the wrapper is not called at all: policy wins as it would without Rusterm.
  Only the string `command` is read, from files of at most 1 MiB. The command is run with `sh -c`, as Claude does.
- **No user command.** The wrapper prints nothing and exits 0. The screen of Claude must show no status line, as before. A run on 2026-12-22 with a command that printed nothing showed no status line text; the test with the stand-in `claude` checks it again.
- **The user's command is slow, fails or is missing.** The record is written before the command starts. Everything after the `exec` is the command's own: a slow one is cancelled by Claude on the next update, a failing one gives its exit code and output, a missing one gives the shell's error. The wrapper adds no text of its own.
- **A missing or broken record never changes** what the user's command gets or prints: the write is best effort, with every error ignored.
- **`refreshInterval`, `padding` and `hideVimModeIndicator`** of the user's own `statusLine` are lost, because the key is replaced as a whole. When Rusterm builds the JSON it copies these three values from the user-level setting, if there are any, so the look does not change. A project-level value is not copied (the folder is not known when the tab starts); this is a known limit.

#### What each way to start Claude shows

"Fallback" is the model, the effort, the tokens in the context and TOKENS USED. "All" is that with the percentage, the bar, the cost and the mark in the tab list. 0.8.1 stands for Rusterm 0.8.1 with rush 0.8.1.

| How Claude starts | 0.8.0 | 0.8.1 |
|---|---|---|
| `claude` typed in a tab, also with a task that is more than one plain word, or by `rusterm tab open --cmd` | Fallback | All |
| A line that Rusterm types: start, start with a name, resume, resume after a restart | Fallback | All |
| The same in a tab with its own sign-in, by account or by API key | Fallback | All |
| `rusterm wt new`, in any tab | All | All |
| `claude <one word>`, `claude attach <id>`, an option that Rush does not know, the user's own `--append-system-prompt` or `--settings` | Fallback | Fallback |
| The same with `--settings` in a tab with its own sign-in | Claude does not start, as before | As before |
| A tab whose shell is not Rush | Fallback | Fallback |
| A tab whose shell has run since before the update | Fallback | Fallback, until its shell starts again |
| The integration switch Off, also `rusterm wt new` | Fallback | Fallback |
| `RUSTERM_AGENT_CONTEXT=0` set by the user | Fallback | Fallback |
| `claude -p`, a script, Hive: Claude without a screen in the tab | No rows of its own | No rows of its own |

### 2.3 The integration switch

The switch "Rusterm Skills and Startup Text" (#203) controls this too, with the same rule: it acts on tabs opened afterwards. Off means a plain terminal: no `RUSTERM_CLAUDE_SETTINGS`, no `--settings`, so nothing is connected to the status line. A record is removed when the shell of its tab starts, so a tab without the connection has none.

Whether the fallback still shows when the switch is Off: **yes.** It changes nothing in Claude, and it reads the same conversation file as the session name and the resume list already do. Its data is the model, the effort and token counts, and never a cost. The owner accepted this on 2026-12-22. The artboard for the switch Off was not drawn again; this case looks like the card "No percentage" of the approved artboard.

## 3. How the data reaches the right tab

- Record file: `<data folder of the channel>/context/<tab id>.json` (`~/Library/Application Support/rusterm/` or `rusterm-preview/`, so the two apps stay apart), written by the wrapper. `<tab id>` is `RUSTERM_TAB_ID`; it must have the form of a tab id (a UUID), or nothing is written, because the environment can be copied wrongly. The wrapper writes only below that folder: it makes the `context` folder with mode 0700 if it is missing, refuses it if it is a link or not owned by the user, and refuses a record path that is a link. If the variable is missing, nothing is written. The match by session id (below) stays the real check: a wrong tab id can at worst make a record that no tab accepts.
- The record keeps only: `session_id`, `used_percentage` (number or null), `tokens` (`total_input_tokens`), `model` (display name), `effort`, `cost_usd` (`total_cost_usd`), and `written_at` (seconds). No `cwd`, no path of the transcript, no text of the conversation. Fields that are not numbers or short strings are dropped. The file is at most 4 KiB.
- The app reads the records and the conversation file on a thread of its own, never on the UI thread. It looks every 2 seconds at all tabs that run Claude, also of other workspaces and profiles, and sleeps when there is none. The conversation file is read for the tab in the Inspector, and for another tab only when it has no record that names a model, to know its [effort](restart-window.md#the-effort-of-a-resumed-conversation-384) (#384); in both cases only when its size or time changed. The totals are counted for the tab in the Inspector only. Of a tab whose workspace is not shown only what a resume needs is told to the window: the effort, and whether a model is named. A change of the tokens, the percentage, the cost or the time there changes nothing in the window, so nothing is drawn again for it. When its workspace is shown, all of it is read and told at once. A file that is missing, larger than the limit, not JSON or not complete is ignored and changes nothing else. A rename makes a half-written record impossible, and a record read twice gives the same result.
- **Folders.** Only the program names the real folders, for the records, the user settings and the conversation files. A window that was given none, as in most tests, reads and removes nothing (#183).
- **Match.** The record is used only when `session_id` equals the conversation id that Rusterm found for the tab (`ClaudeSessionInfo`, `src/claude_session.rs`) and the tab runs Claude now. So a record of an older conversation, of another tab or of a program that ended is never shown.
- **Moved tab, resumed conversation.** The tab id does not change, so the record follows the tab. A resumed conversation has the same session id, and Claude runs the command once at the start, so the record is fresh. Until the first answer the percentage is `null`: the Inspector shows tokens only if there are any, else no row.
- **`/clear`.** Claude starts a new conversation with a new `session_id` and runs the command. The old record no longer matches, so it goes away at once. The percentage of the new conversation is `null` until its first answer.
- **Compaction.** After `/compact` the percentage is `null` or small until the next answer (docs). The value shown is the last non-null one only while the session id is the same and the new record has not replaced it; a `null` record clears the percentage, so a value from before the compaction is not shown as present.
- **Old values.** The record is removed when Claude ends in the tab and when the shell of the tab starts (at the start, only a record that was written before the start began, because a [late disk](window-and-rustermd.md#what-the-start-reads-from-the-disk-298) can delay the removal past a newer start of the same tab); a record of another conversation is ignored. No age limit is used: a record of a running, idle session stays correct, because the context does not change while Claude waits.

## 4. What is kept

Only the percentage, the token count, the model name, the effort, the cost and the time of the record, in the record file and in memory. Nothing of this goes into the logs or into a message to another program. Only the effort goes into the saved tab state, as one word of the [list of levels](new-work.md#the-agent) beside the conversation id, so that [a resumed conversation keeps it](restart-window.md#the-effort-of-a-resumed-conversation-384) (#384). The record file is removed when Claude ends in the tab, when the shell of the tab starts, and at the start of the app when it is over 30 days old and no saved tab has its id. The record of a closed tab stays until then, so that a tab that is brought back still has it. The age is there because a second window with other tabs can use the same folder. What is read from the conversation file is kept in memory only: the model, the effort, the token counts, and the ids of the answers, to count each once.

## 5. Behaviour (from #209, made exact)

| Case | Inspector | Tab list |
|---|---|---|
| Record with a percentage | MODEL "Opus 5.5 · medium effort". CONTEXT: a gray bar with the percentage, below it "84k tokens in the context" | Mark when the percentage is at or above the limit (section 6) |
| Percentage at or above the limit | The bar and the percentage are amber, with the words "Nearly full" and an icon above | Mark with the percentage |
| Percentage is `null`, tokens from the status line or the fallback | CONTEXT "148k tokens". No bar, no percentage | No mark: without a limit nothing is "nearly full" |
| The model has no effort levels | MODEL has only the name | |
| Record with a cost above 0 | COST "About $4.80", below it "142k input, 38k output tokens". Under half a cent: "Under $0.01". The token line waits until the totals are whole (1.3) | |
| No cost | TOKENS USED "305k input, 71k output" when the totals are whole, else no row. A cost is never guessed | |
| No percentage, no tokens and no cost (a new conversation) | None of the rows, also when the model is known | No mark |
| The program is not Claude, or has ended | None of the rows | No mark |
| Switch Off, or not connected | Fallback only: MODEL, CONTEXT with tokens, TOKENS USED | No mark |
| Subagent answers | The context does not change: the fallback skips `isSidechain` records, and the status line gives the main conversation. The cost covers them (1.4) | No change |
| Broken, half-written or very large file or message | Ignored. The last good value stays until the match rule of section 3 removes it | Same |

The rows stand below SUBTASKS and above CHANGES. The model, the effort and the context of the fallback come from the last 256 KiB of the conversation file, so they are there at once also for a very large file. With both sources, the status line wins while its record matches.

## 6. The limit for "nearly full"

**80 %** (accepted by the owner on 2026-12-22) of the percentage that Claude Code gives. Reason: since v2.1.336 the percentage counts against the auto-compact window, so 100 % is where Claude starts to compact. At 80 % there is room to finish a task or to run `/compact` yourself, and a mark that stays on for most of a long session would be noise. Only a real percentage is compared. A token count alone never marks a tab.

The Inspector colors the bar the same way: gray below 80 %, so that it does not look like the blue bar of TASK, and the warning color from 80 %. The words say it too ("Nearly full"), because color alone is not enough.

## 7. Acceptance criteria and tests

All tests use a stand-in for `claude` and made-up files. No test reads the real `~/.claude` (#183), and the folder of the conversation files is given as an argument.

| Criterion (#209) | Test | Level |
|---|---|---|
| Each point of "Behaviour" | `context_row_percentage`, `context_row_tokens_only`, `context_row_absent_without_data`, `tab_mark_at_limit_only`, `no_mark_for_tokens_only`, `ended_program_clears_value`, `switch_off_shows_fallback_only`, `subagent_does_not_change_number`, `compaction_ends_the_count_of_the_answer_before_it`, `reading_sees_a_compaction_before_a_long_line`, `reading_finds_the_answer_before_a_long_line`, `the_end_of_claude_removes_the_rows_and_the_record` | unit and integration |
| The user's command gets the same input, its output is unchanged | `tap_passes_stdin_stdout_exit_code`, `tap_untrusted_folder_ignores_project_command`, `tap_trusted_folder_runs_project_command`, `tap_trust_of_parent_folder`, `tap_disable_all_hooks_chains_nothing`, `tap_record_written_before_exec`, `tap_user_command_fails`, `tap_user_command_missing`, `tap_without_user_command_prints_nothing`, `tap_trusted_folder_uses_project_command_with_local_first`, `tap_disable_all_hooks_follows_the_precedence`, `tap_trust_of_the_main_checkout_covers_its_worktree`, `tap_a_folder_cannot_claim_to_be_a_worktree`, `tap_a_folder_cannot_bring_its_own_worktree_entry`, `tap_trust_of_a_plain_folder_leaves_out_a_clone_in_it`, `tap_in_a_repository_only_its_root_counts`, `tap_a_link_out_of_a_trusted_folder_is_not_trusted`, `tap_local_settings_stay_in_the_folder_when_the_root_is_not_usable`, `tap_a_repository_in_the_home_folder_keeps_local_settings_in_the_project` | integration with a stand-in command |
| Broken, half-written or very large input changes nothing else; no blocking of the UI thread | `record_broken_json_ignored`, `record_file_larger_than_the_limit_is_ignored`, `record_file_half_written_is_ignored`, `reading_runs_off_the_ui_thread_and_says_only_changes`, `transcript_tail_bounded` | unit and integration |
| `--settings` reaches Claude only with the switch on | `settings_argument_on_off`, `a_new_tab_gets_the_plugin_when_on_and_nothing_when_off`, `the_settings_of_the_tab_reach_claude` (`wt new`), `claude_shim_lets_only_the_status_line_through`, `an_api_key_profile_has_one_settings_argument`. The part of Rush is tested in Rush | unit and integration |
| Record matches the tab | `record_of_other_session_ignored`, `a_changed_record_changes_the_row`, `a_new_shell_drops_the_record_of_the_last_one` | unit |
| Cost and effort (approved design) | `record_takes_only_the_allowed_fields`, `cost_words_are_an_estimate`, `no_cost_is_never_guessed`, `model_without_effort_shows_only_its_name`, `cost_and_token_rows_without_the_status_line` | unit and window |
| Totals of the conversation | `totals_count_each_answer_once`, `totals_leave_out_cache_reads_and_subagents`, `totals_grow_with_the_file`, `totals_are_whole_or_nothing`, `totals_start_again_for_a_shorter_file`, `totals_start_again_for_a_file_cut_in_an_unfinished_line`, `totals_count_an_answer_across_two_steps`, `totals_read_only_what_was_added` | unit |
| Memory of the totals | `totals_keep_no_read_buffer`; `tests/window_memory.rs` counts the bytes of the window for each conversation | unit, window |
| No conversation text is kept | `record_has_only_allowed_fields` | unit |
| A test reads nothing of the user (#183) | `a_window_without_the_folders_reads_and_removes_nothing` | window |
| `docs/inspector.md` describes it | This file, linked from sections 1.1 and 8 of `docs/inspector.md` | review |

## 8. Design and approval

Artboards on the canvas "Rusterm Design" (https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy), on the page "Current: Main window" since #215:

- [Inspector: model, effort and cost](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Next-context-inspector-model), approved by the owner on 2026-12-22 for 0.8.0. It replaces [the first Inspector artboard](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Next-context-inspector).
- [Tab list](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Next-context-tab-list), accepted on 2026-12-22 and not changed.
- [Switch Off](https://claude.ai/artifact/1hWafRMdBVZFFcFcoskNNy#artboard-Next-context-switch-off) was not drawn again and is on Archive. The Inspector follows the card "No percentage" of the approved artboard.

Decided by the owner on 2026-12-22: the limit of 80 % (section 6), the fallback with the switch Off (2.3), only a real percentage marks a tab, and the cost is shown, with the tokens as an addition. The last one changes #209, which listed the cost as not in scope.

Every paired Rush version passes `RUSTERM_CLAUDE_SETTINGS` as `--settings` (rush#212), so a tab is connected when Rush starts Claude. A tab with a `--settings` argument of the user, or with a shell that is not Rush, stays with the fallback.

## 9. Not in scope

Codex and agy, rate limits (#209), and the cost of tabs without the status line. Related: #63.
