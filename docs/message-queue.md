# Message queue and steer in the Tab Inspector

Issue #510.

> **Draft — not approved yet.** Do not implement Rust code or tests until the owner approves this design.
>
> Interactive prototype and PNG previews live in [`work/design-510/`](../work/design-510/index.html). Target Folio location: project **Rusterm Design**, asset `design-rusterm-msg-queue-510`, version `1` (original HTML + PNG previews together). Upload is pending live Folio workspace access details; no upload has been claimed.

## 1. Decided by the owner (2026-12-30)

These decisions are fixed:

- **Default is idle**: a message sent with `rusterm msg` waits in the tab's queue until the agent has ended its turn.
- **Visible in Tab Inspector**: the right-hand Tab Inspector shows the messages waiting for the selected tab.
- **User-triggered steer**: for each waiting message, the user can choose to steer — hand that message over now, into the running turn.

## 2. Placement in the 320 px Tab Inspector

Two locations were compared for the 320 px panel (content width 288 px, existing page bar order `Overview` · `Processes` · `Questions` · `Loops` from [inspector-questions.md](inspector-questions.md)):

| Option | Location | Trade-off |
|---|---|---|
| **A (Recommended)** | **`待送訊息` section inside `Overview` (`概覽`)** | Keeps the 4-entry page bar uncrowded and lets the user see agent status and waiting messages together without switching pages. |
| B | 5th page (`訊息`) next to `Questions` | Gives a dedicated full-height scroll area, but 5 entries squeeze 288 px content width (alongside reserved `#400` `Loops` slot) and require an extra click from `Overview`. |

**Recommendation (one sentence):** Place the queue as a **`待送訊息` section inside `Overview`** because the 320 px page bar already has four entries (`Overview` · `Processes` · `Questions` · `Loops`), avoiding cramped tabs while keeping agent status and waiting messages visible together.

## 3. Queue behavior

- **FIFO order**: new messages append at the end. A steered message leaves the queue when handed over; remaining messages keep their order.
- **Sender API**: `msg send` returns `queued` with an id right away. `msg history` tracks `queued` → `delivered` or `failed`. `--when-idle` stays valid and means the default.
- **Only the user steers**: neither the CLI nor MCP can steer (`--now` is not added).
- **Turn-end handover**: when the agent finishes its turn, the next waiting message is handed over once and leaves the list; the following message moves up to `#1`.
- **Blocked states (never bypassed by steer)**: a waiting agent question, a permission prompt, or a user draft in the input box is not idle. Steering does not bypass them; the message stays queued and the Inspector explains why.
- **User typing**: what the user types in the terminal is never queued.
- **`agy` steering**: `agy` keeps messages until its turn ends ([message-and-draft.md](message-and-draft.md)). Whether `agy` can be steered at all is **not measured yet**; if it cannot, the Inspector says so and does not offer the steer button.
- **Exact-once safety**: if a turn ends at the same moment the user confirms steer, the message is still handed over at most once. Closing the tab or changing its program never hands a waiting message to another program; the sender sees `failed`.
- **User draft preservation**: a user draft in the input box stays intact, including after steering.

## 4. Visual and interaction design

Uses the Rusterm Material Dark tokens from `src/look.rs` (`DIALOG` `#14252c`, `SURFACE_HIGH` `#1a2f38`, `SECONDARY_CONTAINER` `#1e3a4a`, `ON_SECONDARY_CONTAINER` `#cde7f5`, `PRIMARY` `#38bdf8`, `DONE` `#4ee6aa`, `ERROR` `#ffb4ab`, `ERROR_CONTAINER` `#4a181c`, `WAITING` `#ffb95f` reserved for questions/permissions).

### 4.1 States covered in `work/design-510/`

