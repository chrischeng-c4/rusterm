## Locate the right workspace and tab

Use the current tab's status to verify `$RUSTERM_WORKSPACE`, which records the name at launch. The user may have renamed the workspace or switched focus. Use `pwd` for the working directory of your command. Outside Rusterm there may be no caller tab. If the socket is unavailable, report that instead of guessing a target.

Example commands below use the workspace `platform`, its repository `api` and tab ID `12`. Substitute verified values. Run only the steps needed for the request.

```sh
rusterm ws list --json
rusterm ws discover platform --json
rusterm tab list --ws platform --json
rusterm tab status 12 --json
```

Discovery lists repositories or worktrees and their open_session_ids. A tab's session_id is a Rusterm number (including 0), distinct from its index, display name and claude_session_id. Skip null IDs. If a name is ambiguous, resolve the workspace, path and branch first.

A tab can have a name (`session_name`): `rusterm tab rename 12 api-check` sets it, `tab open --session-name` gives it at the start, and `msg send` and `tab send` take it as `<tab>`. Renaming types nothing into the agent. See [pane-names.md](pane-names.md).

## Open a workspace, shell or worker

Creating a workspace also opens its first shell. Use an existing directory. Use `--bg` to preserve focus. The following are alternatives.

```sh
rusterm ws create ~/repos/platform --name platform --bg --json
rusterm tab open --ws platform --cwd ~/repos/platform/api --reuse --bg --json
rusterm tab open --ws platform --cwd ~/repos/platform/api --agent claude --session-name api-check --bg --json
rusterm tab open --ws platform --cwd ~/repos/platform/api --agent codex --prompt-file task.md --bg --json
```

Use `rusterm tab open --cwd <dir> --agent claude|agy|codex` (or MCP `rusterm_open_tab` with `agent`) to start an interactive agent in a folder that already exists (including a linked worktree or a plain non-Git folder): it shares `wt new`'s validation, private argument handoff, `--no-server`/`--no-daemon`, start hook, and wait/failure reporting without running `git`. It requires an existing `--cwd` and cannot be combined with `--cmd`, `--reuse`, `--worktree`, `--branch`, or `--base`.

For a new isolated worktree and branch from `origin/main`, use `rusterm wt new` below. For a raw shell command or reusing a worktree via `tab open`, `--worktree api-check --branch feat/api-check --base main` and raw `--cmd 'claude --name api-check'` remain available without `--agent`.

`--cmd` submits shell input immediately, even with `--reuse` on a matching live tab. Avoid combining them. A saved Claude tab that has not started resumes its conversation with `--reuse`, and refuses `--cmd`; its session_id is null at first, so use the returned tab_id. Never construct commands from untrusted text. Opening a tab does not prove the worker is ready.

## Start a separate piece of work

`rusterm wt new <name>` makes a new worktree and branch from the latest `origin/main`, opens a tab in it and starts `claude` (default), `agy` or `codex` (`--agent claude|agy|codex`) with a first task. It never reuses a folder or a branch. See [new-work.md](new-work.md).

```sh
rusterm wt new fix-login --model sonnet --effort medium --prompt-file task.md --bg --json
```

`--effort` is `low`, `medium`, `high`, `xhigh` or `max` for `claude` and `agy`. For `codex`, `--effort <level>` accepts lowercase letters and maps to `-c model_reasoning_effort=<level>`; it is refused only when a fresh catalog knows the model and excludes that effort, otherwise allowed with a warning. Inspect available models and efforts with `rusterm agent models [--agent claude|agy|codex] [--refresh] [--json]` (see [agent-catalog.md](agent-catalog.md)). For example: Haiku 5.5 `medium` for most work, Sonnet 5.6 `medium` for work that needs judgment, Opus 5.6 `low` for the few hard tasks.

Write a task that stands on its own: the goal, the files, and what "done" means. Afterwards check the tab with `rusterm tab read <id>`.

## Hand interactive input to the user

A pipe can supply ordinary stdin. A password prompt that disables echo needs a terminal (TTY). If a command failed, check for partial effects before retrying. For a user-requested interactive command, use a temporary foreground tab. In Claude Code the user can run this in `!` mode, replacing `tool login` with the intended command.

```sh
rusterm tty -- tool login
```

The calling command waits for a short status and the exit code. The user enters credentials directly in the new tab. Keep secrets out of chat, command arguments and session messages. Input and output stay in the temporary tab. Closing it cancels the command. If interrupted, check the outcome before retrying.

Older versions can open a regular tab with `rusterm tab open --cwd "$PWD" --cmd 'tool login'`. Omit `--reuse` and `--bg`. This fallback returns immediately. Do not read back the login tab.

## Ask the user to choose

For a decision that is the user's, show choices in the Tab Inspector's `Questions` section with the MCP tool `rusterm_ask_user`, or with the command:

