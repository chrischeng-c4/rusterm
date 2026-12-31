# Tab Loops

> **Status: Approved by the owner on 2026-12-30 ("採用，先做同一對話排程").**
> Approved design reference: Folio `Rusterm Design` / `design-rusterm-loop-397` **v2** (`HTML SHA256: a702852a94a3358901d04c8ccab85857a8ae44b75e469f0a1a9c5b941065e894`).
> **Current approved implementation scope:** `#398` (same-conversation loops) and the **same-conversation UI** of `#400` (inside the Tab Inspector's shared 4-tab bar `概覽` / `程序` / `問答` / `排程`, coordinated with `#501`).
> **Deferred (not implemented or enabled in this stage):** `#34` waiting message (`msg send --when-idle`), `#399` (check command loops), `#402` (new-conversation loops and session teardown), and all their open decisions. `#96` contributes only the shared safe delivery gate conditions — Ember is **not** activated and Ember's 10-minute recent-user-key quiet window is **not** applied to loops.

Epic: [#397](https://github.com/chrischeng-c4/rusterm/issues/397). Approved sub-issues for this stage: [#398](https://github.com/chrischeng-c4/rusterm/issues/398) (same conversation) and same-conversation screens of [#400](https://github.com/chrischeng-c4/rusterm/issues/400) (window and UI). Deferred sub-issues: `#34` (`msg send --when-idle` waiting messages), [#399](https://github.com/chrischeng-c4/rusterm/issues/399) (check commands), and [#402](https://github.com/chrischeng-c4/rusterm/issues/402) (new conversation). Shared delivery gate basis: [#96](https://github.com/chrischeng-c4/rusterm/issues/96).

Inspector coexistence: [#501](https://github.com/chrischeng-c4/rusterm/issues/501) owns the Tab Inspector's shared 4-tab bar (`概覽` / `程序` / `問答` / `排程`), the narrow-window temporary overlay container, and the `問答` page content. `#400` provides the `排程` page content, loop status badges, and loop controls without interfering with `問答` drafts or focus.

## 1. Goal, motivation and scope boundary

A user — or an agent explicitly acting for the user — tells Rusterm once to repeat a prompt for an existing tab's conversation. Rusterm stores the loop and keeps scheduling it across window hide/close, app restarts, and `rustermd` restarts.

Why Rusterm owns the loop instead of the agent:

- Background agent timers stop when a session restarts and often expire after a few weeks.
- Rusterm cannot show, pause, or stop timers that live only inside an agent.
- A timer inside the GUI window is unreliable because macOS throttles hidden windows (#318).

`rustermd` is the long-lived owner: it already runs the auto-nudge worker thread on a `Condvar` (`src/auto_nudge.rs`), receives OSC 7501 status updates (`ProgramStatus`), and tracks stable `tab_id` values (`src/daemon.rs`).

### Out of scope for this stage

- `#34` waiting message delivery (`rusterm msg send --when-idle`).
- Starting a sleeping or `not_started` tab.
- Check command loops (`#399`) and all their open decisions.
- New-conversation loops and closing previous sessions (`#402`) and all their open decisions.
- Activating Ember (`#96`) or inheriting Ember's 10-minute recent-user-key hold policy.
- Loops targeting tabs on another machine.
- Multi-step Hive pipelines (#61).

## 2. Shared safe delivery gate (borrowed from #96 / #34)

Same-conversation loops reuse the safe delivery gate conditions inside `rustermd` (the process that owns the PTY). Ember itself is **not** activated.

### Today vs. missing in repository

| Area | Today in codebase | Needed for `#398` |
|---|---|---|
| OSC 7501 record aggregation (`src/terminal/status.rs`) | `Records::shown()` returns only the single most-urgent `ProgramStatus` (`Idle < Working < Done < Error < Blocked`) with optional `job`. `Records::seen()` (`acknowledge_status`) overwrites `Done`/`Error` to `Idle`. | Inspect **all** records for any `Working` or `Blocked` entry (so a `Done` sub-task never hides an active `Working` record), preserve the raw program report before `acknowledge_status`, and verify the foreground job matches the report sender. |
| User input tracking (`src/terminal/mod.rs`, `src/daemon.rs`, `src/transport.rs`) | `Terminal` tracks `user_input_seq`; `rustermd` exposes `user_input_seq` in `SessionInfo` and `ProgramStatusReply`. | Expose `(seq, ends_line)` for half-written line detection in `rustermd`. (Do **not** enforce Ember's 10-minute `last_user_input_at` quiet window on loops.) |
| Atomic check-and-type + key hold-back (`src/daemon.rs`, `src/transport.rs`, `src/tab_input.rs`) | Window-originated input is serialized per tab in `src/tab_input.rs` (`Queue`), while `rustermd` itself has no per-session delivery queue. `InProcessTransport::send_control_input` uses `CONTROL_SUBMIT_DELAY` (`35 ms`) without daemon-level human-key hold-back. | Add daemon-side per-session delivery lock spanning atomic check + paste + delayed Enter, buffering human keys typed mid-delivery and flushing them in exact order right after Enter so zero keystrokes are lost or interleaved. |
| Draft and box inspection (`src/deliver.rs`, `src/deliver_agent.rs`, `src/input_box.rs`, `src/auto_nudge.rs`) | `src/deliver.rs` stashes Claude Code drafts with `Ctrl+S` for `msg.send` and treats whitespace-only lines as empty by Backspacing them. `src/input_box.rs` reads Claude Code (`read`), `agy` (`read_agy`), and `codex` (`read_codex`) boxes. `src/auto_nudge.rs` checks `Content::Empty` but uses unserialized `send_control_input`. | Never press `Ctrl+S`, never Backspace or clear whitespace, and never type over a draft. **Whitespace-only text counts as a draft** and keeps the gate closed. |
| Daemon capability & fail-closed behavior (`src/daemon.rs`) | `DAEMON_PROTOCOL_VERSION` is `2`; no daemon RPC exposes loop gate capabilities or detects a switched conversation. | Gate fails closed whenever state is unknown, foreground job/conversation cannot be verified, or `rustermd` is older or unresponsive. |

### One unified safety gate for every trigger

**Scheduled ticks, coalesced catch-ups, manual Run Now (`rusterm loop run <id>`), and restart recovery all execute through the exact same safety gate.** None of these paths bypasses binding checks, pause state, `unknown_after_crash` holds, pending-question checks (`ask.user` / `Blocked`), input checks (including whitespace-only draft, half-line, menu, shell mode), or trusted agent state checks. Whenever anything is uncertain, the gate **waits or explicitly refuses**.

### Trusted foreground agent, 4-part permanent binding & per-delivery `live job`

A loop's **permanent binding** has four fields:

- **Channel** (Rusterm instance / socket owner)
- **Profile** (`profile_id`)
- **Stable tab** (`tab_id`)
- **Conversation** (`conversation_id`)

The **`live job`** (current foreground process group / job identity that emitted the report) is **NOT** part of the permanent binding. It is verified **per single delivery attempt** from pre-paste check through Enter:

- Delivery is allowed **only** when a **trusted foreground agent** reports **raw `Done`** or **trusted `Idle`** (explicit fresh/idle report from the running agent, **not** derived from dismissing/acknowledging a prompt) matching the permanent 4-part binding and the current `live job`.
- **After a restart with the same conversation**: the loop does **not** stop. It **waits** for the **new foreground job's** real `Idle` / `Done` evidence. If the evidence cannot be proved, it keeps waiting.
- **Only a conversation change** (or channel/profile/`tab_id` mismatch) **stops** the loop (`停止`), pauses it, and clears pending catch-up.
- **If the process / `live job` changes mid-delivery** (between paste and Enter): **do not send Enter**, **do not clear input**, and **do not resend** — mark the attempt **`unknown_after_crash`（「結果不明（待查）」）** for human inspection.

**Never allow:** `Error`, missing/unreported status, or `Idle` produced by acknowledging/dismissing a `Done`/`Error` notice (`acknowledge_status` / `Records::seen()`).

### Blocking conditions (same-conversation loops, `#398`)

A delivery is blocked (nothing typed) whenever **any** of the following holds:

1. Input box holds **any** text, including **whitespace-only text** (spaces, tabs, newlines — whitespace counts as a draft and is never stripped, stashed with `Ctrl+S`, or Backspaced). User-facing wording: **「等你清空輸入」** (waiting state).
2. A **half-written line** is detected (`ends_line == false` / `half_written`). Waiting state.
3. An autocomplete or command **menu** is open (`/` or `@` or Codex menu). Waiting state.
4. Input box is in **`!` shell mode** (never enter or type into shell mode). Waiting state.
5. Input box or tab state is **unknown / unreadable**, bracketed paste is off, status is `Error`, unreported, or post-ack `Idle`, or `rustermd` is older or unresponsive. Waiting state.
6. Any OSC 7501 record is `Working` or `Blocked`. Waiting state.
7. The **source tab has any active question** (`ask.user` panel — **including when routed to the workspace console or folded/collapsed**), **or question state cannot be checked/verified**. Waiting state.
8. The tab is sleeping or `not_started` (same-conversation mode never starts a tab). Waiting state.
9. Any **permanent 4-part binding** mismatch (**channel, profile, `tab_id`, or `conversation_id` changed**) → delivery is blocked, pending catch-up is cleared, and the loop pauses with status **「停止」** and the reason recorded. *(A `live job` / generation change after restart with the same conversation waits for the new job's real `Idle`/`Done` evidence instead of stopping; a `live job` / generation change mid-delivery between paste and Enter enters `unknown_after_crash`.)*

*(UI wording distinction: draft/input/busy/asking/not-started/unverifiable states are shown as waiting states — e.g. 「等你清空輸入」; only binding/ownership mismatch is shown as **「停止」**.)*

### Two-phase paste-then-Enter verification

1. **Before pasting**: verify all blocking conditions above, verify the loop is neither paused nor in `unknown_after_crash`, and **durably persist** the `in-flight` attempt record (if persistence fails, **abort immediately and write nothing**).
2. **After bracketed paste and before Enter**: re-verify:
   - Same permanent 4-part binding (`channel`, `profile`, `tab_id`, `conversation_id`) **and** same per-delivery `live job` (if the process changed mid-delivery, treat as `unknown_after_crash`).
   - The input box contains the original prompt text **verbatim / intact** (no interleaving, no truncation, no extra characters).
   - No new question, prompt, menu, or `!` shell mode appeared.
3. **If any check fails or the outcome is unknown**: **do NOT press Enter**, **do NOT clear/edit/stash input**, and **do NOT resend**. Record the attempt as **`unknown_after_crash`（「結果不明（待查）」）** for human inspection.
4. **Human keystroke return**: any human keys buffered during delivery are returned in exact order after Enter on success, **and also returned in exact order if delivery fails or aborts**.

### Serialization, post-send barrier, and no busy-looping

- **Strict per-tab serialization**: multiple due loops and ordinary messages (`msg.send` / `tab.send`) targeting the same tab execute sequentially under one per-tab delivery queue/lock.
- **Previous-turn completion barrier**: after a loop prompt is delivered, `rustermd` waits until the **previous turn is confirmed received and completed** (new trusted status report from the foreground agent) before permitting another loop delivery on that tab (preventing double delivery on a stale `Done`). The barrier's raw `report_seq` baseline is captured **at actual Enter confirmation time** (not pre-paste), and a `MarkSent` resolution persists the barrier across restarts so pre-restart `Working`/`Done` reports cannot be reused.
- **Per-record `report_seq` vs. global wakeup counter, and PGID leader birth**: terminal-wide `Records.reports` remains the global wakeup/change counter, whereas a loop's completion barrier and `InFlight` intent `report_seq` must use the **selected trusted foreground record's own `Record.updated`**, never an unrelated record's report advancing the global counter (expose them as separate fields when both are needed). Foreground job generation is verified by **(PGID, leader `born_us`)**, preserving leader birth even when the leader is not a terminal holder; missing leader identity fails closed. Persisted `tab_barriers` records include optional `delivered_job: Option<JobIdentity>` and `completed: bool` (backward-compatible `serde(default)`):
  - **Unconfirmed prior turn (`completed == false`)**: a known barrier is never `max()`ed across different jobs/generations, legacy entries without `delivered_job` stay conservative (requiring order-independent `max` across fallback records and a same-job/generation `Working > delivered_report_seq -> Done > Working`), and moving to a verified different `(PGID, generation)` requires a fresh `Working` followed by a strictly newer `Done` from that **exact** same job/generation (never bare `Done` or a `Working` from another job/generation). `MarkSent` (via `resolve_unknown` or orphaned `resolve_tab_hold`) always retires prior `Working` evidence and anchors a fresh uncompleted barrier to the unknown attempt/`TabHold`'s `(expected_job, report_seq)`.
  - **Confirmed completed prior turn (`completed == true`)**: once a new `InFlight` attempt is persisted after passing the gate, the previously satisfied barrier is marked `completed = true` so a subsequent `MarkNotSent` resolution across restarts never resurrects the already-satisfied barrier from record history. *(Unit/synthetic verified only; live hardware verification pending.)*
- **No busy-looping**: overdue loops that are blocked sleep on the `Condvar` until a relevant state change or the next scheduled wakeup; they never spin or poll in a tight loop.
- **Draft/half-line clear vs. human command submission, and pre-write question revocation** *(required specification; not all items are implemented or live-hardware verified)*:
  - **Clearing a draft or half-line without submitting a human command**: the existing one-shot input-clear watcher wakes and re-evaluates without requiring a new OSC status report and without busy-looping.
  - **Human command submission (Enter or equivalent input)**: enqueueing or clearing a half-line may still wake re-evaluation, but it **never proves that the human turn has finished**, and the loop **must not paste ahead** between human enqueue and the actual PTY write. Delivery must wait for **new completion evidence after that human submission** from the same trusted foreground job/generation — never stale `Done`, post-ack `Idle`, another job/generation, or another tab.
  - **Loop's own Enter**: the Enter submitted by the loop itself must **not** be double-counted as human work.
  - **Preserved invariants**: existing wakeup/ordering guarantees, no automatic clearing or answering, and conservative unknown waits remain unchanged. When uncertain, keep waiting; ordinary keyboard input and programmatic commands receive no expanded authority.
  - **Pre-write question revocation**: immediately before the actual paste or Enter PTY write, if trusted question clearance is revoked or a new question appears, refuse this attempt; if text has already been pasted and Enter has not been sent, keep the attempt held (`unknown_after_crash`) and do not retry.
- **Explicit user-clicked `Run command` (`Live::run_shown`) vs. ordinary human keys** *(required specification; not yet implemented or live-hardware verified)*:
  - **Ordinary human input preserved**: free typing, arrow keys, and ordinary pastes keep their existing FIFO buffering and ordered replay under the per-tab delivery lock. Ordinary `UserChecked` and existing programmatic `WriteCheckedSteps` remain unchanged.
  - **Whole-command `WriteHumanCommandSteps` contract**: clicking `Run command` in the existing UI (no new UI or mode) re-checks `still_shown` first and sends the command as a dedicated `WriteHumanCommandSteps` RPC (same `(pause_ms, bytes_b64)` shape as `WriteCheckedSteps`). The entire batch's shape, byte sizes, and fixed delays are validated before any write starts; only the two existing shapes are allowed: Claude Code `b"!"` (`0 ms`) → paste (`35 ms`) → `b"\r"` (`20 ms`), or a single batch (`paste` + `b"\r"`, `0 ms`) for other programs. Delays remain off the UI thread.
  - **Guard held across all steps & no buffered replay**: `WriteHumanCommandSteps` acquires that tab's shared per-tab delivery guard at start and **holds it continuously across all steps including inter-step delays**, releasing it only upon completion or failure and replaying any ordinary human keys buffered during the batch in exact FIFO order. If the guard is busy at start, the entire batch is rejected, never enters the held human-key buffer, never replays after unlock, and never falls back to step-by-step `UserChecked`.
  - **Human input & barrier semantics preserved**: every successful non-empty step increments `user_input_seq` by `1` and updates half-line tracking; while queued/in-flight, pending state blocks loop delivery, and **only actually submitting the command's Enter arms the fresh-completion barrier** (`!` and bracketed paste alone must never arm it). The daemon's programmatic write path (`WriteCheckedSteps`) is not substituted.
  - **Independent capability flag & fail-closed compatibility**: support is advertised solely by `HelloInfo.supports_human_command_steps` (defaults to `false` when omitted on older daemons) — never inferred from `supports_loop_gate`, other flags, or `protocol_version = 2`. New Windows verify it before dispatch: if unsupported, refuse **only** that command while keeping the connection and ordinary human input working; once dispatched, disconnect or any error **never** falls back to `WriteUser`, `UserChecked`, or `WriteCheckedSteps`, and never retries. Existing background safety limits remain unchanged.

## 3. Approved mode: same-conversation loops (`#398`)

1. **Stable binding**: Each loop binds to one stable `tab_id` and the active conversation ID in that tab. It never routes to another tab, even if a numeric `session_id` is reused.
2. **Unified gate**: Scheduled runs, coalesced catch-ups, manual Run Now, and restart recovery all pass through Section 2.
3. **No sleeping-tab wake**: If the tab is `not_started`, nothing is started and nothing is typed; the loop waits and shows the reason and original due time.
4. **Coalescing**: While unpaused, multiple missed ticks (Mac sleep, closed/restarted app or `rustermd`, busy agent, asking user, draft including whitespace, or `not_started` tab) coalesce into **at most one** pending run.
5. **Waiting display**: While waiting, the loop records and displays the blocking reason and **original due time** (`original_due_at`), without guaranteeing that the next cycle will execute.
6. **Delivery**: When blocking conditions clear, the single coalesced run is re-evaluated through the same gate and delivered once, advancing `next_due` to `now + interval`.
7. **Conversation switch**: If another conversation runs in the tab, delivery is blocked, pending catch-up is cleared, and the loop pauses with status **「停止」**.
8. **Human keystroke protection**: Human keys typed while the loop submits are buffered by `rustermd` and replayed in exact order right after Enter with none lost or interleaved.
9. **Non-destructive pause and remove**: Pausing, Pause All, or removing a loop stops future scheduling and clears pending catch-ups without closing any existing conversation or process.

## 4. Scheduling, pause/resume, attempt ledger and persistence

### Scheduling, pause/resume, and coalescing

- **Minimum interval**: `1m`. Supported duration units: `m`, `h`, `d` (e.g. `1m`, `10m`, `2h`, `1d`).
- **Maximum loops per tab**: `20`.
- **No automatic expiry**: loops do not silently expire after weeks. The UI lists age, next due time (or waiting reason + original due time), and last result.
- **Pause clears pending catch-up**: pausing individually or via Pause All immediately clears any pending/coalesced run (`pending_catchup = false`, `missed_count = 0`, `original_due_at = null`).
- **Resume starts from next full cycle**: resuming schedules `next_due = now + interval`; it never fires retroactively for intervals missed while paused.
- **Pause All preserves individual pauses**: each loop stores separate `paused_individual` and `paused_by_global` flags (effectively paused when either is true). **Pause All** sets `paused_by_global = true` and clears pending catch-ups for all loops without altering `paused_individual`. **Resume All** clears only `paused_by_global` and resets those loops to `now + interval`, leaving individually paused loops paused.
- **Zero idle wake-ups**: when no active loops exist, the `rustermd` loop worker sleeps indefinitely on its `Condvar` until a loop is added or resumed. With active loops, it sleeps until the earliest `next_due`.

### Delivery attempt ledger and crash recovery (no blind resend)

- **Durable write-ahead persistence**: before writing to the PTY, every `in-flight` delivery attempt is durably persisted with `attempt_id`, timestamp, trigger source (`scheduled` / `catchup` / `manual` / `restart`), and metadata (never the prompt body). **If persistence fails, nothing is sent.**
- **Atomic state updates**: delivery outcome, `next_due`, and `pending` (`missed_count`, `orig_due_at`, `waiting_reason`) are persisted **atomically** (temp file + rename).
- **Unknown outcome after partial send / lost link / crash / restart**: any partial send, lost connection, unverified paste-before-Enter, or restart while an attempt is `in-flight` marks the attempt **`unknown_after_crash`（「結果不明（待查）」）** and puts the loop into a hold state (**no blind resend**).
- While an attempt is `unknown_after_crash`, scheduled ticks, restart recovery, and Run Now all refuse to resend automatically. The user must inspect the tab and explicitly resolve it as either **「標記為已送出」** or **「確認未送出，恢復排程」** (scheduling from the next cycle).

### Security, caller verification, and log redaction

- **Caller and profile verification**: control-plane and daemon handlers verify the caller's identity and `profile` server-side from authenticated peer/session context (`getpeereid`, socket ownership, verified caller binding). Never trust caller-supplied `profile`, `tab_id`, or `session_id` fields on their own.
- **Control-character rejection**: refuse labels or prompts containing unsafe control characters (C0/C1/DEL/ESC, bidi override characters, or terminal escape injection sequences). Allowed line breaks in pasted prompts are validated explicitly and never converted into shell commands.
- **No prompt body in ordinary logs**: never write loop prompt text into general logs, crash diagnostics, or error strings; record only `loop_id`, label/metadata, outcome code, and safe reason.

### Tab lifecycle

- Closing a tab ends its loops; they never run against another tab or a reused numeric `session_id`.
- Reopening with `⌘⇧T` restores the tab's loops in `paused` state (`paused_individual = true`, pending cleared).
- Pausing, Pause All, or removing a loop **never** closes or kills an existing running conversation or process.

### Limits and persistence

- Minimum interval: `1m`.
- Maximum loops per tab: `20`.
- Prompt text size limit *(proposed, to confirm if adjusted)*: `64 KiB` for typed same-conversation prompts.
- Exceeding any limit is refused immediately with a clear reason.
- Saved in a user-only (`0600`) JSON file inside the instance data directory, written atomically via temp file and rename.
- A corrupt file is preserved beside the new empty state file, and the reason is shown to the user.
- If a window connects to an older `rustermd` that does not support loops, no loop data is lost, the gate stays closed, and the UI states that a full restart of `rustermd` is required.
- The bundled loop skill ships with Rusterm and obeys the same integration switch (`RUSTERM_AGENT_CONTEXT=0`) as the other skills.

### Daemon scheduler startup, isolation, and shutdown (`#398` / `#507`)

- **Single owned store and clock**: When `rusterm daemon serve` starts normally, it attaches **at most one** single-writer loop scheduler (`DaemonState::attach_loop_scheduler`) owning that channel's `FileLoopStore` (`loops.json`, `0600`, atomic temp-and-rename) and `SystemLoopClock`.
- **Instance data path, custom socket mapping, and cross-process isolation**:
  - Release channel (`com.faberline.rusterm`) uses `~/Library/Application Support/rusterm/loops.json`.
  - Preview channel (`com.faberline.rusterm.preview`) uses `~/Library/Application Support/rusterm-preview/loops.json`.
  - **Channel directory compatibility & ownership**: existing Release/Preview directories created by the App's `create_dir_all` may be owned by the current user with mode `0755`. Existing formal channel directories are accepted when the owner is the current user and neither group nor others have write permission (`(mode & 0o022) == 0`); never `chmod` an existing directory. Newly created formal channel directories use mode `0700`. Channel data files (`loops.json`) and lock files (`loops.json.lock`) require mode `0600` (an existing `0644` lock file is rejected as invalid and must not be reused).
  - **Confirmed `HOME` and symlink-free ancestors**: formal channel paths must reside under the confirmed absolute `HOME`. No intermediate directory component (such as `Library`, `Application Support`, or the channel directory itself) may be a symlink pointing elsewhere.
  - Unknown or special channels (including `RUSTERM_HIVE_PREVIEW` or any unrecognized channel mode) **never** fall back to either the Release or Preview store; they default to disabled (`supports_loop_gate = false`).
  - Tests using an isolated `HOME` keep their default channel store strictly inside that isolated `HOME` and **never** point to real user data. Distinct from isolated-`HOME` defaults, each custom `--socket <path>` / `RUSTERM_PTY_SOCKET` maps to a unique isolated store in the same private directory (`0700`, owner is the current user and `(mode & 0o077) == 0`) by appending `.loops.json` to the socket file name (`<socket>.loops.json`), with a separate exclusive cross-process lock file (`<socket>.loops.json.lock`, `0600`). After canonicalization/symlink checks, the resolved store and lock paths **must not** point to either the Release or Preview `loops.json` (or their directories/locks), and custom aliases must not continue writing through a mutable original alias path. If uniqueness or isolation cannot be proven, the daemon keeps the scheduler unattached and `supports_loop_gate = false`.
  - Never rely solely on the in-process `DaemonState` slot or an arbitrary caller-supplied store path to prevent two daemon processes from race-writing the same file. Cross-process single-writer protection (an exclusive per-store `flock` on `<store>.lock` held for the lifetime of the attached scheduler) must be acquired before any `load`, backup, or `save`; a second daemon process observing an already-locked store refuses to attach/write it and keeps `supports_loop_gate = false`.
- **Waiting when identity or question state is unknown**:
  - While a tab's live conversation identity is `None`/ambiguous or `AskingChanged` has not been received (`QuestionState::Unverifiable`, or disconnected window), the scheduler waits conservatively with zero paste and zero Enter and never fabricates empty question state or falls back to cached/numeric IDs.
- **Startup outcomes and capability reporting (`HelloInfo::supports_loop_gate`)**:
  - **Store does not exist yet** (`NotFound` explicitly confirmed): starts cleanly with an empty in-memory state (`0` loops, parked on `Condvar` with zero wake-ups), marks scheduler ready only after worker spawn succeeds.
  - **Unreadable or unverifiable path**: any I/O, permission, metadata, or symlink-check error is **never** treated as "does not exist"; existing data stays untouched, the scheduler does not attach, and `supports_loop_gate = false`.
  - **Corrupt store file**: preserves the corrupt file beside a new empty state file (per `FileLoopStore::load`) and records the warning without crashing `rusterm daemon serve`; if backing up the corrupt file or saving fails, existing data or any complete conservative snapshot and existing corrupt backups must remain preserved (never silently overwritten or discarded), the gate stays `false`, and existing terminal/RPC/auto-nudge features continue unaffected.
  - **Recovery / initial `save` failure** (e.g., recovering a persisted `InFlight` attempt fails to persist `UnknownAfterCrash` + `tab_holds`): refuses to spawn the scheduler worker, keeps `supports_loop_gate = false`, preserves prior data or a complete conservative snapshot and any existing corrupt backups (no silent overwrite/loss), sends zero bytes, and leaves all other `rusterm daemon serve` capabilities running.
  - **Duplicate attach / duplicate start**: the in-process scheduler slot is claimed **before** any `store.load()` or `store.save()`. A duplicate `attach_loop_scheduler` call never touches the store, never spawns a second writer, and returns a non-owning handle (`owns_worker = false`) whose `Drop` cannot stop the active worker.
  - **When `supports_loop_gate` turns `true`**: strictly **after** path isolation, cross-process lock, recovery, required initial save, and worker `thread::spawn` all succeed, while `!shutting_down && !stop && !finished`. If a runtime save error or worker exit occurs, `ready` is revoked immediately (`false`).
- **Runtime persistence failures (all write sites)**:
  - Any persistence failure — whether during `on_tick` (`Stop` / `Wait` save) or inside `deliver_due_once` (pre-paste `InFlight` write-ahead save, pre-Enter intent save, or post-Enter outcome save) — immediately stops subsequent scheduling/dispatch (`ready = false`, `stop = true`), preserves pending-review / hold state without blind resending, and never misreports delivery success.
  - Note: if a directory `fsync` fails after an atomic `rename`, the exact pre-rename byte sequence cannot be guaranteed unchanged; the invariant is that either the prior data or a complete conservative snapshot (plus any existing corrupt backups) remains preserved without silent overwrite/loss, the gate closes (`false`), and blind resending is forbidden.
- **Graceful shutdown and bounded join**:
  - Externally, only the owner handle (`owns_worker = true`) and `DaemonState::shutdown()` may signal stop (`ready = false`, `stop = true`, `Condvar::notify_all()`); internally, the scheduler worker itself may also self-stop on a persistence failure (as above).
  - Stopping waits up to a bounded timeout (`LOOP_SCHEDULER_STOP_TIMEOUT`, currently `5s`) for the worker to mark `finished = true` before calling `JoinHandle::join()` (never joining under daemon/scheduler locks, no `Arc` cycles).
  - If the worker does not exit before the deadline, the stop routine does not claim completion and keeps the slot occupied with `stop = true` and `ready = false` so no competing writer can be started against the same store.

## 5. CLI, control plane and MCP (same-conversation stage)

All commands follow the output and exit-code conventions of [control-plane.md](control-plane.md) (`0` done, `1` not done, `2` usage error, `3` outcome unknown).

```text
rusterm loop add --every <1m|10m|2h|1d> [--tab <id>] [--name <label>] <text> [--json]
rusterm loop list [--ws <ws>] [--tab <id>] [--json]
rusterm loop pause <id> [--json]
rusterm loop resume <id> [--json]
rusterm loop remove <id> [--json]
rusterm loop run <id> [--json]
rusterm loop pause-all [--json]
rusterm loop resume-all [--json]
```

- Without `--tab`, `add` targets the verified calling tab (`RUSTERM_TAB_ID` / `RUSTERM_SESSION_ID` verified against peer/caller context, never trusted blindly from arbitrary fields).
- `--new-session` (`#402`) and `--check` (`#399`) are **not** implemented or enabled in this stage.

### Explicit mutation & recovery API semantics

| Operation | Effect on `pending` (`missed_count`, `orig_due_at`) | Effect on `unknown_after_crash` (`pending_review`) | Effect on `next_due` | Can trigger immediate send? |
|---|---|---|---|---|
| **Run Now** (`loop.run`) | Unchanged if blocked; cleared if delivered | **Refused** (cannot bypass `unknown_after_crash`) | Unchanged if blocked/paused/stopped; `now + interval` if delivered | Only when unpaused, bound, not `unknown_after_crash`, and full gate passes |
| **Edit** (`loop.update`) | Preserved if still waiting; never converted into a forced send | **Never cleared** (cannot edit away `unknown_after_crash`) | Recomputed to `now + interval` if `interval` changes while active; unchanged if paused | **No** (editing never resends or changes permanent 4-part binding; `job` + `generation` is checked per delivery) |
| **Pause** (`loop.pause`) | **Cleared** (`0`, `null`) | **Preserved** (hold stays until resolved) | Suspended until resumed | **No** (never closes running process) |
| **Resume** (`loop.resume`) | **Cleared** (`0`, `null`) | **Preserved** (remains blocked until resolved) | Recomputed to `now + interval` | **No** |
| **Remove** (`loop.remove`) | **Cleared** | Snapshot retains `pending_review` if undo is invoked | Removed (stops future scheduling) | **No** (never closes running process) |
| **Undo remove** (`loop.restore`) | **Cleared** (`0`, `null`) | **Preserved** if the removed loop was `unknown_after_crash` | Restored **`paused`** (`paused_individual = true`); `next_due` set on later resume | **No** |
| **Resolve Unknown** (`LoopResolveUnknown`: `mark_sent` / `mark_not_sent`) | **Cleared** (`0`, `null`) | **Cleared** after appending human-resolution ledger record | Recomputed to `now + interval` | **No** (never auto-sends on resolution) |

| Layer | Methods / messages (this stage) |
|---|---|
| Control socket RPC | `loop.add`, `loop.list`, `loop.pause`, `loop.resume`, `loop.remove`, `loop.restore`, `loop.update`, `loop.run`, `loop.resolve_unknown`, `loop.pause_all`, `loop.resume_all` |
| `rustermd` requests | `LoopSync` / `LoopAdd` / `LoopList` / `LoopUpdate` / `LoopRemove` / `LoopRestore` / `LoopRunNow` / `LoopPauseAll` / `LoopResumeAll` / `LoopResolveUnknown` |
| `rustermd` push events | `DaemonPush::LoopStateChanged`, `DaemonPush::LoopFired { session_id, loop_id, label }` |
| MCP tools | `rusterm_loop_add`, `rusterm_loop_list`, `rusterm_loop_pause`, `rusterm_loop_resume`, `rusterm_loop_remove`, `rusterm_loop_run` |

### Same-conversation command & daemon RPC contract (Batch A/B — planned, not yet implemented)

> **Implementation status:** The scheduler worker (`DaemonState::attach_loop_scheduler_with_lock`), pure `LoopEngine`, `FileLoopStore`, and `HelloInfo::supports_loop_gate` exist. The single-writer command channel (Batch A) and `DaemonRequest::Loop*` / `DaemonResponse::Loop*` / `DaemonPush::Loop*` / `control.rs` / `cli.rs` / `mcp.rs` wiring (Batch B–D) are **not yet implemented**.

- **Single-writer ownership and immediate wake-up**:
  - The single attached scheduler thread owns both `LoopEngine` state and all `FileLoopStore` writes. No other thread mutates `LoopEngine` or writes `loops.json`.
  - External operations (`add`, `list`, `update`, `pause`, `resume`, `remove`, `restore`, `run`, `resolve_unknown`, `pause_all`, `resume_all`) follow a fixed ordering: **enqueue** into a **bounded** command queue first, **notify** the `Condvar` (monotonic wake generation) immediately, and then perform a **bounded wait** on the per-request reply channel.
  - While the scheduler is mid-paste (after paste, before Enter), `pause`, `remove`, and `edit` must preserve their ability to block/invalidate Enter at the pre-Enter check and must **not** return success prematurely before the in-flight attempt is invalidated or resolved.
  - Every mutating command persists atomically before reporting success. If persistence fails, the worker latches `save_failed`, immediately revokes `supports_loop_gate` (`false`), stops further dispatch, and returns `StoreFailed` (never claiming success).
- **Bounded queue, timeout/cancellation, and unknown outcome**:
  - Commands rejected before entering the worker (queue full, scheduler unattached, stopped, or `save_failed`) return `not_done` (never touching disk and never sending PTY input).
  - Read-only queries (`loop.list`) and non-sending mutations that time out or lose their reply before confirmation return explicit error / `unknown` without retrying blind side effects.
  - **`LoopRunNow` (`loop.run`) never retries and never falls back**: once dispatched to the daemon/worker, any client-side timeout, cancelled wait, or lost reply returns `Outcome::Unknown` (CLI exit code `3`) rather than `not_done`, and **must never overwrite** a `Delivered` outcome that was already durably persisted on the daemon side.
  - Only genuinely uncertain writes (e.g. `InFlight` without confirmed completion, partial send, or lost link before confirmation) enter `unknown_after_crash`（「結果不明（待查）」）hold. A post-Enter save failure or directory `fsync` error after atomic `rename` must **never** be falsely reported as "not sent" (`not_done`).
- **Stop, restart, and legacy daemon rejection**:
  - On `DaemonState::shutdown()`, owner handle stop, or runtime `save_failed`, the worker rejects queued/new commands immediately with a safe error.
  - `LOOP_SCHEDULER_STOP_TIMEOUT` (`5s`) is the bounded **wait limit** for shutdown/stop: if the worker has not exited by the deadline, `ready` / `supports_loop_gate` remain `false` and the `loop_scheduler` slot and cross-process store lock are **not** released so no competing writer can start.
  - Clients check `HelloInfo::supports_loop_gate` before issuing mutating or `loop.run` requests. If an older daemon omits the field (default `false`) or reports `false`, clients fail closed immediately with a message requiring a full `rustermd` restart — never mutating the store, never falling back to `WriteUser`, and never retrying.
- **Caller identity, target verification, and authorized scope**:
  - **Never trust caller-supplied `verified`, `profile`, `tab_id`, or `session_id` fields.**
  - **Same UID (`getpeereid`), environment-based `cli::add_caller`, or `is_tab_owner` alone do NOT prove tab identity.** The server must independently verify the caller's peer/session context or trusted window binding, and must reject forged claims even when they name an existing `tab_id` or `profile`.
  - **Authorized scope applies to `loop.list` AND every mutation** (including `pause_all` and `resume_all`): all reads and mutations are restricted to the caller's verified `profile` and authorized tabs (`--ws` / `--tab` only narrow within that scope). Records from another `profile`, workspace, or unauthorized tab are never leaked or modified.
  - **Existing proof APIs vs. current gaps**:
    - *Already present*: `peer::check_path` / `peer::check_peer` (`getpeereid` same-UID socket check); `cli::add_caller` injecting `_caller` when `is_tab_owner` holds (convenience hint only, not server proof); `ManagedSession` holding `binding.profile_id` and stable `tab_id`; `DaemonState::find_unique_session_by_binding` matching `(channel, profile, tab_id)` uniquely; `OsConversationAdapter` resolving `agy` `presence/*.lock` on macOS.
    - *Current gaps (fail closed until wired)*: `control.rs` / `daemon.rs` do not yet derive a verified server-side `CallerContext` from trusted peer/window bindings for `loop.*` requests or cover `Loop*` in `DaemonRequest::of_a_tab`; `MacOsEvidenceQuery::read_claude_pid_meta` (Claude `sessions/<pid>.json`) and Codex `--no-daemon` launch-time metadata are not yet wired (both currently return `None` / `false`, keeping live resolution fail-closed).
- **First planned `snake_case` daemon wire contract (`loop_list` — planned, not yet implemented)**:
  - Request (sent over the daemon Unix socket once Batch B is implemented):
    ```json
    {"op":"loop_list","tab_id":"tab-1"}
    ```
    (`tab_id` is optional; caller-supplied `verified` or `profile` fields are ignored or rejected.)
  - Success response (filtered server-side to the verified caller's `profile`, never containing records from another profile):
    ```json
    {"kind":"loop_list","records":[]}
    ```
  - Unauthorized / unverified error response (zero data leaked):
    ```json
    {"kind":"error","message":"loop caller identity could not be verified"}
    ```
- **Limits and prompt text privacy**:
  - Existing limits apply uniformly across RPC, CLI, and MCP: minimum interval `1m` (`60_000 ms`), maximum `20` loops per tab, maximum `64 KiB` UTF-8 prompt body, and rejection of unsafe control characters.
  - Prompt body text is **never** written into ordinary logs, error messages, crash diagnostics, push event payloads (`DaemonPush::LoopFired` carries only `{ session_id, loop_id, label }`), or the delivery attempt ledger (`DeliveryAttempt`).

## 6. Approved same-conversation UI (`#400`, aligned with `#501`)

Approved design: Folio `Rusterm Design` / `design-rusterm-loop-397` **v2** (`HTML SHA256: a702852a94a3358901d04c8ccab85857a8ae44b75e469f0a1a9c5b941065e894`).

- **Parallel 4-tab Inspector (`320 px`)**: right panel uses **`概覽`、`程序`、`問答`、`排程`** in this exact order. The count badge sits **outside** the tab button so the DOM text and accessible name of the fourth tab remain strictly **`排程`** while preserving the visible count.
- **Coexistence with `#501`**: `#501` owns the shared tab bar, narrow-window overlay container, and `問答` content. Switching between `問答` and `排程` preserves all drafts and step positions. Answering a waiting question in `問答` clears the blocking state and re-evaluates any unpaused pending loop through the unified gate.
- **Narrow-window temporary overlay**: below the docked width threshold, the Inspector auto-collapses and never auto-opens on background events. Only explicit user action opens it as a temporary right-hand overlay above the terminal without compressing terminal columns/rows; `Esc`, scrim click, or `返回終端` closes it and returns focus to the terminal.
- **Zero focus stealing**: background ticks, firing, blocking, and incoming questions never steal keyboard focus from the terminal, draft box, or filter inputs.
- **Separated global actions**: in the top bar, **`全部工作`** and **`暫停全部` / `恢復全部`** are separate buttons with a divider and clear spacing.
- **Plain-language copy**: no internal issue numbers, daemon names, protocol jargon, or unnecessary internal explanations in user-facing UI. Draft/whitespace shows **「等你清空輸入」**; only conversation/ownership mismatch shows **「停止」**.
- **Waiting display**: shows blocking reason and **original due time** (`原定 HH:MM`), explicitly noting that execution is **not guaranteed** on the next cycle.
- **Delivery attempt history and crash recovery**: each loop card expands **「投遞紀錄」** with full wrapped text (no ellipsis truncation, scrolls inside the panel without covering controls). On `unknown_after_crash`, the card displays **「待查（不重送）」** with **「標記為已送出」** and **「確認未送出，恢復排程」**.
- **Per-loop actions**: Pause/Resume, Run Now (through the unified gate), Edit, Attempt History, and Delete with Undo (`Z`).
- **Tab strip badges**: show active, paused, waiting for user, waiting (`等你清空輸入` / busy / not started), unknown (`待查（不重送）`), and stopped.
- **Inline terminal notice**: loop-delivered messages display an inline notice strip with the loop origin tag.
- **Hidden window**: performs no timer or polling work for loops; all scheduling runs in `rustermd`.

## 7. Deferred scope and open decisions (not in this stage)

The following remain **deferred and disabled** until separately approved and designed:

| Issue | Deferred item | Open decisions kept for later |
|---|---|---|
| `#399` | Check command loops (`--check`, `rusterm loop last <id>`, Rush execution, dedup, global cap of 2) | `not_started` tab check behavior; `--on-repeat once|always` default; `64 KiB` output tail limit; CLI/MCP naming |
| `#402` | New-conversation loops (`--new-session`, dedicated tab creation, session teardown, `--max-run`, human confirmation for agent-created loops) | Previous session lifetime (close right before next run vs. earlier); `--max-run 2h` default and `none` option |
| `#34` | Waiting message delivery (`rusterm msg send --when-idle`) | Out of scope for this batch |
| `#96` | Ember bridge activation | Not started by `#397`; only shared safe delivery gate conditions are reused |

## 8. Implementation order (this stage)

1. **Independently testable state, scheduler, and storage**: loop record model, `1m` min / `20`-per-tab limits, pause/resume flags (`paused_individual` / `paused_by_global`), missed-tick coalescing, delivery attempt ledger + `unknown_after_crash` hold, injectable fake clock, and atomic `0600` JSON persistence with corrupt-file preservation.
2. **Daemon gate & `#398` integration**: shared safe delivery gate in `rustermd` (all OSC 7501 records, `(seq, ends_line)`, draft incl. whitespace-only, mid-delivery key hold-back, fail-closed on older daemon), `Condvar` scheduler with zero idle wake-ups, CLI/RPC/MCP, and bundled skill obeying `RUSTERM_AGENT_CONTEXT=0`.
3. **Approved `#400` same-conversation UI**: `排程` tab inside `#501`'s shared 4-tab Inspector (badge separated from label), separated `全部工作` / `暫停全部`, waiting reason + original due time, wrapped `投遞紀錄`, `unknown_after_crash` resolution controls, undo delete, inline notice, and headless UI verification.

## 9. Test strategy (TDD)

- **Injectable clock**: scheduling, coalescing, pause/resume next-cycle math, and `unknown_after_crash` holds use a fake clock — zero real waiting.
- **Trusted foreground & 5-part binding matrix**: verify delivery runs only on raw `Done` or trusted `Idle` matching `(channel, profile, tab_id, conversation_id, live job)`; verify `Error`, unreported, and post-ack `Idle` stay blocked.
- **Unified gate matrix**: verify scheduled tick, coalesced catch-up, Run Now, and restart recovery all block on paused state, `unknown_after_crash`, text draft, whitespace-only draft (`"   "`, `"\t"`), half-line, open menu, `!` shell mode, unknown/unreadable box, `Working`, `Blocked`, source-tab `ask.user` panel (including routed-to-console, folded, or unverifiable), `not_started`, and binding mismatch (auto-pause + clear pending), and do **not** wait on Ember's 10-minute recent-key window.
- **Two-phase paste-then-Enter verification**: verify target change, altered/truncated text, or new prompt between paste and Enter prevents Enter, leaves input untouched, and records `unknown_after_crash` without resending.
- **Serialization & post-send barrier**: verify multiple due loops and ordinary messages on the same tab serialize strictly; verify a second loop waits for a new status report before firing; verify overdue blocked loops do not busy-loop.
- **API semantics**: verify `edit` cannot clear `unknown_after_crash`, change binding, or force resend; verify `remove` clears pending without killing running processes; verify `undo` restores paused and preserves `unknown_after_crash`; verify `resolve_unknown` clears hold and schedules `now + interval` without sending.
- **Security & redaction**: verify caller/profile verification rejects spoofed fields; verify unsafe control characters are rejected; verify loop prompt body never appears in ordinary logs.
- **Mid-delivery human keys**: verify keys typed during paste + delayed Enter arrive in exact order right after Enter with zero loss or interleaving.
- **Durable persistence & crash recovery**: verify `in-flight` attempt is written before PTY write, storage failure aborts delivery, outcome/`next_due`/`pending` persist atomically, partial send/lost link/mid-flight restart yields `unknown_after_crash`, and no automatic resend occurs.
- **Persistence & isolation**: verify `0600` permissions, atomic temp-and-rename writes, corrupt-file preservation, older-`rustermd` fail-closed handling, and isolated temporary homes (`tests/support/home.rs`).
- **Headless UI**: verify with `weave_desktop::testing::Harness` and `surface_wgpu::Renderer::capture_extended` (4-tab coexistence with `#501`, badge separated from accessible name `排程`, narrow overlay without compressing terminal, zero focus stealing, wrapped `投遞紀錄`, separated `全部工作` / `暫停全部`, undo delete, zero work while hidden).
