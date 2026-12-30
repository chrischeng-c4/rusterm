# Message queue and steer in the Tab Inspector

Issue #510.

> **已採用，2026-12-30，擁有者授權 `rusterm:claude:console` 決定。**
>
> Approved design: `work/design-510/` at commit `49989de4` (plus long-wait state `10-long-wait.png`). Target Folio location: project **Rusterm Design**, asset `design-rusterm-msg-queue-510`, version `1` (original HTML + PNG previews together). Upload is pending live Folio workspace access details; no upload has been claimed.

## 1. Decisions (2026-12-30)

Fixed by the owner and `rusterm:claude:console` (authorized by the owner on 2026-12-30):

- **Default is idle**: a message sent with `rusterm msg` waits in the tab's queue until the agent has ended its turn.
- **Visible in Tab Inspector**: a **`待送訊息` section inside `Overview` (`概覽`)** of the 320 px right-hand Tab Inspector.
- **User-triggered steer**: for each waiting message, the user can choose to steer (hand it over now, into the running turn), with a single inline confirmation inside the card.
- **Quiet outside indicator**: a blue-grey count (`SECONDARY_CONTAINER` `#1e3a4a` / `ON_SECONDARY_CONTAINER` `#cde7f5`) on the tab and Inspector toggle button; amber (`WAITING` `#ffb95f`) stays reserved for questions and permissions waiting on the user.
- **Decision 1 — Handover batch size**: one message for each end of a turn, first in, first out (FIFO).
- **Decision 2 — Remove / reorder in Inspector**: not in the first version. The sender can withdraw a message that still waits.
- **Decision 3 — Restart**: the queue lives in `rustermd`, so a restart of the window keeps it. When `rustermd` ends, a waiting message is reported to the sender as not delivered where possible, never silently as delivered. Lasting storage comes with `#502` (one store for both).
- **Decision 4 — Long turns**: part of the first version. An agent can look at its queue and take the next message by itself between pieces of work. A Codex that sleeps or waits for input inside a persistent turn counts as idle (pending reliable detection measurement; see section 5).

### Order of the work

Updated 2026-12-30 by the owner ("do not interrupt while busy" and the queue ship first, without waiting for `#507`):

1. **Part 1 (now)**: extend `src/held_text.rs` / `rpc_msg_send` so messages sent to a busy or waiting agent are queued (`queued` + `id`, exit `0`) and handed over one by one via `src/deliver.rs`. Add `msg queue`, `msg next`, `msg withdraw <id>`, window-restart `0600` handoff keyed by `tab_id`, and `msg history` states (`queued`, `delivered`, `taken`, `withdrawn`, `failed`).
2. **Part 2 (right after)**: `待送訊息` section in the Tab Inspector `Overview` and the quiet blue-grey count, without the steer button.
3. **Part 3 (later)**: steer button and reliable detection of persistent-mode Codex waiting.

Parts 1 and 2 ship in the same release so no queued message sits unseen. The gate of `#507` can replace the delivery check later.

## 2. Placement in the 320 px Tab Inspector

Two locations were compared for the 320 px panel (content width 288 px, existing page bar order `Overview` · `Processes` · `Questions` · `Loops` from [inspector-questions.md](inspector-questions.md)):

| Option | Location | Trade-off |
|---|---|---|
| **A (Adopted)** | **`待送訊息` section inside `Overview` (`概覽`)** | Keeps the 4-entry page bar uncrowded and lets the user see agent status and waiting messages together without switching pages. |
| B | 5th page (`訊息`) next to `Questions` | Gives a dedicated full-height scroll area, but 5 entries squeeze 288 px content width (alongside reserved `#400` `Loops` slot) and require an extra click from `Overview`. |

## 3. Queue behavior

