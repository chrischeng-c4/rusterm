# Tab Loops

> **Status: Proposal awaiting owner confirmation.**
> No product code implements this specification yet. Screens must be added to the Rusterm Design canvas and confirmed by the owner before TDD implementation begins.

Epic: [#397](https://github.com/chrischeng-c4/rusterm/issues/397). Sub-issues: [#398](https://github.com/chrischeng-c4/rusterm/issues/398) (same conversation), [#402](https://github.com/chrischeng-c4/rusterm/issues/402) (new conversation), [#399](https://github.com/chrischeng-c4/rusterm/issues/399) (check commands), and [#400](https://github.com/chrischeng-c4/rusterm/issues/400) (window and UI). Phase 1 shared delivery gate: [#96](https://github.com/chrischeng-c4/rusterm/issues/96) and `--when-idle` of [#34](https://github.com/chrischeng-c4/rusterm/issues/34).

## 1. Goal, motivation and non-goals

A user — or an agent acting for the user — tells Rusterm once to repeat work for a tab: either a prompt for the agent, or a check command that wakes the agent only when action is needed. Rusterm stores the loop and keeps running it across window hide/close, app restarts, and `rustermd` restarts.

Why Rusterm owns the loop instead of the agent:

- Background agent timers stop when a session restarts and often expire after a few weeks.
- Timers inside the agent do not run while a tab is not started.
- Polling inside the agent wakes the model and consumes tokens even when nothing changed.
- Rusterm cannot show, pause, or stop timers that live only inside an agent.
- A timer inside the GUI window is unreliable because macOS throttles hidden windows (#318).

`rustermd` is the long-lived owner: it already runs the auto-nudge worker thread on a `Condvar` (`src/auto_nudge.rs`), receives OSC 7501 status updates (`ProgramStatus`), and tracks stable `tab_id` values.

### Non-goals

- Starting a `not_started` tab in **same-conversation** mode (only **new-conversation** mode launches a session directly).
- Loops targeting tabs on another machine.
- Multi-step Hive pipelines (#61).

## 2. Phase 1 dependency: shared safe delivery gate (#96 / #34)

Before implementing loops, Rusterm builds one shared delivery gate inside `rustermd` (the process that owns the PTY). It serves both the Ember bridge (#96), `rusterm msg send --when-idle` (#34), and same-conversation loops (#398).

### Today vs. missing (verified against the repository)

| Area | Today in codebase | Gap for #96 / #34 / #397 |
|---|---|---|
| OSC 7501 record aggregation (`src/terminal/status.rs`) | `Records::shown()` returns only the single most-urgent record (`Idle < Working < Done < Error < Blocked`). `Records::seen()` (`acknowledge_status`) overwrites `Done`/`Error` to `Idle` in place. | Must inspect **all** records for any `Working` or `Blocked` entry (so a `Done` sub-task never hides an active `Working` record), preserve the last raw program report before `acknowledge_status`, verify the foreground job matches the report sender, and track `Working -> Done` since the last submitted line (plus Claude Code fresh-start `Idle`). |
| User input tracking (`src/terminal/mod.rs`, `src/daemon.rs`, `src/transport.rs`) | `Terminal::Input` keeps `(seq, ends_line)` internally; `rustermd` exposes only `user_input_seq` (incremented on `write_user` and `type_at_prompt`). | Missing `last_user_input_at` timestamp (excluding mouse wheel packets, counting clicks) and daemon-side exposure of `(seq, ends_line)` so #96 can enforce its 10-minute quiet window and detect partial lines. |
| Atomic check-and-type + key hold-back (`src/daemon.rs`, `src/transport.rs`, `src/tab_input.rs`) | Window-originated input is serialized in `src/tab_input.rs`, but `rustermd` itself has no per-session input queue. `InProcessTransport::send_control_input` writes text and spawns an uncoordinated 35 ms delayed `\r` thread (`CONTROL_SUBMIT_DELAY`). | Missing daemon-side atomic check-and-type with user-key hold-back when `rustermd` types text and delayed Enter itself, ensuring zero interleaved or lost human keystrokes. |
| Draft handling (`src/deliver.rs`, `src/deliver_agent.rs`, `src/auto_nudge.rs`) | `src/deliver.rs` stashes Claude Code drafts with `Ctrl+S` for `msg.send`. `src/deliver_agent.rs` refuses to type into a non-empty `agy`/`codex` box. `src/auto_nudge.rs` checks `input_box::read` for `Content::Empty` but uses unserialized `send_control_input`. | The shared gate for Ember and loops must **never** press `Ctrl+S`, clear text, or type over a draft. Any non-empty input box, shell mode, open menu, or unreadable box keeps the gate closed and waits. |
| `--when-idle` and `tab.wait` (`src/cli.rs`, `src/lib.rs`) | `rusterm msg send --when-idle` sends `deliver_when: "when_idle"`, and `rusterm tab wait` accepts `--states` / `--timeout`, but both ignore them and return immediately. | Missing real gate-waiting delivery for `msg.send --when-idle` (wait for gate, deliver once) and real state-waiting `tab.wait`. |
| Background conversation & version safety (`docs/ember-bridge.md`, `src/daemon.rs`) | No daemon RPC reports whether the active conversation moved to the background or exposes gate protocol capability. | For #96, a backgrounded or indeterminate conversation must keep the gate closed. With an older `rustermd` or no answer, the gate stays closed and nothing is typed. |

### Shared gate vs. mode-specific rules

- **Shared engine in `rustermd`**: atomic check + paste + delayed Enter under one per-session input lock; holds user keys typed mid-delivery and flushes them in order after Enter; never stashes or clears a draft; verifies foreground job matches the report sender; checks all OSC 7501 records for `Working`/`Blocked`; refuses to type into an active `ask.user` panel; fails closed when state is unknown or `rustermd` is older.
- **Ember bridge (#96)** adds: 10-minute recent-user-key quiet window (`last_user_input_at`, excluding wheel), paused-tab check, background-conversation check, and strict byte-for-byte emission of only its two constant lines.
- **Same-conversation loop (#398)** uses the shared gate with **no** 10-minute hold (so loops resume promptly once the agent finishes or the user clears a draft): types only when the agent is `done` or `idle`, nothing is `working` or `blocked`, no `ask.user` panel is open, and the input box is empty.

### Phase 1 acceptance criteria (#96 / #34)

- Each gate condition has a deterministic test with a fixture CLI; typing occurs only when all conditions hold simultaneously.
- A human key within the last 10 minutes (Ember policy) or a paused tab keeps the gate closed.
- A backgrounded or indeterminate conversation keeps the gate closed for #96.
- For the Ember bridge, only the two fixed lines defined in `docs/ember-bridge.md` are ever typed, byte for byte.
- `rusterm msg send --when-idle` waits for the gate and delivers exactly once.
- Against an older `rustermd` or when `rustermd` does not answer, the gate is closed and nothing is typed.
- User keys typed while a gated message is being submitted are preserved and arrive in order after Enter.

## 3. Two conversation modes

Every recurring item is called a **loop**. Decided by the owner on 2026-12-26, a loop runs in one of two modes:

| Aspect | Same conversation (#398) | New conversation (#402) |
|---|---|---|
| Target tab | Existing tab (`tab_id`) and its current conversation | Same tab (`tab_id`, name, order, pin, folder, profile preserved) |
| How prompt arrives | Typed into the input box through the shared safe delivery gate | Passed as a launch argument via `wt exec` handoff (never typed into an input box) |
| `not_started` or empty tab | Does **not** start the tab; waits and reports reason | Starts the new session directly (on restart, never resumes and closes the old conversation first) |
| User draft in box | Waits until box is empty; never stashes or clears | Keeps the previous session open and waits until box is empty |
| Conversation changed in tab | Pauses the loop and records why | Launches its own fresh session on each run (never closes a user-started session) |
| Best suited for | Lightweight follow-ups that need ongoing context | Standalone checks/reviews where context must not grow over time |

### 3.1 Same conversation (#398)

1. Bound to one `tab_id` and the active conversation in that tab. It never routes to another tab, even if a numeric `session_id` is reused.
2. When due, `rustermd` checks the gate: agent is `done` or `idle`, no `working`/`blocked` record, no `ask.user` panel, no menu or shell mode, and input box is empty.
3. If blocked by busy state, asking, menu, shell mode, user draft, or `not_started`, nothing is typed. Multiple missed ticks coalesce into **one** pending prompt.
4. When the blocking condition clears, the pending prompt is delivered once and the next interval is scheduled forward.
5. If another conversation runs in the tab (conversation ID changed), the loop pauses automatically and records the reason.
6. Keys typed by the user while the loop delivers are held by `rustermd` and replayed after Enter with none lost.

### 3.2 New conversation (#402)

1. Each run starts a fresh conversation inside the **same tab** (`tab_id`, pane name, tab position, pin state, working folder, and profile remain unchanged).
2. Prompt text is delivered through the private launch handoff (`wt exec`, matching `docs/agent-launch.md`), never typed into a terminal input box. Quotes, newlines, `$`, and leading `-` arrive byte for byte.
3. `--model` and `--effort` are validated when the loop is created (using agent rules: e.g. Codex refuses `--effort`). Invalid values fail immediately with no loop saved.
4. **Session ownership & closing policy** *(proposed, to confirm)*:
   - A new-session loop owns its tab (created with the loop or dedicated to it) and closes only sessions that the loop itself started.
   - The previous session is closed right before the next run starts — not when it finishes — so the last output stays readable between runs.
   - Closed conversations are not deleted. The loop lists recent conversations and lets the user resume any of them in a separate tab.
   - Unsent text in the input box, an asking state, or an indeterminate state keeps the previous session open and defers the run.
5. **Before launching the new run**, Rusterm verifies the old process has actually exited. If it does not exit, no second agent is started and the loop reports the error.
6. **Overdue, asking, and stuck rules** (owner decisions 2026-12-26 + proposed details):
   - **Still working when next run is due**: do not interrupt. Wait until done, then close and start **one** new run (coalescing any missed ticks).
   - **Asking the user**: never close the session, regardless of duration. Show `waits for user` in both the list and the window. Wait until the user answers.
   - **Stuck run limit (`--max-run`)** *(proposed details, to confirm)*: counts **only working time** (clock pauses while asking the user). Checked **only when the next run is due**, so a long run is never killed while nothing waits for it. Default: `2h`; `--max-run <duration>` overrides; `--max-run none` disables. A run closed as stuck is marked `stuck` in history, its files remain intact, and its conversation stays resumable.
7. Works while the window is closed; opening the window later displays the tab in its current state.

## 4. Check command loops (#399)

A loop may specify `--check '<command>' [<text>]` in either conversation mode.

- Runs **without a terminal**, in the tab's working folder and profile, queued through Rush where Rush counts heavy commands.
- **Exit code `0`**: nothing is typed and no agent starts (zero tokens). The loop records timestamp and `ok`.
- **Non-zero exit code or timeout**: Rusterm wakes the agent with **one fixed line** containing the loop name and the command to read the result (`rusterm loop last <id>`). **Command output is never typed into the input box**: terminal input is treated as instructions, whereas `rusterm loop last <id>` returns data labelled untrusted.
- `rusterm loop last <id>` returns exit code, timestamp, duration, and output truncated to keep the **tail** (within a fixed byte limit), clearly marked as command data.
- **Failure deduplication**: repeated identical failures (same exit code and output) wake the agent **once**, until either an `ok` run happens in between or the exit code/output changes. Configurable per loop (`--on-repeat once|always`, proposed default `once`).
- **Concurrency and limits**:
  - A loop's command never runs twice at the same time.
  - Default timeout: `10m` (configurable); on timeout, the entire process group is terminated.
  - Global limit: at most **2** check commands run concurrently across the Mac (even if 20 are due at once).
  - When `rustermd` shuts down, running check commands are terminated and recorded as `stopped`.
- **`not_started` tab behavior** *(proposed, to confirm)*: the check command still runs on schedule. If it fails: in same-conversation mode, the single fixed wake line waits until the user opens the tab; in new-conversation mode, the loop launches a new session directly.

## 5. Scheduling, lifecycle, limits and persistence

### Scheduling and coalescing

- **Minimum interval**: `1m`. Supported duration units: `m`, `h`, `d` (e.g. `10m`, `2h`, `1d`).
- **No automatic expiry**: loops do not silently expire after weeks. The list shows age, next due time, and last result.
- **Coalescing**: missed runs from Mac sleep, closed/restarted Rusterm or `rustermd`, busy agent, asking user, draft in box, or `not_started` tab collapse into **at most one** pending run.
- **Zero idle wake-ups**: when no active loops exist, the `rustermd` loop worker sleeps indefinitely on its `Condvar` until a loop is added or resumed. With active loops, it sleeps until the earliest `next_due`.

### Tab lifecycle

- Closing a tab ends its loops; they never run against another tab or a reused numeric `session_id`.
- Reopening with `⌘⇧T` restores the tab's loops in `paused` state.

### Limits

- Minimum interval: `1m`.
- Maximum loops per tab: `20`.
- Prompt text size limit *(proposed)*: `64 KiB` for typed same-conversation prompts, `256 KiB` for `--new-session` (matching `wt new`).
- Check output retained per loop: tail only, bounded (proposed `64 KiB`).
- Exceeding any limit is refused immediately with a clear reason.

### Persistence and upgrade safety

- Saved in a user-only (`0600`) JSON file inside the instance data directory, written atomically via temp file and rename.
- A corrupt file is preserved beside the new empty state file, and the reason is shown to the user.
- If a window connects to an older `rustermd` that does not support loops, no loop data is lost and the UI states that a full restart of `rustermd` is required.
- The bundled loop skill ships with Rusterm and obeys the same integration switch (`RUSTERM_AGENT_CONTEXT=0`) as the other skills.

## 6. CLI, control plane and MCP (proposed names)

All commands follow the output and exit-code conventions of [control-plane.md](control-plane.md) (`0` done, `1` not done, `2` usage error, `3` outcome unknown).

### CLI

```text
rusterm loop add --every <1m|10m|2h|1d> [--tab <id>] [--name <label>]
                 [--new-session [--model <model>] [--effort <level>] [--max-run <dur|none>]]
                 [--check '<command>' [--check-timeout <dur>] [--on-repeat once|always]]
                 [<text>] [--json]
rusterm loop list [--ws <ws>] [--tab <id>] [--json]
rusterm loop last <id> [--json]
rusterm loop pause <id> [--json]
rusterm loop resume <id> [--json]
rusterm loop remove <id> [--json]
rusterm loop run <id> [--json]
rusterm loop pause-all [--json]
rusterm loop resume-all [--json]
```

Without `--tab`, `add` targets the calling tab (`RUSTERM_TAB_ID` / `RUSTERM_SESSION_ID`).

### Control plane RPC & daemon messages (proposed)

| Layer | Methods / messages |
|---|---|
| Control socket RPC | `loop.add`, `loop.list`, `loop.last`, `loop.pause`, `loop.resume`, `loop.remove`, `loop.run`, `loop.pause_all`, `loop.resume_all` |
| `rustermd` requests | `LoopSync` / `LoopAdd` / `LoopList` / `LoopLast` / `LoopUpdate` / `LoopRemove` / `LoopRunNow` / `LoopPauseAll` |
| `rustermd` push events | `DaemonPush::LoopStateChanged`, `DaemonPush::LoopFired { session_id, loop_id, label, kind }` |
| MCP tools | `rusterm_loop_add`, `rusterm_loop_list`, `rusterm_loop_last`, `rusterm_loop_pause`, `rusterm_loop_resume`, `rusterm_loop_remove`, `rusterm_loop_run` |

## 7. Window and UI design (#400)

A loop acts without a person present, so its presence, state, and stop controls must always be visible. Owner decision (2026-12-26): a tab's loops live in the **Tab Inspector**.

An offline interactive Traditional Chinese prototype is in `work/index.html` with preview captures (`work/preview-main.png`, `work/preview-all-loops.png`, `work/preview-new-loop.png`, `work/preview-blocked.png`). It mirrors Rusterm's dark palette (`src/look.rs`), dense small-text typography, and keyboard-first controls.

Key views and behaviors:

- **Tab strip and tab list**: show loop badges for `active`, `paused`, `waits for user`, and `last check failed` / `last run stuck`.
- **Tab Inspector (`320 px`)**: lists the selected tab's loops with mode (same conversation or new conversation with model/effort), live state (`planned`, `running`, `waiting for previous run`, `waiting for user`, `waiting for draft`, `waiting for tab start`, `paused`, `failed`, `stuck`), interval, next due time, last run time and result, coalesced missed count, recent resumable conversations (new-session mode), and last check output preview (check mode, marked as data).
- **All Loops overview**: single place showing all loops across all workspaces and tabs, with status filters, jump-to-tab, and a one-action **Pause All / Resume All** control.
- **Per-loop actions**: Pause/Resume, Run Now (through the same gate), Edit, and Delete with undo. All reachable via keyboard.
- **Inline terminal notice**: when a loop delivers a message, an inline strip above the terminal clearly distinguishes it from human input (following the auto-nudge strip pattern).
- **Hidden window**: performs no timer or polling work for loops; everything runs in `rustermd`.

## 8. Open decisions awaiting owner confirmation

| # | Topic | Proposal |
|---|---|---|
| 1 | New-session tab ownership (#402) | Loop owns a dedicated tab created with it and closes only sessions it started itself. |
| 2 | Stuck timer semantics (#402) | Default `--max-run 2h` of working time only (pauses while asking); evaluated only when the next run is due; `--max-run none` disables. |
| 3 | Previous session lifetime (#402) | Close right before the next run (keep last result visible between runs); list recent closed sessions for resuming in a new tab. |
| 4 | Check on `not_started` tab (#399) | Still run the check command; non-zero holds one wake line in same-conversation mode, or starts a new session directly in new-conversation mode. |
| 5 | CLI / MCP names and limits (#398 / #399) | Confirm `loop add/list/last/pause/resume/remove/run/pause-all`, `--on-repeat once|always`, `64 KiB` typed text / `256 KiB` launch text / `64 KiB` output tail. |
| 6 | Check command deduplication (#399) | Default wake once per identical `(exit_code, output)` failure until `ok` or change. |
| 7 | Inspector fields and All Loops entry (#400) | Confirm the proposed states, mode/model/effort labels, and top-bar All Loops overview in `work/index.html` before porting to Claude Design. |

## 9. Test strategy (for TDD phase after confirmation)

- **Injectable clock**: all interval scheduling, sleep/missed-tick coalescing, `--max-run` working-time accrual, and check timeouts run against a fake clock — no real waiting.
- **Fixture CLIs**: stand-in agents emitting OSC 7501 reports, drawing input boxes/drafts/menus, entering `blocked`, exiting cleanly, or refusing to exit.
- **Isolated environment**: every test uses `tests/support/home.rs`, temporary `0700` data directories, and private Unix sockets; zero interaction with live tabs or real user files.
- **Security assertions**: verify check output containing instructions, ANSI escapes, control chars, and newlines is never typed into the terminal; verify `--new-session` prompt bytes arrive intact with quotes, newlines, `$`, and leading `-`; verify `0600` file permissions and corrupt-file preservation.
- **UI verification**: headless `weave_desktop::testing::Harness` and `surface_wgpu::Renderer::capture_extended` covering tab badges, Tab Inspector, All Loops, Pause All, Run Now, Undo Delete, keyboard navigation, and zero activity while hidden.

## 10. Implementation order

1. **Phase 1**: Shared delivery gate (#96 and `--when-idle` of #34) in `rustermd` — once, shared by Ember and loops.
2. **Phase 2**: Confirm this spec and the visible screens (port approved `work/index.html` flows to Claude Design).
3. **Phase 3**: Same-conversation text loops (#398): persistence, scheduler, CLI, MCP, bundled skill.
4. **Phase 4**: New-conversation loops (#402): `wt exec` launch handoff, session ownership, `--max-run`.
5. **Phase 5**: Check command loops (#399): Rush queue execution, fixed wake line, `last` output, dedup, global cap of 2.
6. **Phase 6**: Window UI (#400): tab badges, Tab Inspector section, All Loops overview, undo delete, inline notice.

Steps 1 and 3–5 change `rustermd` and should ship together in one release so users perform one full restart.
