# One name for each pane

Issues: #471, #490. Code: `src/pane_name.rs`, `src/lib.rs` (`rpc_msg_send`).

A **pane** is one terminal in a tab (the word of iTerm2 and tmux). Today a tab has exactly one pane. A pane can have a name. The name belongs to Rusterm, not to the agent, and is the same for `claude`, `agy`, `codex` and a shell. With one pane the tab shows the name of its pane; a split view will show the name of the pane in use.

## Giving a name

| Way | Who gets it |
|---|---|
| `rusterm wt new <name> [--session-name <name>]` | every agent; without the option the name is `<workspace>:<name>`, with a number when an open tab has it |
| `rusterm tab open --session-name <name>` | the new tab, also with `--reuse`. A window older than this ignores it and says nothing |
| `rusterm tab rename <tab> <name>` (MCP `rusterm_rename_tab`) | a tab that is open |
| `/rename` in Claude Code | the pane it runs in |
| Another name typed in the Start Claude field of the Inspector | a pane that Rusterm named, when Start is pressed |

Claude Code still gets the name at its start (`claude --name=<name>`, in `wt new`). Nothing is ever typed into an agent to change a name. So a name set with `tab rename` does **not** change the name that Claude Code keeps for its conversation, and `claude` outside of Rusterm still shows the old one. When the two differ, Rusterm shows the latest.

## The latest change counts

Rusterm does not compare times. It remembers, for each pane, the name that Claude Code last showed and for which conversation:

- The same conversation shows **another** name: that is a `/rename`, and it is the latest change.
- The same name again, or no name: nothing changed.
- A name that nobody gave does not count. Claude Code writes `<folder>-xx` with `"nameSource": "derived"` when a conversation has no name; such a name replaces no name set in Rusterm, and no name that the same conversation has. A name that came from Claude Code belongs to its conversation: when the pane gets another one, that name goes and the new conversation's name counts, a made up one too. Without the field, or with a value that Rusterm does not know, the name counts as given, so that a `/rename` in such a Claude Code still reaches the pane.
- **Another** conversation (a start, `/resume`, `/clear`): a pane that Rusterm named keeps its name. A pane that Rusterm never named takes the name of the conversation, as before.

A pane that Rusterm named keeps the name when its agent ends, and after a new start of the window or of `rustermd`, a reopened tab and a resumed conversation. A name that came only from Claude Code goes with its conversation, as before.

Limits:

- A `/rename` to the name that Claude Code already has changes nothing that Rusterm can see. A pane that was renamed with `tab rename` in between keeps that name.
- The order is the order in which Rusterm sees the changes. A `/rename` that was not yet read when `tab rename` ran counts as the later one.

## What a name may be

At most 128 bytes, no control characters, no line or direction marks, no character that cannot be seen (allowed are a zero width joiner between two pictures and a non-joiner between two letters that are not ASCII, as in Persian), no space at the start or end. Refused too: a number or a tab id (a command would take it for that), and `@all`. A name may start with `-`; give it as `--session-name=-x`, or `rusterm tab rename <tab> -x`. A temporary TTY tab cannot be renamed. The Start Claude field of the Inspector refuses such a name too. A name is only ever passed to another program as one argument or as JSON, never as part of a line that a shell reads.

## Finding a pane by its name

`tab send`, `msg send` and the other commands that take a `<tab>` accept the whole name, also one with a `:` in it, and still accept `<workspace>:<folder>`. When two panes answer, the command stops, lists both with their `session_id` and types nothing. It never picks one.

A name that reads as a flag goes after `--` (options stand before it: all that follows is a word), in `msg send` and in every `tab` command that takes a `<tab>`: `rusterm msg send -- -x "text"`, `rusterm tab close -- -x`, `rusterm tab rename 3 -- -x`.

## Where the name is shown

Tab list, Go to tab, Inspector, tab settings, notifications, `tab list`, `tab status`, `tab closed`, and `msg send` / `msg history`. The JSON field is `session_name`, as before.

A notification is headed with the name of the pane, or the folder name when it has none. When two panes have the same name, the second line starts with the workspace.

A message sent with `msg.send` (#490) heads its text with `[Message from <name> (#<id>)] `, using the current name of the sending pane in the same profile (the same `session_name` that `tab list` shows for `from_session_id`). An explicit `from_label` takes precedence over the pane name and keeps its full length (only leading/trailing whitespace, line breaks, control characters and direction marks are stripped; pane names keep their 128-byte limit). When the sending pane has no name or `from_session_id` is not found in the same profile, it keeps `rusterm` (`[Message from rusterm (#<id>)] `); a call without `from_session_id` (from outside) keeps `[Message from rusterm] `. If nothing remains after stripping unsafe characters and whitespace, it falls back as if empty. Message history (`msg.history`) stores the resolved `from_label` from the time of sending, so it matches the delivered header and keeps that name even if the sending pane is renamed later. No new UI is added.

## Which id each part uses

| Part | Id |
|---|---|
| `tab rename`, `tab open --session-name`, finding by name | `session_id` (the pane) |
| `msg.send` sender name | `from_session_id` (the pane, in the same profile) |
| What Claude Code reports about its name | `session_id` (the terminal the process runs in) |
| `workspaces.json` | the entry of the tab, by `tab_id`; with one pane the two are the same place |

New code asks for a name by `session_id`. A split view then needs no second change.

## In the file

A tab in `workspaces.json` keeps `session_name` and two fields that an older version ignores and leaves out at its next save: `named_here` and `claude_name` (the conversation and its name, as last seen). After an older window saved the file, a new one treats the name as one that came from Claude Code.

## Not there yet

No control in the window changes a name; it is drawn on the design canvas first.