- **FIFO order**: new messages append at the end. A steered message leaves the queue when handed over; remaining messages keep their order.
- **Sender API**: `msg send` returns `queued` with an id right away (exit code `0`) when the agent is `Running` or `Waiting` (or when earlier messages wait ahead). Idle agent tabs (`Idle`, `Done`) with no queue ahead deliver immediately as today. `msg history` tracks `queued` → `delivered`, `taken`, `withdrawn`, or `failed`. `--when-idle` stays valid and means the default.
- **Self-inspect vs. claim**: `rusterm msg queue` lists waiting messages for the caller's own tab (**read-only** — removes nothing). `rusterm msg next` outputs the first waiting message on stdout and removes it from the queue (**not read-only** — sets history status to `taken`). Only the tab itself can inspect or take its own messages; only the sender can withdraw via `rusterm msg withdraw <id>` (sets history status to `withdrawn`).
- **Post-delivery start gap**: after handing over one message from the queue, the queue waits to observe the agent report `Running` (or `Waiting`) and then return to `Idle` or `Done` before handing over the next message. If the agent does not report starting before the gap deadline (`START_GAP_LIMIT`), the gap times out with a recorded log/outcome (without resending the first message).
- **Limits**: at most `50` waiting messages per tab and `64 KiB` per message; exceeding either returns a clear error before queuing.
- **No idle polling**: when all queues are empty, no timer thread or extra wake-up runs.
- **Shell and non-reporting programs**: unchanged (immediate delivery as today).
- **Window restart ("重新啟動 Rusterm")**: queued messages are saved to a `0600` file in the channel data dir keyed by stable `tab_id`, read once on window startup and deleted immediately so messages are neither lost nor duplicated. Message bodies are never written to logs or notifications.
- **Only the user steers**: neither the CLI nor MCP can steer (`--now` is not added).
- **Turn-end handover**: when the agent finishes its turn, the next waiting message is handed over once and leaves the list; the following message moves up to `#1`.
- **Blocked states (never bypassed by steer)**: a waiting agent question, a permission prompt, or a user draft in the input box is not idle. Steering does not bypass them; the message stays queued and the Inspector explains why.
- **User typing**: what the user types in the terminal is never queued.
- **`agy` steering**: `agy` keeps messages until its turn ends ([message-and-draft.md](message-and-draft.md)). Whether `agy` can be steered at all is **not measured yet**; if it cannot, the Inspector shows `這個代理不支援插話，會在這一輪結束後依序送出。` without the steer button.
- **Exact-once safety**: if a turn ends at the same moment the user confirms steer, the message is still handed over at most once. Closing the tab or changing its program never hands a waiting message to another program; the sender sees `failed`.
- **User draft preservation**: a user draft in the input box stays intact, including after steering.

## 4. Integration with PR `#507` (read-only analysis)

Based on PR **`#507`** (`feat/loop-delivery-397`, head commit **`02e0492b1ca568067900d02169f8828e7ee4ffc9`**) and `#502` (`feat/mailbox-502`, commit **`c89eda4c`**), read without touching their worktrees.

> **Important note on `#507`:** commit `02e0492b` adds `src/loops/mod.rs` (1,759 lines), `src/loops/store.rs` (220 lines), `docs/loops.md`, 1 line in `src/lib.rs`, and 4 test files (`tests/loops_*.rs`). It defines the **pure model, unified safety gate, attempt ledger, and file store**; daemon-side PTY wiring in `src/daemon.rs` and `src/transport.rs` is not in `02e0492b` yet.

### 4.1 Types and functions to reuse directly from `#507`