```sh
rusterm ask <<'JSON'
{"questions":[{"name":"Login","question":"Which sign-in?","options":[{"label":"Google","recommended":true},{"label":"Email"}]}]}
JSON
```

It waits for the answer and prints it as JSON. A result `asked_back` means the user wants an explanation first: answer in a few sentences and ask again with the same tool. A result `not_answered` with `reason: "stopped"` means the user closed the question and wants you to end your turn and wait. Never ask for a permission this way: an answer, `asked_back`, and `not_answered` approve nothing. The format and the limits are in [ask-user.md](ask-user.md).

## Coordinate with an authorized worker

Check the program, status, exit and task_summary. A saved Claude tab that nobody has shown since the start has the status `not_started` and no session number: name it by its name or its tab id. It has nothing to read. `msg send` and `tab send` start it in the background and answer at once with `starting`: the text follows when Claude is ready. `rusterm msg history` says whether a message was `delivered` or `failed`: after 60 seconds, plus about 5 seconds for each text that waits before it. A text of `tab send` is there only when it failed. Do not send it a second time before that. A message that is not in the history after a restart of Rusterm was not sent, or nobody knows: look at the tab first. `Claude has not reported in this tab` or `its conversation was not resumed` means that a shell would get the text: look at the tab, and do not try again blindly. If needed and authorized, read only enough output to confirm the intended agent is ready for a message. Never send tasks to a shell, a busy agent or a permission prompt.

```sh
rusterm tab status 12 --json
rusterm tab read 12 --lines 20 --json
rusterm msg send 12 'Check the API tests and report the failures.' --json
rusterm msg history --session 12 --limit 5 --json
```

Each entry in `msg history --json` (and the `rusterm_message_history` MCP tool) includes `sent_at_ms` (Unix milliseconds when the message was sent).

Messages include a sender label. When the user has a draft in the input box of Claude Code, Rusterm puts it aside, sends the message alone and sees that the draft comes back. The command answers when that is done, after 15 seconds at most. Delivery does not mean the task finished.

## When you do not know whether a command was carried out

On a busy Mac an answer can be late or missing although the command was carried out. A command waits up to 60 seconds, and says `still waiting` on stderr once; do not end it earlier. Check the exit code of every command that changes something:

- `0`: carried out. With `--json` stdout has the result. After `msg send`, read the `status` of each delivery as well. `tab send` to a tab that only starts also ends with 0 and has `"starting": true`: the text follows when Claude is ready, and it can still be dropped later. `msg history` has it then, as `failed`.
- `1`: not carried out, and the error says why and what is left. `2`: the command line was wrong.
- `3`: **not known.** With `--json` stdout has `{"outcome": "unknown", "error": "..."}`. An MCP tool returns an error with `outcome` `unknown`.

After `3`, never send the same command again at once: it can open a second tab or type a text twice. Wait some seconds, look, and try again only when it is clear that nothing happened.

```sh
rusterm tab list --json
rusterm msg history --session 12 --limit 5 --json
rusterm tab read 12 --lines 20 --json
```

- After `tab open`, look for the folder in `tab list`. With `--worktree`, git can still be at work: `git worktree list` shows it, and `tab open --reuse` with the same worktree takes the tab that is there.
- After `msg send`, look for the message in `msg history`. A message that is still on its way is not in it, so look at the tab too.
- After `tab send`, read the tab. When you still cannot tell, tell your user and do not send it again.

A command that only reads can always be asked again.

## When a message was not sent

Check each delivery. `failed` means that the message was not submitted, and `reason` says why. With `"outcome": "unknown"` beside it nobody knows: look at the tab, as above. `tab send` gives the reason as an error.

- A question that waits, a draft with another one stashed, any draft in a `codex` or `agy` tab, shell mode, or a half written line in another reporting program: the user is busy in that tab. Wait some minutes and try again, or tell your user. Do not answer the question and do not clear the box.
- What the user typed last is not to be seen in the input box yet: the agent is slow, or the key never entered the box (for example a command in a full-screen view, a key answering a survey or menu, or a command in the normal mode of vim). Nothing was typed. For `tab send`, wait 10 seconds and send it again; `msg send` stays `queued` with this reason and tries again after 10 seconds. For Claude Code, several lines with `--no-enter`, and a message for a box with only blanks, can need 60 seconds.
- The input box cannot be read: look at the tab with `tab read`. Do not get around it with `--no-enter`; that would write into the draft.
- `the message was not typed`: nothing of it is in the box. Look at the tab with `tab read` before you send it again: the program may be busy. A blank can be left in the box; the answer says so, and the next message removes it.
- `the program did not show that it still takes input`: the text is in the box without an Enter, and the program can still take it. Do not send it again; tell your user.
- `the input box could not be read after the message was typed`: nobody knows what became of it. Look at the tab with `tab read`, and do not send it again before.
- The box does not hold exactly the message, or still has it after Enter: it may stand there unsent. Do not send it again; tell your user.
- `draft` is `stashed`, or the reason says so: tell the user that `Ctrl+S` brings the draft back once the box is empty.