- **Empty (`03-states-empty-single-long.png`)**: quiet empty card (`目前沒有待送訊息`).
- **Single message (`03-states-empty-single-long.png`)**: `#1`, sender name, wait duration, message text, and `插話送出` button with a plain explanation.
- **Long message (`03-states-empty-single-long.png`)**: clamped to 3 lines by default with inline `展開全文` / `收合` toggle so later messages remain visible.
- **Many messages (`04-many-scroll.png`)**: 8+ messages scroll inside the queue container without pushing away the header, status line, page bar, or task summary, and without resizing the terminal.
- **Steer confirmation (`05-steer-flow.png`)**: asks once **inline inside the card** (no modal dialog) with `取消` and `確定插話`. Because steering interrupts a running turn and cannot be undone, a lightweight inline confirm prevents accidental clicks without covering the terminal or changing layout height.
- **Steer outcomes (`05-steer-flow.png`)**: `正在送出…` (button disabled to avoid duplicate submits), `已交給代理` (brief confirmation before leaving the list), and `送出失敗` with the plain-language reason while keeping the message in the queue.
- **Steer unavailable (`06-steer-blocked.png`)**: disabled button with amber reason text only when waiting for permission/question, plain gray reason text when a user draft is present (amber is reserved for prompts waiting on the user), and no button with plain text (`這個代理不支援插話，會在這一輪結束後依序送出。`) when the agent does not support steering. *(Design note: whether `agy` can be steered is not measured yet; that note stays in docs, not in the UI copy.)*
- **Turn-end handover (`07-turn-end-handover.png`)**: `#1` hands over and leaves the list, `#2` promotes to `#1`.

### 4.2 Quiet outside indicators (non-amber)

- **Tab strip** and **Inspector toggle button** show a quiet count pill using `SECONDARY_CONTAINER` (`#1e3a4a`) + `ON_SECONDARY_CONTAINER` (`#cde7f5`).
- It **never** uses `WAITING` amber (`#ffb95f`), which stays reserved for questions and permissions that block for the user (`#501`).

### 4.3 Non-intrusive arrival, narrow windows, and keyboard

- Arriving messages **never** steal focus, **never** open a collapsed Inspector, **never** switch tabs or Inspector pages, and **never** resize the terminal.
- **Narrow windows (< 60 columns)**: the Inspector opens on demand (`⌘I`) as a temporary right-side overlay (`min(320 px, viewport - 24 px)`) with `返回` and `關閉` header buttons, never compressing the terminal PTY.
- **Focus order** inside the Inspector: `返回 / 關閉` → page bar → per-message `展開 / 收合` → `插話送出` → (when open) `取消` / `確定插話`.
- **Terminal isolation**: while focus is in the terminal, the queue consumes zero keys.
- **Overlay `Esc` priority** (matches `#501`): 1. cancel IME composition → 2. close inline steer confirmation → 3. close overlay and return focus to terminal.

### 4.4 Explicit exclusions

No priorities, no replies, and no search are added in this design.

## 5. Open questions for the owner

1. **Handover batch size:** At turn end, hand over **one message at a time (FIFO)**, or combine all waiting messages together?
   - **Recommendation:** One message at a time (FIFO), so distinct tasks from different senders are not mixed into one prompt.
2. **Removing or reordering messages in the Inspector:** Should the user be able to remove or reorder waiting messages in the Inspector?
   - **Recommendation:** Skip reordering in this version; if extra control is wanted, evaluate single-message remove/withdraw only to keep 320 px cards uncluttered.
3. **Persistence across restarts:** Should the queue survive a window or `rustermd` restart?
   - **Recommendation:** Keep the queue in memory during `rustermd`'s lifetime for now and align durable storage later with #502 so there is one store, not two.
4. **Long-running console turns:** A console tab can run a single turn for hours, leaving waiting messages stalled. Should the agent be able to inspect its own queue between pieces of work?
   - **Recommendation:** Allow the agent to inspect and claim waiting messages between tasks via a read-only command sharing the same store as #502; the user can still steer at any time.