| Symbol in `src/loops/mod.rs` (`02e0492b`) | Reuse in `#510` |
|---|---|
| `JobIdentity { job_id, generation }` | Verify foreground job identity from pre-paste through Enter so a reused PID/job never receives a queued message. |
| `BoxState` (`Empty`, `Draft(String)` incl. whitespace-only, `HalfLine`, `Menu`, `ShellMode`, `Unknown`) | Shared input-box safety check for both turn-end handover and steer. |
| `QuestionState` (`None`, `OpenHere`, `RoutedToConsole`, `Folded`, `Unverifiable`) | Block both handover and steer while any question panel is active. |
| `AgentStatus` (`Done`, `Idle`, `Working`, `Blocked`, `Error`) | Shared status model; `any_working_or_blocked` prevents a stale `Done` from masking active work or a prompt. |
| `TabObservation` & `PreEnterObservation` | Snapshot types passed to pre-paste and post-paste/pre-Enter checks (includes `bracketed_paste`, `status_from_ack`, `report_seq`, `daemon_supports_gate`). |
| `GateDecision` (`Allow { live_job }`, `Wait { reason }`, `Stop { reason }`) | Unified gate verdict. |
| `DeliveryTicket` (single-use opaque ticket) | Guarantees exact-once delivery across racing turn-end and steer attempts. |
| `EnterConfirm` (`Confirmed`, `NotSent`, `Unknown`) & `TabTurnBarrier` | Two-phase paste-then-Enter confirmation and per-tab serialization. |
| `LoopEngine::evaluate_gate`, `begin_delivery`, `finish_delivery_with_confirm` | Reference gate and two-phase transition flow to share once extracted/wired in `rustermd`. |

### 4.2 What the message queue must add

- Per-tab FIFO message queue inside `rustermd` (in-memory across window restarts; reports `failed` / not delivered if `rustermd` exits).
- `msg send` returning `queued` + id immediately; `msg history` status transitions (`queued` → `delivered` / `failed`); sender withdraw while still queued.
- Human-only GUI steer action (CLI/MCP cannot invoke steer).
- Agent self-inspect/claim command between tasks (Decision 4), aligned with `#502`'s store.
- Tab Inspector `Overview` `待送訊息` section and quiet blue-grey count on tab and Inspector toggle.
- Difference from loops: queued messages do **not** require `1m` interval scheduling or permanent `conversation_id` pinning, and an uncertain delivery should report `failed` rather than permanently holding the tab's loop schedule.

### 4.3 How steer uses the same entry point

- Both **turn-end handover** and **human-triggered steer** enter the **same** daemon-side per-tab delivery lock and two-phase paste-then-Enter gate (checking `JobIdentity`, `BoxState`, `QuestionState`, bracketed paste, and holding back mid-delivery human keys).
- The **only** difference for steer is allowing `AgentStatus::Working` (handing the message into the running turn, when the agent supports steering — e.g. Claude Code / Codex, not `agy` unless measured).
- Because both paths acquire the same per-tab lock and mint a single-use `DeliveryTicket`, a simultaneous turn end and steer click can still deliver the message **at most once**.

### 4.4 Conflict points with `#507` and `#502`

- **With `#507` (`feat/loop-delivery-397`, `02e0492b`)**:
  - `src/lib.rs` (1 line in `#507`) and future daemon PTY wiring (`src/daemon.rs`, `src/transport.rs`). Both loops and the message queue must share a single daemon-side per-session delivery lock so a loop tick and a queued message never race or interleave typing.
- **With `#502` (`feat/mailbox-502`, `c89eda4c`)**:
  - Storage & API: `#502` adds `src/mailbox/{types,store,engine,service,command,foundation}.rs`. Decision 4's agent self-inspect/claim command and any future persistence must use **one store**, not two parallel stores.
  - UI files: `#502` also modifies `src/inspector.rs`, `src/inspector_tests.rs`, `docs/inspector.md`, and `docs/inspector-questions.md`. Rebase/coordinate carefully before wiring `待送訊息` into `src/inspector.rs`.

## 5. Codex persistent mode (`Waiting for user input` / `Sleeping`) — read-only findings

Checked read-only against `src/terminal/status.rs`, `src/lib.rs`, `docs/codex.md`, `codex --help`, and official Codex CLI docs (no real `codex`, `claude`, or `agy` started).

