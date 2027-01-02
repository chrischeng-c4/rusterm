# Message queue and steer in the Tab Inspector

Issue #510.

> **已採用，2026-12-30，擁有者授權 `rusterm:claude:console` 決定。**
>
> Approved design revision: commit `49989de4` (plus the long-wait state). Saved in Folio project **Rusterm Design**, asset `design-rusterm-msg-queue-510`, version `1`.

## 1. Decisions (2026-12-30)

Fixed by the owner and `rusterm:claude:console` (authorized by the owner on 2026-12-30):

- **Default is idle**: a message sent with `rusterm msg` waits in the tab's queue until the agent has ended its turn.
- **Visible in Tab Inspector**: a **`WAITING` list inside the `Messages` section** of the 320 px right-hand Tab Inspector (`src/msg_queue_view.rs`, `src/messages_view.rs`). Moved out of `Overview` on 2027-01-01 under #539 (PR 2).
- **User-triggered steer**: for each waiting message, the user can choose to steer (hand it over now, into the running turn), with a single inline confirmation inside the card.
- **Quiet outside indicator**: a blue-grey count (`SECONDARY_CONTAINER` `#1e3a4a` / `ON_SECONDARY_CONTAINER` `#cde7f5`) on the tab and Inspector toggle button; amber (`WAITING` `#ffb95f`) stays reserved for questions and permissions waiting on the user.
- **Decision 1 — Handover batch size**: one message for each end of a turn, first in, first out (FIFO).
- **Decision 2 — Remove / reorder in Inspector**: not in the first version. The sender can withdraw a message that still waits.
- **Decision 3 — Restart**: the queue lives in the window and, only when the window keeps its tabs (`file` is `Some`), is saved atomically to a `0600` file (`msg-queue-restart.json`) beside that file, guarded by an exclusive `0600` lock file (`msg-queue-restart.lock`) held for the life of the window. The lock is taken lazily (at startup only when `msg-queue-restart.json` exists, otherwise when the first message is saved), so a window with no messages never touches the folder. If a late lock finds that `msg-queue-restart.json` already exists, the window releases the lock, leaves that file untouched, and keeps its own queue only in memory so the next start reads the saved file. A window without a saved layout file or without the lock keeps its queue in memory and neither reads nor writes disk. After "Restart Rusterm", the new window waits up to `2 s` off the drawing thread for the exiting window's lock. In-flight messages across a restart become `failed` (`outcome: unknown`) and are never resent. Lasting shared storage comes with `#502` (one store for both).
- **Decision 4 — Long turns**: part of the first version. An agent can look at its queue and take the next message by itself between pieces of work. A Codex that sleeps or waits for input inside a persistent turn counts as idle (pending reliable detection measurement; see section 5).

### Order of the work

Updated 2026-12-30 by the owner ("do not interrupt while busy" and the queue ship first, without waiting for `#507`):

