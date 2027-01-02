# Agent questions in the Tab Inspector

Issue #501, part of #466. Follows #498 (keyboard and vertical layout) and workspace console routing in #499/#500. Updated for foldable sections by #539 (part 1).

> **Approved by owner on 2026-12-29; section layout approved by owner on 2027-01-01 (#539).** Canonical interactive design for the `#501` question flow in **Folio** project `Rusterm Design`: asset `design-rusterm-ask-inspector-501` (`v1`, approved HTML SHA-256 prefix `6d3cdc48`). Related designs in `Rusterm Design`: `design-rusterm-ask-flow-466` (`v1`, #466) and `design-rusterm-ask-forward-499` (`v1`, #499). On **2027-01-01**, the owner replaced the page bar decided on 2026-12-29 with one scrolling column of foldable sections (`design/next-0.10.0/inspector-539.html` v2, commit `c99305f`, SHA-256 `bb4a55351ba6…`). This updates the earlier bottom-of-terminal placement in #466/#498 (`docs/ask-user.md`).

## 1. Placement and core invariants

Agent questions live inside the **320 px right-hand Tab Inspector** (`Questions` section) so the terminal keeps its full row height while a question waits.

- **Single answering surface**: each request renders inside the `answering` tab's Inspector `Questions` section only. Never render a duplicate panel below the terminal.
- **Origin tab**: when `origin != answering`, the origin tab's Inspector shows a read-only waiting card (console name, queue position, and **Go to console**) with zero answering controls.
- **Terminal row invariance**: with the Inspector already open (wide docked mode), arriving, stepping, folding/unfolding sections, pinning, answering, dismissing, or cancelling a question changes zero terminal rows and columns.
- **Preserved contracts**: keeps #499/#500 routing, FIFO queue, limits (4 per origin, 64 window-wide), atomic close/switch/unset returns, and exact `answered` / `not_answered` reply format; keeps #498 keyboard, pointer, wrap, repeat, IME, and generation guards; keeps Material Dark theme tokens (`src/look.rs`).
- **Security and privacy**: human GUI answers only; never collects agent permission or folder trust prompts; never writes question or answer text to logs, history, files, or notifications; never types into any PTY.

## 2. Right-hand Inspector sections

On 2027-01-01 (#539), the owner replaced the page bar (`Overview` · `Processes` · `Questions` · `Loops`, decided 2026-12-29) with one column of foldable section cards: **`Overview`**, **`Processes`**, **`Questions`**, and **`Messages`** (added in PR 2 of #539), with reordering added in PR 3 of #539. `Loops` (#400) is not added yet.

| Default order | Header ID | Tab visibility | Behavior & resource gating |
|---|---|---|---|
| 1 | `inspector-section-overview` | Always visible (agent and shell tabs) | Unfolded by default. Summary shows in-memory branch and last known changed file count (never starts a read). `ChangesWorker` git counts and `PullWorker` PR lookups run **only** while `Overview` is unfolded. |
| 2 | `inspector-section-processes` | Agent tabs only | Folded by default. Summary shows in-memory process count when known and non-zero (never starts a detailed read). `Processes` command/port reads run **only** while `Processes` is unfolded. |
| 3 | `inspector-section-questions` | Agent tabs: **always visible**. Shell tabs: **visible only while a question, notice, or forwarded card exists**. | Folded by default. Summary shows `1 waits` (amber pill) when waiting, or `None`. Answering surface, read-only origin card, cancellation notice, or empty state. Folding preserves drafts, custom text, step, and review backup. |
| 4 | `inspector-section-messages` | Always visible (agent and shell tabs) | Folded by default. Summary shows the in-memory waiting count (`N waiting` quiet pill, or `None waiting`) and never reads history. Waiting cards (`WAITING`) plus `Received` / `Sent` in-memory history (newest 5 + `Show all`) are read and timed **only** while `Messages` is unfolded; `MessageHub` updates wake the window without polling. |

- **Saved state**: folding is one window-wide setting shared across all tabs and profiles, stored in `Saved.inspector_sections` as an ordered list of `{ "id": "...", "open": true|false }` (see [inspector.md](inspector.md#52-other-saved-fields)). First start and older files without the field unfold `Overview` and fold `Processes`, `Questions`, and `Messages`. Unknown ids are kept and not shown; missing built-in sections are inserted at their usual place (with `messages` appended last); duplicate ids keep the first entry; an unreadable value falls back to the first-start state without losing the rest of the file.
- **Pinned waiting question**: when `has_waiting_indicator` is true, `Questions` moves to the top, unfolds, and shows an amber border, while the other sections (`Overview`, `Processes`, `Messages`) sit folded below it. This pin changes nothing that is saved. While that question waits, the user can fold `Questions` or unfold other sections transiently (not saved); the agent keeps waiting and the draft stays. A subsequent question unfolds `Questions` again, and once no question waits, the saved order and folding return.
- **Reordering sections (#539 PR 3)**: each movable header has a right-side `⋮⋮` drag grip (`inspector-grip-<id>`, `MaterialSymbol::DragIndicator`, label `"Drag to move. Keyboard: Option and up or down."`) beside the foldable `Role::Button` header. Only the grip drags; tapping the grip does nothing and pressing the rest of the header still folds/unfolds. During a drag the dragged card shows a 2 px primary border and a 3 px primary insertion line (`inspector-drop-line`) shows the drop position; nothing changes or saves until release. Releasing at the old place writes nothing; `Esc`, pointer cancel, switching tabs/workspaces, closing the Inspector, or an arriving/changing question cancels the drag and restores order. A gesture belongs to what the Inspector showed when it began, and ends without a change when that changes. Pressing `Option+↑` / `Option+↓` (with no other modifiers) while a header is focused moves that section by one visible step, keeps focus on the header, and scrolls it into view. A pinned waiting `Questions` card has no grip, ignores `Option+↑` / `Option+↓`, and keeps its saved place while other sections move. Hidden sections keep their relative order and unknown saved ids keep their exact positions in `Saved.inspector_sections`. Reordering changes no fold state, scroll offset, or question draft, and starts no reads. Edge auto-scroll during pointer drag is deferred; keyboard reordering reaches every slot and scrolls the moved header into view.
- **More than one section can read at once**: because multiple sections can be unfolded together, each reader (`counted_folder`, `pull_key`, `process_detail`, `Messages` history and time ticks) checks only its own section and whether the Inspector is shown. A closed Inspector reads nothing.
- **Header keyboard and accessibility**: each header is a 38 px `Role::Button` with `disclosure_expanded(open)`. Tab reaches it, Enter and Space toggle it, and folding a section moves focus to its header. Keys for a folded or hidden question reach nobody.

## 3. 320 px layout

Top edge aligns with the context row (`WIDTH = 320.`). The Inspector header (plus `Return` button in narrow overlay) and status line stay fixed at the top and do not scroll. Below them sits the column of section cards (`padding: 0 8px 8px`, `gap: 6px`).

When `Questions` is pinned and unfolded, the other sections are folded, and the window is tall enough, the `Questions` card fills the space above the folded headers and contains three stacked zones:

1. **Fixed header**: section header (`Questions`, `1 waits` amber pill) and question meta header separating **request queue position** (`Pending 1 / N`, source badge, next-source preview, `Close` / `Tell the agent to stop`, optional `Forward to console` on local worker; never `Re-forward` in console) from **question step** (`Q M / K` + step pills).
2. **Scrollable body** (`flex: 1`, `overflow-y: auto`): notices, wrapped prompt (up to 600 chars), hint, vertical single-column option cards (label up to 60 chars, description up to 300 chars, `overflow-wrap: anywhere`), or review summary rows. Focused option scrolls into view without moving header or footer.
3. **Fixed footer**: custom answer field (up to 2000 chars, IME-safe), `Back`/`Cancel`, `Ask the agent first`, primary button (`Answer`/`Next`/`Send answers`), and adaptive shortcut line stay pinned even in short windows.

If another section is unfolded while `Questions` is pinned, or the window is too short to fit the pinned question alongside the folded headers, the outer column (`inspector-scroll`) scrolls so nothing is cut off and out of reach.

## 4. Non-intrusive arrival and hidden-key isolation

When a question arrives or is routed:

- Never steal keyboard focus, switch tabs, auto-open a collapsed Inspector, or resize the terminal.
- Show passive indicators only: tab strip badge, single-counted top waiting chip, amber waiting dot on the Inspector toggle button (`inspector-waiting-dot`) when a question waits and cannot be seen (Inspector closed, or `Questions` folded), and amber `1 waits` pill and border on the `Questions` section.
- Explicit entry (`⌘J`, waiting badge, or **Go to console**) opens the Inspector (docked if wide, overlay if narrow), unfolds `Questions`, scrolls `inspector-scroll` to `inspector-section-questions`, unlocks any safe cancellation notice, and focuses the remembered option with a 220 ms confirmation guard.
- When the Inspector is collapsed, `Questions` is folded, on a read-only origin card, or focus is in the terminal or another control, the question handler consumes zero keys.

## 5. Narrow windows (< 60 terminal columns)

Updates #63's narrow rule (`inspector::fits`, < 60 columns; 1116 px at default 13 px font):

- Closed by default in narrow windows so the terminal keeps full width.
- **`⌘I` stays enabled**: explicit open shows a temporary right-side overlay (`min(320 px, viewport - 24 px)`) aligned with the context row, with explicit **Return** (`inspector-return-btn`) and **Close** (`inspector-close-btn`) controls.
- Opening or closing the overlay **never** compresses or resizes the terminal PTY.
- Shrinking wide to narrow auto-collapses the docked panel while preserving drafts, custom text, step, and section folding state for on-demand overlay open.
- **`Esc` priority inside the narrow overlay** (any section state, never leaking `Esc` to the PTY):
  1. **IME composition** cancels composition (overlay stays open).
  2. **In-panel confirmation dialog** closes the confirmation (overlay and draft stay open).
  3. **Active text editing** blurs the input back to the panel (overlay and draft stay open).
  4. **Close overlay** returns focus to the terminal.

## 6. Two-path cancellation notice lock (#499 + #501)

When a caller cancels, only that request is removed and the next queued request is paused/dimmed behind the safe cancellation notice (`來源「<source>」已不再等待回答，未送出任何內容。`):

- **Path A — focus was already inside the cancelled question**: lock focus onto the notice and swallow `Tab`, `Shift+Tab`, single/repeated `Enter`, `Space`, digits `1–4`, and arrows until `⌘J` (unlocks and jumps to next waiting question with a 220 ms `Enter` guard) or `Esc` / **Dismiss notice** (returns focus to terminal, closing narrow overlay if open).
- **Path B — focus was in the terminal or any other control**: never steal focus, switch tabs, or open a collapsed Inspector (same rule for forwarding, queueing, and console-close return). The notice remains visible in `Questions` with passive indicator and the next request stays paused; unfolding `Questions` safely focuses the notice and blocks stray/repeated keys until `⌘J`, `Esc`, or **Dismiss notice**.

## 7. Implementation status (TDD)

- **Stage 1 (#501, superseded by #539):** originally implemented as `InspectorPage` page bar (`Overview` · `Processes` · `Questions`).
- **Stage 2 (#501, landed):** live answering panel, origin waiting card, and two-path cancellation notice from `src/ask/` mounted in `src/inspector.rs` and `src/ask/panel.rs`; narrow overlay in `src/view.rs`; `⌘I`, 4-level `Esc`, and `⌘J` in `src/lib.rs` and `src/ask/window.rs`.
- **Stage 3 (#539 PR 1, landed):** replaces `InspectorPage` and the page bar with foldable sections (`Overview`, `Processes`, `Questions`) in `src/process_page.rs`, persisted via `Saved.inspector_sections` in `src/store.rs`, with transient per-question pinning, section-level reader gating, disclosure header buttons, amber border/dot indicators, and scroll-to-section on `⌘J` / **Go to console**.
- **Stage 4 (#539 PR 2, landed):** adds the fourth section **`Messages`** (`src/messages_view.rs`), moves the waiting-message list out of `Overview` into `Messages`, adds `Received` / `Sent` in-memory history with `sent_at_ms`, `Show all` (5-entry preview cap), non-polling `MessageHub` wakeups, and moves waiting/history elapsed ticks to follow `Messages`.
- **Stage 5 (#539 PR 3, this change):** adds section reordering via the right-side `⋮⋮` drag grip (`on_point_drag_with_layout`) and `Option+↑` / `Option+↓` on focused headers in `src/process_page.rs`, `src/inspector.rs`, and `src/lib.rs`, reusing `Saved.inspector_sections` with no changes to `src/store.rs`.