- **Where Rusterm gets `running` today**: `src/terminal/status.rs` parses OSC 7501 (`State::Working`). `shown_state` (`src/lib.rs:385`, mapped at `src/lib.rs:403`) turns `State::Working` directly into `Status::Running`.
- **What Codex exposes today**: `codex` (0.180.0) natively emits OSC 7501 (`idle`, `working`, `done`, `blocked` with `kind=permission`) and supports hooks (`SessionStart`, `PreToolUse`, `PostToolUse`, `UserPromptSubmit`, `Stop`). In persistent mode (`/persistent`), the TUI footer shows `∞ Sleeping` (or *Resting*) when pausing to poll without ending the turn.
- **Can Rusterm reliably distinguish persistent-mode `Sleeping` / `Waiting for user input` today?**: **No reliable signal is confirmed yet.** Neither `src/terminal/status.rs` nor `docs/codex.md` records any OSC 7501 state/sub-kind or hook event that fires when a persistent turn enters `Sleeping` or `Waiting for user input` (matching the 19-hour real case on `#510` where `tab status` stayed `running` while the screen waited for input).
- **Next step**: console must run a live measurement on Codex persistent mode to verify whether OSC 7501 or a hook distinguishes `Sleeping` / `Waiting for user input` from active `Working`. Until then, do not claim reliable idle detection for persistent-mode Codex; Decision 4 (agent self-inspect/claim) and the visible wait duration (`10-long-wait.png`) cover long turns.

## 6. Visual and interaction design

Uses the Rusterm Material Dark tokens from `src/look.rs` (`DIALOG` `#14252c`, `SURFACE_HIGH` `#1a2f38`, `SECONDARY_CONTAINER` `#1e3a4a`, `ON_SECONDARY_CONTAINER` `#cde7f5`, `PRIMARY` `#38bdf8`, `DONE` `#4ee6aa`, `ERROR` `#ffb4ab`, `ERROR_CONTAINER` `#4a181c`, `WAITING` `#ffb95f` reserved for questions/permissions).

### 6.1 States in `work/design-510/`

- **Placement (`01-placement-overview.png`, `02-placement-pagebar.png`)**: `Overview` `待送訊息` section vs. crowded 5th page bar tab.
- **Empty, single, long (`03-states-empty-single-long.png`)**: quiet empty card, single card with `#1`/sender/wait time/text/`插話送出`, and 3-line clamped long card with `展開全文` / `收合`.
- **Many messages (`04-many-scroll.png`)**: 8+ messages scrolling inside the queue container without pushing away header, status line, page bar, or task summary.
- **Steer confirmation & outcomes (`05-steer-flow.png`)**: inline card confirmation (`取消` / `確定插話`), `正在送出…` (button disabled), `已交給代理`, and `送出失敗` with reason while keeping the message queued.
- **Steer unavailable (`06-steer-blocked.png`)**: disabled button with amber reason text only for permission/question; disabled button with plain gray text for user draft (amber reserved for prompts waiting on the user); no button with plain text (`這個代理不支援插話，會在這一輪結束後依序送出。`) for unsupported agents. *(Design note: whether `agy` can be steered is not measured yet; keep that note in docs, not in UI copy.)*
- **Turn-end handover (`07-turn-end-handover.png`)**: `#1` hands over and leaves the list, `#2` promotes to `#1`.
- **Long wait inside a long turn (`10-long-wait.png`)**: message waiting `3 小時 12 分` renders calmly with slightly brighter cool slate text (`#cde7f5`) and plain gray note — **no amber**, no blinking, no notification, no focus stealing — so the user can spot a stuck message and steer if desired.
- **Quiet outside indicators, narrow overlay, keyboard (`08-indicators-and-narrow.png`)**: blue-grey count on tab strip and Inspector toggle; `< 60 cols` right-side overlay (`min(320 px, viewport - 24 px)`) with `返回` and `關閉`, zero terminal PTY resize.