For deliberate terminal input, `rusterm tab send 12 'draft text' --paste --no-enter --json` types without a look at the input box and omits the final Enter. It answers when the text is written. Several lines for an empty box of Claude Code are the exception: Rusterm looks first whether the box reacts, and says so when it does not. Keys go the same way: `rusterm tab send 12 $'\e' --no-enter` presses Escape, which interrupts Claude Code. Even pasted input can have side effects.

`msg send` waits by default when the target agent is `Running` or `Waiting`: it returns `queued` with an `id` (exit `0`) and hands the message over via `src/deliver.rs` after the turn ends. Use `rusterm msg queue` (read-only) to list messages waiting for your own tab, `rusterm msg next` (removes the message, sets history to `taken`) to take the next one between tasks, and `rusterm msg withdraw <id>` (sets history to `withdrawn`) to cancel a message you sent that is still waiting. Recheck status at reasonable intervals with a deadline. Confirm the actual result before reporting success. In this version `tab wait` returns a snapshot and `--when-idle` stays valid as the default.

Use `rusterm tab focus 12` or `rusterm ws select platform` only to bring the requested target forward. Closing a tab can end work. See `rusterm help tab` and `rusterm help ws` for management commands.

## Profiles and new tabs

Use `rusterm profile current --json` for the current profile, its new-tab default, and its role defaults (`console`, `worker`, `reviewer`, `planner`). Pass `--role console|worker|reviewer|planner` to `rusterm wt new` or `rusterm tab open --cwd <dir>` (or MCP `role`) when a role is requested; flags override profile defaults, and changing `--agent` drops the role's model and effort. `--role planner` writes files and is not a read-only role (it reports `read_only: false`). `--role reviewer` runs read-only when its agent supports it (`claude` with unpiped `gh pr view`/`diff`/`checks`, and `codex` via per-session MCP server `rusterm_reviewer` with local `git diff` and no `gh` unless Codex rule files contain an `allow` rule outside the short read-only list in `src/roles.rs`, reporting `read_only: true`) and refuses unsupported agents (`agy`) unless the user explicitly asks for `--writable` (MCP `writable: true`, reporting `read_only: false`); agents must never pass `--writable` on their own. For a read-only Codex reviewer, `console` names the branch and commit. Agents do not change profile role defaults on their own. Use `rusterm tab status "$RUSTERM_SESSION_ID" --json` for the actual tab binding. Calls from a managed terminal follow its original profile even when the GUI switches. External clients can list profiles and use `rusterm profile select Work`. Changing profile changes the visible GUI.

With an explicit user choice, pass `--auth-source oauth` or `--auth-source api_key` to `rusterm tab open` in a custom profile. Keep keys out of commands, prompts and session messages. The user can add credentials in Profile settings. New worktrees follow the workspace's `worktree_layout`. Use `rusterm ws update --worktree-layout alongside` to put the next checkout beside the main checkout.

## Plan an issue before work starts

A `planner` looks at an issue before a worker starts and reports whether it is ready to build or needs more detail or design. It also writes, corrects, and publishes issues: it shows the draft first, the owner agrees, and then it publishes. It never closes issues and never publishes one the owner has not agreed to (this is a task instruction, not enforced by Rusterm). `console` and `worker` sessions send their issue wishes to the `planner` instead of writing issues themselves; workers deliver a PR/MR and do not write issues. The `planner` also makes the screen designs in Folio, and the owner approves them before tests and code. Because it writes files (such as Folio designs) and uses `gh` for issues, `planner` is not a read-only role; it reports `read_only: false`.

Ask:

- Are the goal and scope clear, including what is out of scope?
- Are there acceptance criteria that a test can check?
- Which existing files, docs, or decisions apply, and do any open issues or pull requests overlap or block it?
- Are there design choices or trade-offs that belong to the owner?
- Is anything ambiguous, conflicting, or missing (compatibility, error handling, or migration rules)?

End with exactly one verdict:

- `ready`: a worker can start now.
- `needs detail`: missing facts, acceptance criteria, or scope boundaries.
- `needs design`: an architectural or owner decision is needed before coding.
- `blocked`: waiting on another issue, pull request, tool, or prerequisite.

For an issue that is `ready`, also write the task for the worker so the console only hands it over:

- **goal**: what the change achieves
- **files**: what to read and change
- **limits**: what not to touch or change
- **what done means**: the acceptance criteria and checks to run
