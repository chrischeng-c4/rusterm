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

Rusterm does not compare times. It remembers, for each pane, the name that Claude Code last showed, which conversation it belonged to, and its source (`claude_name`).

Claude Code names have three sources (`nameSource`):

- **made up** (`derived`): `<folder>-xx` when a conversation has no name.
- **automatic** (`auto`): a title written by Claude Code itself.
- **given**: everything else (`user`, a missing field, or an unknown value), so a `/rename` still reaches the pane.

What a name from the Claude Code of the tab does:

| The name of the tab now | made up | automatic | given |
| --- | --- | --- | --- |
| Set in Rusterm (also taken away with `clear_name`), first look at a conversation | stays | stays | stays |
| Set in Rusterm, the same conversation shows another name | stays | stays | changes (a `/rename`) |
| None, never named in Rusterm | taken | taken | taken |
| From the same conversation, made up | stays | changes | changes |
| From the same conversation, automatic | stays | changes | changes |
| From the same conversation, given | stays | stays | changes |
| From another conversation, never named in Rusterm | taken | taken | taken |

- The same name again with the same source, or no name: nothing changed.
- An automatic title that is skipped is not remembered as a `/rename`, so a later `/rename` still counts, including one to the same words once Claude Code writes it as given.
- A name that came from Claude Code belongs to its conversation: when the pane gets another one, that name goes and the new conversation's name counts.
- **Inner `claude`.** When another agent sits between a `claude` process and the tab's shell — another Claude Code (interactive, `-p`, or a background job), `agy`, or Codex (including under `node`) — that `claude` is inner and changes no name, neither with a title, `--name`, or `/rename`, nor when it starts or ends. This applies to tabs with and without a name from Rusterm. A `claude` started directly in a shell, by a script or `Makefile`, after an earlier `claude` or `agy` ended or was stopped with Ctrl+Z, via `claude attach`, or directly behind a wrapper such as `node` that is the agent itself is not inner. If the way up to the shell cannot be read (for example because a process just ended), the name stays as it is for that look and nothing is remembered, so the next look decides.
- Inner detection governs both the name and the conversation of a tab: an inner `claude` is skipped where the conversation is found ([window-and-rustermd.md](window-and-rustermd.md#which-claude-code-is-the-tabs-558)).

A pane that Rusterm named keeps the name when its agent ends, and after a new start of the window or of `rustermd`, a reopened tab and a resumed conversation. A name that came only from Claude Code goes with its conversation, as before.

Limits:

- A `/rename` to the name that Claude Code already has changes nothing that Rusterm can see. A pane that was renamed with `tab rename` in between keeps that name.
- The order is the order in which Rusterm sees the changes. A `/rename` that was not yet read when `tab rename` ran counts as the later one.
- While an inner `claude` runs under an outer Claude Code, Rusterm skips the inner one and still finds the outer Claude Code, so a `/rename` in the tab's own Claude Code counts at once ([window-and-rustermd.md](window-and-rustermd.md#which-claude-code-is-the-tabs-558)).
- A name that was lost before this change does not come back.

## What a name may be

At most 128 bytes, no control characters, no line or direction marks, no character that cannot be seen (allowed are a zero width joiner between two pictures and a non-joiner between two letters that are not ASCII, as in Persian), no space at the start or end. Refused too: a number or a tab id (a command would take it for that), and `@all`. A name may start with `-`; give it as `--session-name=-x`, or `rusterm tab rename <tab> -x`. A temporary TTY tab cannot be renamed. The Start Claude field of the Inspector refuses such a name too. A name is only ever passed to another program as one argument or as JSON, never as part of a line that a shell reads.

## Finding a pane by its name

`tab …`, `msg send`, `ask --to`, and the corresponding MCP tools all look up a `<tab>` selector with one shared order (`src/find_tab.rs`). Numbers, names, and workspaces always stay within the selected profile; for an external caller without `profile_id`, a tab UUID (`tab_id`) can still target a tab in another profile.

1. **Tab number** (`session_id`, e.g. `19`). Never falls through if missing.
2. **Tab UUID** (`tab_id`, in any letter case). Never falls through if missing. When sending text (`tab.send` / `msg.send`) to a conversation that is being reopened, `reopening_target` still resolves its `tab_id`.
3. **Whole `session_name`** in any workspace of the profile (including names with a `:` inside, and legacy unprefixed names until step 2b prefixes all tabs).
4. **Short name** in the caller's workspace: matches `<workspace>:<name>` (and `<name>`). When called from outside with no caller workspace, matches a short name after the first `:` across the profile when unique.
5. **Folder**: `<folder>` in the caller's workspace (or across the profile from outside), or `<workspace>:<folder>` in the named workspace.

The first step that matches decides. Letter case and invisible characters are ignored, and within a step an exact match wins over a folded match. If two or more panes match in the same step, the command stops with `ambiguous_target`, lists every match with its real name and number (or `tab_id` when not started), and types or sends nothing.

- **Never crosses workspaces for a short name or folder.** When a caller in a tab asks for a name that is not found in its own workspace, the error lists matching tabs in other workspaces with their real name (never synthesizing `<workspace>:` for a legacy unprefixed `session_name`, listing workspace and number separately instead) and number/id, and nothing is typed or sent.
- **Caller workspace comes from the calling tab** (matched by its workspace index, safe even if two workspaces temporarily share a name), not from the name passed on the command line (including after a workspace rename). Without a known calling tab, the `caller_workspace` parameter counts as before.
- **`ask --to`** uses the same lookup order across non-exited tabs in the profile (keeping its numeric and UUID checks first) and still accepts only the caller workspace's live console tab.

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

A tab in `workspaces.json` keeps `session_name` and two fields that an older version ignores and leaves out at its next save: `named_here` and `claude_name` (the conversation, its name, and an optional `source` omitted when given, as last seen). Older files without `source` treat the remembered name as given; older versions reading a new file ignore `source`. After an older window saved the file, a new one treats the name as one that came from Claude Code.

## In the window

A double click on the name in the tab strip makes it a text field in its place, with the whole name selected and its start in view. A single click selects the tab as before. A double click on another part of the tab opens nothing. While the field is open nothing reaches the terminal.

- Enter or Tab keeps the new name, Esc the old one, and the keyboard goes back to the terminal.
- A press elsewhere keeps the name, closes the field and does nothing else: a second click selects another tab, or presses a button. While an input method composes, the first press only drops the composed text, and the next one closes the field.
- Command with an arrow moves in the field, and shows no other tab or workspace.

The second click of a double click belongs to the tab that the first one was on, although the strip moves in between: it opens that tab's name and closes no tab. A double click on an x closes one tab.

Tab settings has a field **Name** above the feature flags. The name is kept on Enter and on Close; Esc closes and keeps the old one. The dialog stays with the tab that it was opened for, also when `tab focus` shows another.

- Left empty, the tab shows its folder again. A later `/rename` in Claude Code gives it a name again.
- A field that was not changed changes nothing, so a name that arrived while it was open stays.
- A name that another tab answers to, also by its folder, is allowed. Tab settings says so: a message by that name asks which one.
- A name that is not allowed (see above) is not taken, and is not cut short. The field in the strip stays open with an amber frame until Enter takes a name, Esc leaves or a press elsewhere closes it; Tab settings says why.
- The edit ends when its tab is closed or another tab is shown; the strip keeps what was typed, when the tab is still there. This also happens when `rusterm tab focus` shows another tab while somebody types: the next keys go to that tab's terminal.
- Settings or another dialog over Tab settings keeps what its field holds, as Close does.

## Workspace names

Issue: #561 (step 1). Code: `src/unique_names.rs`, `src/dialog.rs`, `src/new_workspace.rs`, `src/shell_commands.rs`, `src/lib.rs`.

Workspace names are unique across **all** profiles of the window, ignoring letter case and invisible characters (reusing `strip_invisible` from `src/pane_name.rs`), and may not contain `:`.

### Rules

- **Explicit name** (dialog, `workspace.create`, `workspace.update`, MCP): trimmed, control characters become `?`. Rejected when it contains `:`, exceeds 64 bytes (unless keeping or only changing letter case of the workspace's own current name), or matches another workspace in any profile:
  - `A workspace name cannot have a colon.`
  - `This workspace name is too long.`
  - `Another workspace is called “<existing>”.` (same profile)
  - `A workspace in the profile “<profile>” is called “<existing>”.` (other profile)
- **Automatic name** (folder default, cleared name, `copy_workspaces`, `close_workspace` fallback `~`, `attach_unlisted`, dialog preview): replaces `:` with `-`, falls back to `home` when empty, cuts at a whole UTF-8 character within 64 bytes, and appends `-2`, `-3`, … when taken.
- **Dialog behavior**: while the Name field follows the folder, it shows the next free name. When an explicit name is refused, the dialog stays open with an amber frame, the warning text below Name, and Save/Create disabled until the text changes. Neither a shell nor a workspace change happens on refusal.
- **Running tabs**: when the CLI fills `workspace` or `caller_workspace` from `RUSTERM_WORKSPACE` instead of an explicit flag, it passes `workspace_from_env` / `caller_workspace_from_env`, and the window resolves `_caller.session_id` to the workspace that currently holds that tab.

### First-start repair and `names-changed.json`

On start, after both `reattach_from_daemon` and `restored` have built the full window state and before any tab starts a shell, `unique_names::apply_first_start_repair` repairs any workspace name with `:` (replaced with `-`) or duplicates across profiles. A name that is already valid and stands alone always stays wherever it appears in the list (for example `a:b` before `a-b` becomes `a-b-2`, and `api`, `api`, `api-2` keeps `api-2` and renames the second `api` to `api-3`); for duplicates the first stays. Older names longer than 64 bytes are kept intact.

`workspaces.json` keeps its existing schema with no new field and no version bump. When repair is needed and the file is writable:

1. Write a backup copy beside `workspaces.json` (`workspaces.before-unique-names.bak`, or `.bak.2`, `.bak.3`, … when an existing copy differs; never overwrite).
2. Set aside any unreadable `names-changed.json` as `names-changed.json.bad` (or `.bad.2`, …), then write `names-changed.json` (mode `0600`, atomic rename) with `"pending": true` on the new entries.
3. Apply the renames and flush `workspaces.json` (reverting in memory if flushing fails).
4. Clear `"pending"` and rewrite `names-changed.json`.

If `workspaces.json` is not writable or left alone, no workspace is renamed and an error is written to `stderr`. While a workspace entry is pending, it also records `pending_workspace_tabs` (the workspace's tab IDs) so the next start clears `pending` only when that same workspace holds `new`; doubtful pending entries (without proof or whose `new` name was taken by another workspace) are dropped, and `pending_workspace_tabs` is removed once finalized. If a flush times out, memory reverts to the old names while `names-changed.json` keeps `pending: true`; if the queued flush still lands on disk afterwards, the next start verifies the new names and clears `pending`. When there are no faults and no pending entries, no file is written.

`names-changed.json` format (version `1`):

```json
{
  "version": 1,
  "changes": [
    {
      "kind": "workspace",
      "profile": "Work",
      "old": "docs",
      "new": "docs-2",
      "why": "taken"
    }
  ]
}
```

Fields: `kind` (`"workspace"` or `"tab"`), `profile`, optional `tab_id` (for tabs), `old`, `new`, `why` (`"taken"` or `"colon"`), and optional `pending` (`true` only while the rename has not yet been flushed to `workspaces.json`). The user-facing notice that consumes this file is step 3 of #561.