### 6.2 Keyboard and arrival invariants

- Arriving messages **never** steal focus, **never** open a collapsed Inspector, **never** switch tabs or pages, and **never** resize the terminal.
- Focus order inside Inspector: `返回 / 關閉` → page bar → per-message `展開 / 收合` → `插話送出` → (when open) `取消` / `確定插話`.
- While focus is in the terminal, the queue consumes zero keys.
- Overlay `Esc` priority (matches `#501`): 1. cancel IME composition → 2. close inline steer confirmation → 3. close overlay and return focus to terminal.
- Explicit exclusions: no priorities, no replies, no search.

## 7. Test checklist (for after `#507` merges)

| #510 Acceptance Criterion | Test / Verification | File (planned) | Stand-in / Runner |
|---|---|---|---|
| Message sent while working waits until turn ends, delivered once (Claude Code, Codex, `agy`) | `queued_message_waits_for_turn_end_and_delivers_once` | `tests/msg_queue_delivery.rs` | Fake agent PTY emitting OSC 7501 `working` → `done` |
| **Real-agent check (all 3 agents)** | Send while real agent works; verify timing & exact-once arrival | Console manual check | **Console with real `claude`, `codex`, `agy`** |
| 3 messages from 2 senders arrive in FIFO order, none twice, none lost | `fifo_order_three_messages_two_senders` | `tests/msg_queue_delivery.rs` | Fake agent PTY + two stub senders |
| Inspector shows sender, text, and order of waiting messages | `inspector_overview_lists_sender_text_order` | `src/inspector_tests.rs` | `weave_desktop::testing::Harness` |
| Steer hands over exactly the chosen message, once (including race with turn end) | `steer_delivers_chosen_message_once_and_wins_race_safely` | `tests/msg_queue_steer.rs` | Fake gate + barrier forcing simultaneous turn end and steer |
| Neither CLI nor MCP can steer | `cli_and_mcp_reject_steer_and_now_flag` | `tests/msg_queue_cli.rs` | CLI binary + MCP RPC test client |
| Tab close or program change never hands message to another program; sender sees `failed` | `tab_close_and_program_change_fail_queued_message` | `tests/msg_queue_lifecycle.rs` | Fake PTY with changing `JobIdentity` / exit |
| User draft stays intact, including after steering | `user_draft_preserved_after_turn_end_and_steer` | `tests/msg_queue_steer.rs` | Fake agent input box with draft + stash |
| `msg send` returns `queued` + id; `msg history` tracks `queued` → `delivered` / `failed`; sender withdraw works | `msg_send_history_and_withdraw_states` | `tests/msg_queue_cli.rs` | Isolated test `HOME` + `rustermd` |
| Blocked states (question, permission, draft) prevent both turn-end and steer | `blocked_states_keep_message_queued_with_reason` | `src/inspector_tests.rs`, `tests/msg_queue_steer.rs` | Fake `QuestionState` / `BoxState::Draft` |
| Long-wait card shows elapsed time without amber; no focus steal or terminal resize | `long_wait_non_amber_and_no_focus_or_resize` | `src/inspector_tests.rs` | `weave_desktop::testing::Harness` + `capture_extended` |
| Narrow overlay `Esc` priority (IME → inline confirm → close) | `narrow_overlay_esc_priority_for_steer_confirm` | `src/inspector_tests.rs` | `weave_desktop::testing::Harness` |
| Codex persistent mode (`Sleeping` / `Waiting for user input`) detection | Measure real OSC 7501 / hook events | Console measurement | **Console with real `codex` `/persistent`** |
| Whether `agy` can be steered | Measure live steering behavior on `agy` | Console measurement | **Console with real `agy`** |
| `rusterm help agent`, start text, and docs state that a message waits | `help_text_and_docs_mention_queue_default` | `tests/msg_queue_cli.rs` + doc review | CLI output check |