1. **Part 1 (shipped, `src/msg_queue.rs`)**: extends `src/held_text.rs` / `rpc_msg_send` so messages sent to a busy or waiting agent are queued (`queued` + `id`, exit `0`) and handed over one by one via `src/deliver.rs`. Adds `msg queue`, `msg next`, `msg withdraw <id>`, window-restart `0600` handoff keyed by `tab_id`, and `msg history` states (`queued`, `delivered`, `taken`, `withdrawn`, `failed`).
2. **Part 2 (shipped, `src/msg_queue_view.rs`, `src/messages_view.rs`, wired in `src/inspector.rs`)**: `WAITING` list (originally in `Overview`, moved to the `Messages` section on 2027-01-01 under #539 PR 2) and the quiet blue-grey count, without the steer button.
3. **Part 3 (later)**: steer button and reliable detection of persistent-mode Codex waiting.

Parts 1 and 2 ship in the same release so no queued message sits unseen. The gate of `#507` can replace the delivery check later.

## 2. Placement in the 320 px Tab Inspector

On 2027-01-01 (#539), the owner replaced the page bar (`Overview` · `Processes` · `Questions` · `Loops`, from [inspector-questions.md](inspector-questions.md)) with one column of foldable sections, and moved the waiting-message list out of `Overview` into the fourth section, **`Messages`** (see [inspector.md](inspector.md) and [inspector-questions.md](inspector-questions.md)).

Earlier two-option comparison from 2026-12-30 (superseded by #539):

| Option | Location | Trade-off |
|---|---|---|
| A (Shipped in #510 Part 2, superseded by #539) | `QUEUED MESSAGES` section inside `Overview` | Kept the 4-entry page bar uncrowded before sections replaced pages. |
| B (Superseded by #539) | 5th page next to `Questions` | Dedicated scroll area, but 5 labels squeezed 288 px width. |

## 3. Queue behavior

- **FIFO order**: new messages append at the end. A steered message leaves the queue when handed over; remaining messages keep their order.
- **Sender API**: `msg send` returns `queued` with an id right away (exit code `0`) when the agent is `Running` or `Waiting` (or when earlier messages wait ahead). Idle agent tabs (`Idle`, `Done`) with no queue ahead deliver immediately as today. `msg history` tracks `queued` → `delivered`, `taken`, `withdrawn`, or `failed`. `--when-idle` stays valid and means the default.
- **Self-inspect vs. claim**: `rusterm msg queue` lists waiting messages for the caller's own tab (**read-only** — removes nothing). `rusterm msg next` outputs the first waiting message on stdout and removes it from the queue (**not read-only** — sets history status to `taken`). Only the tab itself can inspect or take its own messages; only the sender can withdraw via `rusterm msg withdraw <id>` (sets history status to `withdrawn`).
- **Post-delivery start gap**: after handing over one message from the queue, the queue waits to observe the agent report `Running` (or `Waiting`) and then return to `Idle` or `Done` before handing over the next message. If the agent does not report starting before the gap deadline (`START_GAP_LIMIT`, 30 s in `src/msg_queue.rs`), the gap times out with a recorded log/outcome (without resending the first message).
- **Limits**: at most `50` waiting messages per tab and `64 KiB` per message; exceeding either returns a clear error before queuing.
- **No idle polling**: when all queues are empty, no timer thread or extra wake-up runs.
- **Shell and non-reporting programs**: unchanged (immediate delivery as today).
- **Window restart ("重新啟動 Rusterm")**: queued messages are saved to `msg-queue-restart.json` (`0600`) beside the window's saved tab file, keyed by stable `tab_id`, guarded by `msg-queue-restart.lock` (`File::try_lock`). A window without the lock keeps its queue only in memory. Valid files stay on disk until replaced or removed by the next state write, and only the lock holder reads or writes them. Box checks never scroll a scrolled-up tab; they wait with `"the tab is scrolled up"` until the view returns to the bottom. Message bodies are never written to logs or notifications.
- **Only the user steers**: neither the CLI nor MCP can steer (`--now` is not added).
- **Retry checks and backoff (#560)**: when a delivery try is refused with a retryable reason, the message stays `queued` and `msg history` records an obstacle-only `reason` (also for a message that `msg send` handed over at once because the tab was idle; it never asks the sender to send again and never mentions a stashed draft for a menu, while non-queued refusals such as `tab send` keep their original sentences). Retry checks read the live input box through the same rule as delivery (requiring bracketed paste and checking `LastKeys`, without typing or scrolling). When a later check finds another obstacle, `msg history` updates `reason` to that obstacle. The retry delay grows (`2, 4, 8, 16, 30 s`, capped at `30 s`) even when the box check reports empty and delivery refuses again; it resets to `2 s` when a message is handed over, when another message moves to the front, or when the agent works in between. The obstacle reason clears when the message is delivered or when the agent works on something else (including when the agent starts working during a save, where the immediate reply still says the agent is busy). A blocked retry check writes nothing to disk, including when the retry reason changes between draft and scrolled up.
- **Turn-end handover**: when the agent finishes its turn, the next waiting message is handed over once and leaves the list; the following message moves up to `#1`.
- **Blocked states (never bypassed by steer)**: a waiting agent question, a permission prompt, or a user draft in the input box is not idle. Steering does not bypass them; the message stays queued and the Inspector explains why.
- **User typing**: what the user types in the terminal is never queued.
- **`agy` steering**: `agy` keeps messages until its turn ends ([message-and-draft.md](message-and-draft.md)). Whether `agy` can be steered at all is **not measured yet**; if it cannot, the Inspector shows `這個代理不支援插話，會在這一輪結束後依序送出。` without the steer button.
- **Background work after the turn ends (#567)**: when Claude Code or `agy` finishes its turn with only background work of an allowed kind left, the agent still reports `working` (`Running`). A waiting message is handed over once both signs agree, while the tab state, counts, Auto-Ask, and close prompt stay unchanged (`Running`). In doubt, the message waits.
  - **Allowed kinds** (one list each in `src/turn_over.rs`): Claude Code allows `shell` (`monitor` waits until real-agent try 3 passes; `subagent` intentionally waits in 0.10.0 because its session file reports `busy` and has no second sign). `agy` allows `task` (`N task(s) · /tasks`, which also covers timers; `subagent` waits until real-agent try 4 passes). Any unlisted kind or mix waits.
  - **All seven rules must hold** (re-checked right before typing): (1) report is `Working` (not `Blocked`, `Error`, `Idle`, or `Done`); (2) the hook's writer process is alive, started at or before the sign, is a descendant of the tab shell, belongs to `report.job == front_job`, and is not an inner agent (`claude_session::is_inner`); (3) `over` is at least 1 s old and strictly newer than the last `start` record; (4) no Enter went into the tab since `over` (from the user or Rusterm, including every Kitty form of key 13); (5) the OSC 7501 subtask count has not changed and the state was not `Idle` or `Done` since `over`; (6) the second sign agrees (`"status": "shell"` in Claude Code's session file for that process in the tab's profile directory, falling back to the default sessions directory when unknown; `agy`'s footer starting with `? for shortcuts`, naming only allowed kinds with counts, never `esc to cancel`, truncated, or followed by unknown segments); (7) two looks 250 ms apart run outside the input queue (so user keys do not wait during the gap), followed by a final look inside the input queue right when it is the message's turn to type with fresh state and current marks; a missing state or `Error` stops delivery there too. Background handover also waits on a scrolled-up tab, a draft, or a stashed draft (never scrolls to bottom or presses `Ctrl+S`); normal delivery stays unchanged.
  - **Single delivery object (`deliver::Handover`, #567)**: each queued delivery attempt creates one `Handover` object carrying the fixed recipient (`whom`, `session_id`, `program`), the background-handover proof (`expected`, sign directories, `shell_pid`, shared `TurnMarks`) when running under `turn_over`, and the pre-Enter timestamp (`enter_sent_ns`). Every decision consults that one object:

    | Rule | Contract |
    | --- | --- |
    | 1. Nothing written yet | For a background handover, every refusal before the first byte of any kind returns to the queue to retry (`Why::Working` / `Why::Slow` or the obstacle reason) without dropping queued user keys; this includes `Ended` (when the terminal has not exited), `NotReported`, and `UnknownJob`, mapped in one place at the end of `try_now`. Only a terminal that has exited, a text that can never be sent (`NoText`, `CommandLines`), and a withdrawn message (`Gone`) end the try. |
    | 2. Fixed recipient | The background proof (`turn_over::Confirmed`) carries `over.pid` and its `start_ns` and **is** the recipient. `Handover::may_write` verifies in **every** state (including `Idle` and `Done`) that `over.pid` still runs with that `start_ns` and its process group is the foreground job of the tab's shell; mismatch or unreadable returns `Why::Working` with zero bytes typed. Ordinary deliveries from the queue keep their fixed `whom` (`For::Claude`, `For::Agent(..)`) and are otherwise as on `main`. |
    | 3. Time of Enter | `Handover::note_before_enter()` records `enter_sent_ns` and updates `marks.last_enter_ns` immediately **before** `ENTER` is handed over, never when the reply arrives later. A `Stop` after that moment belongs to this message and can release the next one even when the reply to Enter arrives late. |
    | 4. Busy and idle | `last_busy_ns` uses the timestamp captured **before** reading `state` (`observed_ns`), never a later `now_ns()`, and counts for skipping `AwaitStart` only when `last_busy_ns >= enter_sent_ns` (and `enter_sent_ns > 0`). A foreign turn or an old look at `Running` taken before this message's Enter never releases the next message. |
    | 5. Last look and write | For Claude Code and `agy`/shared agents, `Handover::may_write` and the recipient process check run after settling (`settled()` / `rests()`, and again after `takes_input()` if a blank was sent), directly before the first written byte. Nothing the window knows of may run in between: `tab_input` serializes window input and any window-side `Change::Hold` runs before `Change::Message` re-checks `may_write`. `InProcessTransport::deliver` also serializes guarded handovers through `hold_input` (#570) for direct in-process callers. |

  - **Known limit**: without changing the `rustermd` wire protocol, the window cannot observe a hold started inside `rustermd` itself (such as Auto-Ask in `src/auto_nudge.rs`). A turn or hold that runs inside `rustermd` at the same moment a `window_transport` write is sent can overlap that single write; the text then lands in the input box of the running agent, so it is neither lost nor run as a shell command.
  - **Ordinary-message item kept for `#560` part 2**: an ordinary (non-background) idle delivery checks `Idle` outside `tab_input` and does not re-check for a newly started turn directly before writing (already on `main`; recorded as an ignored test in `src/msg_queue_tests.rs`). A transient failed `look()` in `tab_input::InTurn::look` never drops queued user keys (matching `main`'s invariant).
  - **Queue and polling**: `TabState` carries `turn_over`, and one `may_send` helper governs `Ready`, `Saving`, `Retry`, `Hold`, `AwaitStart`, `Working`, and `phase_is_due`. The confirmed sign is kept across `Phase::Saving` and `Phase::HandingOver` (including for a single message or the last of two). After handing over a message, the next message waits for a **new** `over` newer than that Enter. With a draft or obstacle in the box, retry backoff still grows to 30 s and blocked checks write nothing to disk. A background watcher checks once a second **only** while at least one message waits for (or is being saved/handed over to) a `Running` tab; every change to the queue or tab state keeps the watcher in sync, so withdrawing the last message stops it and restoring a `Ready` queue on a `Running` tab starts it. With no waiting message on a `Running` tab, no watcher thread or wake-up runs. After a window restart, `TurnMarks` starts at the restart time so pre-restart signs mean waiting.
  - **Residual race**: if the background work ends between the second look and Enter, the message reaches the turn that just began (Claude Code takes it into that turn; `agy` takes it after it). It is sent once and not lost.
  - **Codex** already reports `done` with a background terminal and needs no hook.
- **Exact-once safety**: if a turn ends at the same moment the user confirms steer, the message is still handed over at most once. Closing the tab or changing its program never hands a waiting message to another program; the sender sees `failed`.
- **User draft preservation**: a user draft in the input box stays intact, including after steering.

## 4. Integration with PR `#507` (read-only analysis)

Based on PR **`#507`** (`feat/loop-delivery-397`, still open; analyzed at commit **`02e0492b1ca568067900d02169f8828e7ee4ffc9`**, before later updates on that PR) and `#502` (`feat/mailbox-502`, commit **`c89eda4c`**), read without touching their worktrees. `src/msg_queue.rs` and `src/msg_queue_view.rs` ship independently of `#507`.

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
| `LoopEngine::evaluate_gate`, `begin_delivery`, `finish_delivery_with_confirm` | Reference gate and two-phase transition flow to share once extracted/wired in the delivery layer. |

### 4.2 What the message queue must add

- Per-tab FIFO message queue in the window with atomic `0600` restart persistence (`msg-queue-restart.json`); in-flight messages across a restart are reported `failed` (`outcome: unknown`) and never resent.
- `msg send` returning `queued` + id immediately; `msg history` status transitions (`queued` → `delivered` / `failed`); sender withdraw while still queued.
- Human-only GUI steer action (CLI/MCP cannot invoke steer).
- Agent self-inspect/claim command between tasks (Decision 4), aligned with `#502`'s store.
- Tab Inspector `Messages` section `WAITING` list (moved from `Overview` by #539 PR 2) and quiet blue-grey count on tab and Inspector toggle.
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
  - UI files: `#502` also modifies `src/inspector.rs`, `src/inspector_tests.rs`, `docs/inspector.md`, and `docs/inspector-questions.md`. Rebase/coordinate carefully with `#502` around `src/inspector.rs` (where `QUEUED MESSAGES` is wired).

## 5. Codex persistent mode (`Waiting for user input` / `Sleeping`) — read-only findings

Checked read-only against `src/terminal/status.rs`, `src/lib.rs`, `docs/codex.md`, `codex --help`, and official Codex CLI docs (no real `codex`, `claude`, or `agy` started).

- **Where Rusterm gets `running` today**: `src/terminal/status.rs` parses OSC 7501 (`State::Working`). `shown_state` (`src/lib.rs:385`, mapped at `src/lib.rs:403`) turns `State::Working` directly into `Status::Running`.
- **What Codex exposes today**: `codex` (0.180.0) natively emits OSC 7501 (`idle`, `working`, `done`, `blocked` with `kind=permission`) and supports hooks (`SessionStart`, `PreToolUse`, `PostToolUse`, `UserPromptSubmit`, `Stop`). In persistent mode (`/persistent`), the TUI footer shows `∞ Sleeping` (or *Resting*) when pausing to poll without ending the turn.
- **Can Rusterm reliably distinguish persistent-mode `Sleeping` / `Waiting for user input` today?**: **No reliable signal is confirmed yet.** Neither `src/terminal/status.rs` nor `docs/codex.md` records any OSC 7501 state/sub-kind or hook event that fires when a persistent turn enters `Sleeping` or `Waiting for user input` (matching the 19-hour real case on `#510` where `tab status` stayed `running` while the screen waited for input).
- **Next step**: console must run a live measurement on Codex persistent mode to verify whether OSC 7501 or a hook distinguishes `Sleeping` / `Waiting for user input` from active `Working`. Until then, do not claim reliable idle detection for persistent-mode Codex; Decision 4 (agent self-inspect/claim) and the visible wait duration cover long turns.

## 6. Visual and interaction design

Uses the Rusterm Material Dark tokens from `src/look.rs` (`DIALOG` `#14252c`, `SURFACE_HIGH` `#1a2f38`, `SECONDARY_CONTAINER` `#1e3a4a`, `ON_SECONDARY_CONTAINER` `#cde7f5`, `PRIMARY` `#38bdf8`, `DONE` `#4ee6aa`, `ERROR` `#ffb4ab`, `ERROR_CONTAINER` `#4a181c`, `WAITING` `#ffb95f` reserved for questions/permissions).

### 6.1 Visual states

- **Placement**: `Messages` section `WAITING` list (moved from `Overview` on 2027-01-01 under #539 PR 2), followed by `Received` / `Sent` in-memory history.
- **Empty, single, long**: quiet empty card, single card with `#1`/sender/wait time/text (steer button deferred to Part 3), and 3-line clamped long card with `Show more` / `Show less`.
- **Many messages**: 8+ messages scrolling inside the queue container without pushing away header, status line, page bar, or task summary.
- **Steer confirmation & outcomes (Part 3)**: inline card confirmation, sending state (button disabled), handed over, and failure with reason while keeping the message queued.
- **Steer unavailable (Part 3)**: disabled button with amber reason text only for permission/question; disabled button with plain gray text for user draft (amber reserved for prompts waiting on the user); no button with plain text for unsupported agents. *(Design note: whether `agy` can be steered is not measured yet; keep that note in docs, not in UI copy.)*
- **Turn-end handover**: `#1` hands over and leaves the list, `#2` promotes to `#1`.
- **Long wait inside a long turn**: message waiting 3+ hours renders calmly with slightly brighter cool slate text (`#cde7f5`) and plain gray note — **no amber**, no blinking, no notification, no focus stealing — so the user can spot a stuck message.
- **Quiet outside indicators, narrow overlay, keyboard**: blue-grey count on tab strip, tab picker row, and Inspector toggle; `< 60 cols` right-side overlay (`min(320 px, viewport - 24 px)`) with `Back` and `Close`, zero terminal PTY resize.

### 6.2 Keyboard and arrival invariants

- Arriving messages **never** steal focus, **never** open a collapsed Inspector, **never** switch tabs or unfold sections, and **never** resize the terminal.
- Focus order inside Inspector: `Back / Close` → section headers → per-message `Show more / Show less` → (Part 3) steer controls.
- While focus is in the terminal, the queue consumes zero keys.
- Overlay `Esc` priority (matches `#501`): 1. cancel IME composition → 2. close inline steer confirmation (Part 3) → 3. close overlay and return focus to terminal.
- Explicit exclusions: no priorities, no replies, no search.

## 7. Verification status

- **Unit tests (Part 1 state machine & persistence)**: `src/msg_queue_tests.rs` (single `Phase` enum, pure `step()`, strict delivery deadline + per-try check, `Result`-returning 2 s writer, `Hold` box check, `Hold`/`Retry` backoff and empty-queue silence, restart wake scheduling, single-copy snapshot persistence, capacity enforcement, exhaustive matrix across `Tick`/`Saved`/`Delivered`/`BoxChecked`).
- **Unit tests (Part 2 Inspector view & count pills)**: `src/msg_queue_view_tests.rs` (tab strip, tab picker, and Inspector toggle pills, empty/many/long states, 3-line & control/direction sanitization, `Hold`/`SaveFailed` reasons, no steer controls/copy).
- **Integration tests (real window + `rustermd`)**: `tests/message_draft.rs` (idle delivery, busy/waiting/draft queuing, hidden-tab `Retry` and `Hold` live-screen checks), `tests/late_answer.rs`, `tests/cli_mcp.rs` (including `docs/agent-context.md` ≤ 1500 byte check).
- **Real-agent manual test (ignored)**: `tests/msg_queue_real_agents.rs` (run manually with live Claude Code, Codex, and `agy`).
- **Still pending (Part 3 / measurements)**: steer button + exact-once turn-end/steer race tests, Codex persistent-mode (`Sleeping` / `Waiting for user input`) detection measurement, and live `agy` steering measurement.

## 8. Background work measurements (2027-01-01, #567)

> **Background-work handover (step 2 of #567) is implemented** using the rules in [section 3](#3-queue-behavior). The measurements below explain the chosen signs and hook timings. Section 3 describes the live rule; both direct paste and queued handover wait whenever a sign is missing, stale, or contradicted.

Interactive runs used Claude Code `2.1.358` with `--model haiku --effort low --settings <temp-file>` in a pseudo-terminal (`120×36`) wrapped in `caffeinate -i` with a 240 s hard limit and the same cleaned environment described in [agy.md](agy.md#background-work-and-the-end-of-a-turn-measured-with-agy-167-on-macos-2027-01-01-567). Temporary hooks log `UserPromptSubmit`, `PreToolUse`, `Stop`, and `SubagentStop` (recording only timestamp, parent process number, event name, `stop_hook_active`, `has_agent_id`, and each `background_tasks` entry's `type` and `status`), produce no stdout, and exit 0. The runner polls only the session file matching its own `claude` process for the `status` field. All runs finished without macOS sleep; every hook line came from the run's own `claude` process. `C1` and `C3` were each run twice because the initial script picked a helper child PID instead of the `claude` PID (which `caffeinate -i` replaced in place); the re-runs captured `status` values for M6. A follow-up batch (`B3` ×2 and `B4` + 1 retry) used a full-screen VT tracker supporting `CSI r` scroll margins and `CSI X` erase characters (tested offline before running any agent) to capture reply text above the prompt box and test a message sent during a running background subagent.

| Item | Runs | Result (Claude Code `2.1.358`, `haiku`, `low`, 2027-01-01) |
| --- | --- | --- |
| M1 (`Stop` hook) | C1, C2 (×3), B3 (×2), C3, B4 (+ retry), C4, C5 | `Stop` fires once at the end of each main turn with `stop_hook_active: false` and `background_tasks` populated: `[{"type": "shell", "status": "running"}]` (C1, C2, B3, B4), `[{"type": "monitor", "status": "running"}]` (C4), `[{"type": "subagent", "status": "running"}]` (C3, B4 retry), and `[]` for `ScheduleWakeup` timer (C5). `SubagentStop` is a separate hook event, and also fires with `has_agent_id: true` after turns with no user subagent (internal prompt-suggestion runs). |
| M2 (next turn start and order) | C1–C5, B3 (×2), B4 (+ retry) | `UserPromptSubmit` fires on every turn start (follow-up message, shell exit, monitor exit, subagent handback, and timer trigger). From `idle`/`done`, root OSC 7501 `working` precedes `UserPromptSubmit` by +39 ms to +86 ms (`B3_1`: +45/+51 ms, `B3_2`: +48/+52 ms, `B4`: +43/+54 ms); because OSC 7501 already reports `working`, that hook delay is not a failure. On subagent runs (C3 and B4 retry), the root record stays `working` on follow-up message and subagent completion: `UserPromptSubmit` arrived **+48 ms** after Enter (B4 retry) and **+42 ms** after the subagent sub-record emitted `clear`. Every `Stop` precedes the root OSC 7501 report by +6 ms to +16 ms (except B4 retry turn 2, where root OSC stayed `working` with no new report). |
| M4 (message while background work runs) | C2 (×3), B3 (×2), B4 retry (subagent) | **Shell (B3 ×2, C2 ×3):** in 2 of 2 full-screen B3 runs, `⏺ PAPAYA` rendered on screen at +2 s while `1 shell still running` was still active (`UserPromptSubmit` +49–60 ms after Enter → `Stop(bg=[shell running])` → root OSC `done` +9–14 ms, session `status` returning to `"shell"`). All 3 earlier C2 runs followed the exact same hook/OSC sequence (reply text sat above the old 14-line snapshot). After the script ended, the sub-record cleared, `UserPromptSubmit` ran, and the completion notice arrived in every run. **Subagent (B4 retry, after initial B4 ran `Bash` instead of `Agent`):** `⏺ PAPAYA` rendered on screen at +2 s while the background subagent still ran (`Stop(bg=[subagent running])`, root OSC stayed `working`, session `status` stayed `"busy"`), and the subagent's `SUBDONE` completion report arrived afterwards. |
| M6 (OSC 7501 and session file `status`) | C1 (re-run), C3 (re-run), B3 (×2), B4 (+ retry), C4, C5 | **Shell (C1, B3 ×2, B4):** turn 1 `Stop` → OSC root `working` (`msg="1 shell still running"`) + sub-record `working`, session `status: "shell"`; turn 2 of C2 (×3), B3 (×2), and B4 with shell still running → OSC root **`done`** (while sub-record stayed `working` and session `status` returned to `"shell"`). **Monitor (C4):** `Stop` → OSC root `working` (`msg="1 monitor still running"`) + sub-record `working`, session `status: "shell"`. **Subagent (C3, B4 retry):** `Stop` → OSC root `working` (`msg=""`) + sub-record `working`, session `status: "busy"` (not `"shell"`); turn 2 of B4 retry kept root `working` and session `status: "busy"`. **Timer (C5):** `Stop` (`background_tasks: []`) → OSC root `done`, session `status: "idle"`. On exit of shell/monitor/subagent, the sub-record emits `clear`; after the follow-up turn ends with `background_tasks: []`, root emits `done` and session `status` returns to `"idle"`. |

### Does `"status": "shell"` match the `Stop` hook?

**No, not for every background task.** It matches `shell` (C1, B3, B4) and `monitor` (C4), where both `status` is `"shell"` and `Stop` lists a running task. For a running background subagent (C3, B4 retry), `Stop` lists `[{"type": "subagent", "status": "running"}]` while the session file reports `"status": "busy"`. For a `ScheduleWakeup` timer (C5), `Stop` lists `[]` and the session file reports `"status": "idle"`.

### Is the sign safe for Claude Code?

**Yes.** All five points pass:

1. **`Stop` per turn (passed):** Fires once per main turn with `background_tasks` for shell, monitor, and subagent (`[]` for timers), never mid-turn. `SubagentStop` is a separate hook event (also firing with `has_agent_id: true` for internal prompt-suggestion runs).
2. **Turn-start signal (passed):** From `idle`/`done`, root OSC 7501 `working` fires first (so the +39 ms to +86 ms lag to `UserPromptSubmit` is not a failure). While root stays `working` (subagent runs in C3 and B4 retry), `UserPromptSubmit` fires on every turn start (+48 ms after Enter in B4 retry, +42 ms after subagent sub-record `clear`).
3. **Hook/OSC order (known):** `Stop` precedes root OSC 7501 by +6 ms to +16 ms. From `idle`/`done`, root OSC 7501 `working` precedes `UserPromptSubmit` by +39 ms to +86 ms; while already `working`, `UserPromptSubmit` arrives +48 ms after Enter (the window during which a tab would look "turn over" although the turn runs). Note: on turn 2 with a running shell (C2, B3, B4), root OSC 7501 emits `done` even while the shell sub-record stays `working` and `Stop` reports `shell` running; with a running subagent (B4 retry), root OSC stays `working`.
4. **Message handling (passed):** `B3_1` and `B3_2` (2 of 2 full-screen shell runs) and `B4_RETRY` (1 of 1 subagent run) displayed `⏺ PAPAYA` on screen at +2 s while the background work still ran; all 3 earlier C2 runs showed the same hook/OSC sequence.
5. **Completion delivery (passed):** Every shell run received its completion notice afterwards, and `B4_RETRY` received the subagent's `SUBDONE` report afterwards.

**Failed:** nothing among the five points.

**Not proven:** a follow-up message sent while a `Monitor` runs (`C4` did not send one), and a second message sent right after the first before `Stop`.

**Limits of the measurement:** tested with `haiku` (`low`) only; earlier C2 snapshots missed the reply line above 14 rows (closed by `B3_1` and `B3_2`); the initial `B4` run used `Bash` instead of `Agent` (closed by `B4_RETRY`).

### Conclusion across all three agents (#567)

| Agent | Version / Model | Date | Safe sign proven? |
| --- | --- | --- | --- |
| `agy` | `1.6.7` / `gemini-4-hydrogen-low` | 2027-01-01 | **Yes**, when filtered by `conversationId == rootConversationId` (`is_root: true`), accepting a ~71 ms post-Enter window while OSC stays `working` before `PreInvocation(is_root: true, inv: 0)` (see [agy.md](agy.md#background-work-and-the-end-of-a-turn-measured-with-agy-167-on-macos-2027-01-01-567)) |
| Claude Code | `2.1.358` / `haiku`, `low` | 2027-01-01 | **Yes**, accepting a ~48 ms post-Enter window while root OSC stays `working` (subagent) before `UserPromptSubmit`; note turn-2 root OSC `done` with a running shell |
| Codex | `0.180.0` / `gpt-6-luna`, `low` | 2027-01-01 | Background terminal reports `done` and answers immediately (X1); active goal **not measured** (`NO_GOAL_TOOL`, see [codex.md](codex.md#background-terminal-and-goals-measured-with-codex-01800-on-macos-2027-01-01-567)) |

Step 2 of #567 implements the rule documented in [section 3](#3-queue-behavior); `monitor` (Claude Code) and `subagent` (`agy`) stay off the allowed lists until their manual real-agent tries pass, and Claude Code `subagent` waits in 0.10.0 because it has no second sign.
