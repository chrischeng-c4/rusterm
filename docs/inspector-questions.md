# Agent questions in the Tab Inspector

Issue #501, part of #466. Follows #498 (keyboard and vertical layout) and workspace console routing in #499/#500.

> **Approved by owner on 2026-12-29.** Canonical interactive design in **Folio** project `Rusterm Design`: asset `design-rusterm-ask-inspector-501` (`v1`, approved HTML SHA-256 prefix `6d3cdc48`). Related designs in `Rusterm Design`: `design-rusterm-ask-flow-466` (`v1`, #466) and `design-rusterm-ask-forward-499` (`v1`, #499). This updates the earlier bottom-of-terminal placement in #466/#498 (`docs/ask-user.md`).

## 1. Placement and core invariants

Agent questions move into the **320 px right-hand Tab Inspector** (`Questions` page) so the terminal keeps its full row height while a question waits.

- **Single answering surface**: each request renders inside the `answering` tab's Inspector `Questions` page only. Never render a duplicate panel below the terminal.
- **Origin tab**: when `origin != answering`, the origin tab's Inspector shows a read-only waiting card (console name, queue position, and **Go to console**) with zero answering controls.
- **Terminal row invariance**: with the Inspector already open (wide docked mode), arriving, stepping, switching pages, answering, dismissing, or cancelling a question changes zero terminal rows and columns.
- **Preserved contracts**: keeps #499/#500 routing, FIFO queue, limits (4 per origin, 64 window-wide), atomic close/switch/unset returns, and exact `answered` / `not_answered` reply format; keeps #498 keyboard, pointer, wrap, repeat, IME, and generation guards; keeps Hangar Material Dark tokens (`src/look.rs`).
- **Security and privacy**: human GUI answers only; never collects agent permission or folder trust prompts; never writes question or answer text to logs, history, files, or notifications; never types into any PTY.

## 2. Right-hand Inspector page bar

Order (decided 2026-12-29): **`Overview` · `Processes` · `Questions` · `Loops`** (`概覽` · `程序` · `問答` · `排程`).

| Order | Page ID | Tab visibility | Behavior & resource gating |
|---|---|---|---|
| 1 | `inspector-tab-overview` | Agent tabs (and shell tabs when asking) | Existing Overview; shows quiet link when a question waits on this tab. |
| 2 | `inspector-tab-processes` | Agent tabs only | Existing Processes page; command/port reads run **only** while active. |
| 3 | `inspector-tab-questions` | Agent tabs: **always visible, muted when empty**. Shell tabs: **visible only while a question, notice, or confirmation exists**. | Answering surface, read-only origin card, cancellation notice, or empty state. Shows amber waiting dot/count when waiting. Switching away preserves drafts, custom text, step, review backup, and focus. |
| 4 | `inspector-tab-loops` (#400) | Reserved slot | **#400 is still in design and implemented separately by the loop worker (not yet built).** #501 reserves only the entry slot and draft-preservation coexistence. |

While `Questions` is active (including on a shell tab with `session.asking == true`), `ChangesWorker` git counts, `PullWorker` PR lookups, and `Processes` command/port reads are all paused; returning to `Overview` resumes the normal rules for that tab. The selected page is not persisted across restarts.

## 3. 320 px layout

Top edge aligns with the context row (`WIDTH = 320.`, `CONTENT = 288.`). Three stacked zones:

1. **Fixed header**: Inspector tab header (plus `Return` button in narrow overlay), page bar (`Overview` · `Processes` · `Questions` · `Loops`), and question meta header separating **request queue position** (`第 1 / N 件請求`, source badge, next-source preview, `Close`, optional `Forward to console` on local worker; never `Re-forward` in console) from **question step** (`題序 M / K` + step pills).
2. **Scrollable body** (`flex: 1`, `overflow-y: auto`): notices, wrapped prompt (up to 600 chars), hint, vertical single-column option cards (label up to 60 chars, description up to 300 chars, `overflow-wrap: anywhere`), or review summary rows. Focused option scrolls into view without moving header or footer.
3. **Fixed footer**: custom answer field (up to 2000 chars, IME-safe), `Back`/`Cancel`, primary button (`Answer`/`Next`/`Send answers`), and adaptive shortcut line stay pinned even in short windows.

## 4. Non-intrusive arrival and hidden-key isolation

When a question arrives or is routed:

- Never steal keyboard focus, switch tabs, auto-open a collapsed Inspector, switch Inspector pages, or resize the terminal.
- Show passive indicators only: tab strip badge, single-counted top waiting chip, amber waiting dot/badge on the Inspector toggle button (`inspector-waiting-dot`) when `Questions` is not visible, and waiting dot/count on the `Questions` tab.
- Explicit entry (`⌘J`, waiting badge, or **Go to console**) opens the Inspector (docked if wide, overlay if narrow), activates `Questions`, unlocks any safe cancellation notice, and focuses the remembered option with a 220 ms confirmation guard.
- When the Inspector is collapsed, on another page, on a read-only origin card, or focus is in the terminal or another control, the question handler consumes zero keys.

## 5. Narrow windows (< 60 terminal columns)

Updates #63's narrow rule (`inspector::fits`, < 60 columns; 1116 px at default 13 px font):

- Closed by default in narrow windows so the terminal keeps full width.
- **`⌘I` stays enabled**: explicit open shows a temporary right-side overlay (`min(320 px, viewport - 24 px)`) aligned with the context row, with explicit **Return** (`inspector-return-btn`) and **Close** (`inspector-close-btn`) controls.
- Opening or closing the overlay **never** compresses or resizes the terminal PTY.
- Shrinking wide to narrow auto-collapses the docked panel while preserving drafts, custom text, step, and selected page for on-demand overlay open.
- **`Esc` priority inside the narrow overlay** (any page, never leaking `Esc` to the PTY):
  1. **IME composition** cancels composition (overlay stays open).
  2. **In-panel confirmation dialog** closes the confirmation (overlay and draft stay open).
  3. **Active text editing** blurs the input back to the panel (overlay and draft stay open).
  4. **Close overlay** returns focus to the terminal.

## 6. Two-path cancellation notice lock (#499 + #501)

When a caller cancels, only that request is removed and the next queued request is paused/dimmed behind the safe cancellation notice (`來源「<source>」已不再等待回答，未送出任何內容。`):

- **Path A — focus was already inside the cancelled question**: lock focus onto the notice and swallow `Tab`, `Shift+Tab`, single/repeated `Enter`, `Space`, digits `1–4`, and arrows until `⌘J` (unlocks and jumps to next waiting question with a 220 ms `Enter` guard) or `Esc` / **Dismiss notice** (returns focus to terminal, closing narrow overlay if open).
- **Path B — focus was in the terminal or any other control**: never steal focus, switch tabs, open a collapsed Inspector, or switch pages (same rule for forwarding, queueing, and console-close return). The notice remains visible on `Questions` with passive indicator and the next request stays paused; switching back to `Questions` safely focuses the notice and blocks stray/repeated keys until `⌘J`, `Esc`, or **Dismiss notice**.

## 7. Staged implementation plan (TDD)

- **Stage 1 (conflict-free while #500 finishes)**:
  - `src/process_page.rs`: add `InspectorPage::Questions` in order `Overview` · `Processes` · `Questions`, muted empty agent tab styling, waiting dot, shell tab visibility only while `session.asking`, automatic resource gating on `Questions`.
  - `src/inspector.rs`: `panel_width` clamping (`min(320, window - 24)` when narrow), narrow overlay header `Return` button (`inspector-return-btn`), `questions_page` view shell, and `inspector-waiting-dot` on `toggle_button` when `asking` and `Questions` is not visible.
  - Headless tests in `src/inspector_tests.rs` and `tests/inspector_questions_entry.rs`.
- **Stage 2 (after #500 merges into `main`)**:
  - Wire live answering panel, origin waiting card, and two-path cancellation notice from `src/ask/` into `InspectorPage::Questions`; remove bottom-of-terminal `ask::panel::view` from `src/view.rs`.
  - Mount narrow overlay in `src/view.rs` and enable `⌘I` + 4-level `Esc` priority + `⌘J` entry in `src/lib.rs` and `src/ask/window.rs`.
  - Update `Rusterm::counted_folder()` in `src/lib.rs` so a shell tab with `session.asking == true` on `Questions` also pauses `ChangesWorker` git counts (returning to `Overview` resumes normal counting).
  - Add end-to-end headless tests for two-tab console round trip, fallback, Path A/B cancellation, held keys/IME, narrow overlay non-resize, and wide↔narrow draft preservation.
  - Integrate `#400` `Loops` tab entry once `#400` lands.
