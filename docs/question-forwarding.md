# Question forwarding to the workspace console

Issue #499, part of #466. Builds on top of the keyboard and layout changes in #498.

Owner-approved behavior (2026-12-29; all three agents use Folio for UI design, and #466 / #499 are approved in Folio project **Rusterm Design** as `design-rusterm-ask-flow-466` v1 and `design-rusterm-ask-forward-499` v1): **if a workspace has a live console tab, worker questions route to that console automatically; otherwise they stay in the asking tab**. Each workspace configures its console once. The user can stay in the workspace console (for example, a Codex console receiving questions from `agy` worker tabs) and answer incoming original questions in order without forwarding each question by hand.

Each request reuses the existing `ask.user` request token (`_ask`) and held caller reply connection. Every answer or dismissal returns **exactly once** to its own original caller in the unchanged result format (`answered` or `not_answered`). The console agent never reads or repeats the question, and nothing is typed into any terminal.

## Workspace console designation, switching and unsetting

Each workspace has at most one designated console tab:

- **Tab menu**: a tab's context menu offers **Set as console** and **Unset console** (`src/view.rs`). All user-facing copy stays in plain language and never displays internal identifiers such as `tab_id`, UUIDs, or IPC/RPC error codes.
- **Stable storage**: persisted per workspace in `workspaces.json` as an optional `console_tab_id` (the tab's UUID `tab_id`, ignored by older versions). Renaming the tab (`tab rename`, `/rename`) or reopening/restarting the window keeps the designation valid.
- **Default when unset**: when `console_tab_id` is unset, Rusterm resolves the **unique live tab** named `<workspace>:console` in that same workspace and same profile.

### Fallback rules (never guess, never open a tab)

| Situation | Where the question appears |
|---|---|
| Designated `tab_id` is live in the same workspace and profile | Routed to the designated console |
| Unset, and exactly one live tab matches `<workspace>:console` in the same workspace and profile | Routed to that unique console |
| No console designated and no unique live `<workspace>:console` | Stays in the caller's tab |
| Two or more live tabs match `<workspace>:console` (ambiguous) | Never guesses; stays in the caller's tab |
| Designated `tab_id` is closed, `not_started`, or a temporary `rusterm tty` tab | Never starts a program or opens a tab; stays in the caller's tab |
| The workspace console itself asks a question | Stays directly in the console tab (no self-forwarding waiting strip) |
| Target belongs to another workspace or another profile | Ignored for auto-routing; refused for explicit `--to` / `to` |

## Entry points and explicit target rules

| Entry point | Behavior |
|---|---|
| CLI `rusterm ask [--timeout SECONDS]` (no `--to`) | Routes automatically to the workspace console when available; otherwise stays in the caller's tab |
| MCP `rusterm_ask_user` (no `to`) | Routes automatically to the workspace console when available; otherwise stays in the caller's tab |
| Claude Code `AskUserQuestion` hook (#469) | Routes automatically to the workspace console when available; keeps hook wait/timeout and `updatedInput` return format |
| Manual **Forward to console** on a worker's local panel | Shown when an unambiguous live workspace console exists (for example, the console appeared after the worker asked locally). Moves only to that same workspace's console; `Esc` cancels while keeping the draft, custom text and panel focus |
| Explicit `rusterm ask --to <tab>`, MCP `rusterm_ask_user` `to`, RPC `ask.user` `to` | Accepted **only** when `<tab>` resolves unambiguously to the caller's same-workspace live console (or the console itself when it is the caller) |

Any invalid explicit target (another worker tab, another workspace, another profile even by UUID, ambiguous equal names, `not_started`, temporary `rusterm tty`, or `@all`) is rejected immediately before showing any panel (`rusterm ask` exits 1, MCP `isError: true`, `outcome: "not_done"`) and sends no answer.

Once a question is in the workspace console, the panel does not show a **Re-forward** control.

## Request ownership, state preservation and lifecycle

Each live request keeps its existing `_ask` token and original reply sender, and tracks two separate tab identities:

- `origin`: the immutable tab whose caller holds the open reply connection.
- `answering`: the single tab allowed to display answering controls and submit or dismiss the answer.

Only one panel can answer a request at any time. Every ownership change atomically updates `answering` and bumps the replacement guard (500 ms click guard) and generation so stale events cannot act on a moved, returned, dismissed, or cancelled request.

### Preserved state

Moving or returning a question preserves:

- All questions and their original order.
- Each question's `name`, prompt text, `multiple` flag, options, descriptions and `recommended` flags.
- Selected options for every question.
- Custom answer text (up to 2000 characters).
- Completed steps and the current step, including review and edit-from-review state.

### Atomic lifecycle transitions (no stranded or duplicate requests)

| Transition | What happens |
|---|---|
| Console tab closes while callers wait | Every unanswered forwarded request (`origin != console`) returns atomically to its own `origin` tab with draft and custom text intact, plus a return notice. The console's own local requests end with `tab_closed` per [ask-user.md](ask-user.md). If the user is typing in another still-open tab, keep that tab selected and keep focus in its terminal |
| Workspace console switched (Tab A → Tab B) | Every unanswered forwarded request from other tabs on Tab A moves atomically to the back of Tab B's FIFO queue (preserving drafts and order, updating waiting status, never stealing terminal focus). Tab A's own local questions stay on Tab A |
| Workspace console unset (Tab A → none) | Every unanswered forwarded request from other tabs on Tab A returns atomically to its own `origin` tab with draft and custom text intact so nothing stays stranded on a non-console tab. Tab A's own local questions stay on Tab A |
| Origin tab closes, or caller cancels, times out, or exits | Only that caller's request is removed everywhere immediately; other queued sources stay untouched |
| User clicks **Close** (`Tell the agent to stop`) on one active question | Opens a confirmation bar first (**Keep the question** has focus; `Esc` keeps it). Confirming **Tell it to stop** sends `{"result": "not_answered", "reason": "stopped", "next": "..."}` only to that request's original caller, removes it everywhere, leaves remaining queued questions intact in FIFO order, and arms the 500 ms replacement guard |
| User submits an active question | Sends `{"result": "answered", "answers": [...]}` **exactly once** only to that request's original caller, shows brief confirmation, and advances the queue |
| Window restarts | In-flight requests are lost and callers receive an error, matching [ask-user.md](ask-user.md). Each workspace's `console_tab_id` designation persists |

### Queueing and limits

- Incoming forwarded requests append to the back of the console's FIFO queue without overwriting existing questions (including the console's own local questions).
- Limits apply per originating caller and across the window:
  - At most **4** pending requests originated by any single caller tab.
  - At most **64** active questions across the entire window (each routed or forwarded request counts once).
  - The workspace console's centralized queue is **not** capped at 4 total, so it can collect requests from multiple worker tabs at once.

## Screens, keyboard and focus

- **Console answering panel**: displays the pending queue count (`Pending 1 / N`), source tab label, subtle preview of the next queued source when more than one request waits, and a **Close** button. Avoids repeating duplicate agent descriptions and never shows a **Re-forward** button. Keeps the #498 vertical layout (`15px` question, `13px` option label, `12px` description), and the bottom shortcut bar shows `← →` step switching on multi-question single-choice and multi-choice steps.
- **Origin compact waiting strip**: read-only strip naming the workspace console and queue position with a jump-to-console button and zero answering controls.
- **Local panel**: standard #498 panel with **Close**, plus **Forward to console** on a worker tab when an unambiguous live workspace console exists.
- **Waiting status, notifications and Auto-Ask**: the `answering` tab owns actionable `waiting` status (sidebar, tab strip, waiting counter, `tab list`, `tab status`, `⌘J`). Origin tabs reflect waiting-in-console without duplicating the actionable count. Notifications ("needs an answer", without quoting question or answer text) keep existing deduplication and the 5-second per-tab cooldown. Auto-Ask (`rustermd`) leaves both waiting origin tabs and active answering tabs alone.
- **Safe cancellation notice lock**: when a caller cancels while its question is displayed, focus locks on the safe notice ("The agent no longer waits for an answer. Nothing was sent.") and pauses the next queued question:
  - `Tab`, `Shift+Tab`, and single or repeated `Enter` / `Space` / digit / arrow keys are swallowed so they cannot leak to the terminal or accidentally answer the next queued question.
  - **`⌘J`** clears the lock and jumps directly to the next waiting answering panel (the next queued question on this tab if one exists, otherwise the next tab with a waiting panel), never re-focusing the same notice, with a short `Enter` guard.
  - **`Esc`** or closing the notice returns focus to the terminal.
- **Focus and PTY isolation**: routing, forwarding, switching, unsetting, or returning a question never steals focus from a terminal and never sends text or keystrokes to any tab's PTY.

## Security and privacy boundaries

- **Human answers only**: only the user in the GUI window can answer or dismiss a question. No CLI, MCP, or RPC method submits an answer.
- **Out of scope**: native agent permission prompts and folder trust prompts remain strictly outside this feature. An answer here never grants a permission.
- **No content persistence**: question and answer text are never written to message history (`msg.history`), `workspaces.json`, files, notifications, or logs.

## Implementation order

Console designation and menu labels are implemented in `src/view.rs` (#498, #499):

1. **Failing tests (TDD)**: write and commit failing tests covering the acceptance criteria below before implementation code.
2. **Workspace console storage and resolver**: add optional `console_tab_id` to workspace persistence (`workspaces.json`), resolve designated `tab_id` or unique `<workspace>:console`, and expose **Set as console** / **Unset console** in the tab menu (`src/view.rs`).
3. **Request ownership and centralized queue**: split `origin` and `answering` in the window question store while reusing the existing `_ask` token and held reply connection; enforce per-origin (4) and window (64) limits; implement atomic console close, switch, unset, dismiss-one, and cancel-one transitions with generation / 500 ms replacement guards.
4. **Entry points**: support automatic routing for CLI `rusterm ask`, MCP `rusterm_ask_user`, and the Claude Code hook, plus console-only explicit `--to` / `to` validation on CLI, MCP, and `ask.user` RPC.
5. **UI on top of #498**: add console queue counter, source badge, next-source preview, **Close** button, origin compact waiting strip, console-only **Forward to console** confirmation, safe cancellation notice lock with `⌘J` escape, `← →` shortcut hint on multi-question single-choice steps, and console-close focus preservation.
6. **Review and CI**: pass independent review and full CI (`cargo fmt`, `cargo clippy`, `cargo test`) before merging.

## Core acceptance

- Unset workspace with no unique live `<workspace>:console` keeps questions in the caller's own tab without opening tabs or starting programs.
- Tab menu sets and unsets the workspace console by stable `tab_id`, surviving tab renames and window restarts with plain-language UI copy and no internal IDs displayed.
- Ambiguous equal `<workspace>:console` names, closed / `not_started` / temporary `rusterm tty` targets, and console self-questions stay local and never guess or cross workspaces/profiles.
- CLI `rusterm ask`, MCP `rusterm_ask_user`, and the Claude Code hook auto-route to the live workspace console and return each answer exactly once over its original reply connection in the existing result format.
- Manual **Forward to console** and explicit `--to` / `to` accept only the same-workspace live console; invalid, non-console, cross-workspace, cross-profile (even by UUID), ambiguous, `not_started`, TTY, or `@all` targets are rejected cleanly with no answer sent.
- Centralized console queue preserves FIFO order across multiple sources and local questions, enforces max 4 pending per origin and max 64 across the window, and never duplicates or strands requests across close, switch, or unset transitions.
- Closing a console returns every unanswered forwarded question with full draft, custom text, and progress intact; if the user is typing in another open tab, that tab and its terminal focus remain undisturbed.
- Clicking **Close** confirms first and, on **Tell it to stop**, closes only the active question (`reason: "stopped"`, with `next` instruction) while preserving remaining queued questions. **Ask the agent first** sends `asked_back` only to that request's original caller (with `"name"` on multi-question calls).
- Cancelling a caller removes only that request everywhere, locks focus on the safe notice (blocking `Tab` and single/repeated `Enter` / `Space`), and lets `⌘J` jump straight to the next waiting answering panel instead of re-focusing the same notice.
- No **Re-forward** button appears in the console; transfers never steal terminal focus or write to any PTY; native permissions and folder trust remain untouched; no question or answer text is written to history, files, notifications, or logs.
