# Task tabs and delivery checks (addition to #503)

> **Status: Proposed, not approved, not built.**
>
> Target release: **outside 0.10.0 ([#538](https://github.com/chrischeng-c4/rusterm/issues/538))** unless the owner decides otherwise.
>
> Parent epic: [#241](https://github.com/chrischeng-c4/rusterm/issues/241). Related: [#503](https://github.com/chrischeng-c4/rusterm/issues/503) (PR [#505](https://github.com/chrischeng-c4/rusterm/pull/505)), [#502](https://github.com/chrischeng-c4/rusterm/issues/502) (PR [#506](https://github.com/chrischeng-c4/rusterm/pull/506)), [#510](https://github.com/chrischeng-c4/rusterm/issues/510), [#499](https://github.com/chrischeng-c4/rusterm/issues/499), [#515](https://github.com/chrischeng-c4/rusterm/issues/515), [#517](https://github.com/chrischeng-c4/rusterm/issues/517), [#518](https://github.com/chrischeng-c4/rusterm/issues/518), [#519](https://github.com/chrischeng-c4/rusterm/issues/519).

## Goal

Rusterm detects the live state of an agent inside a tab. When a tab is a task tab, it must deliver a fixed set of evidence before it counts as finished or ready to close. A turn ending is never a delivery ([#503](https://github.com/chrischeng-c4/rusterm/issues/503)).

This document specifies only the gaps needed to add **task tabs** on top of the task-receipts model in #503. It does not repeat the existing specs; see:

- [profile-roles.md](profile-roles.md) — role defaults (`console`, `worker`, `reviewer`) and `--role` launch (#519).
- [message-queue.md](message-queue.md) — per-tab FIFO message queue, draft safety, restart file, and Codex persistent-mode limits (#510).
- [question-forwarding.md](question-forwarding.md) — workspace console designation (`console_tab_id`) and waiting question ownership (#499).
- [agent-launch.md](agent-launch.md) — unified launch flags for `claude`, `agy`, and `codex`.

## Evidence basis (read vs. measured vs. assumed)

| Fact | Basis | Source |
| --- | --- | --- |
| Live agent states (`Idle`, `Working`, `Done`, `Error`, `Blocked` with `kind`: `permission`, `question`, `auth`, plus `subtasks`) map to `Status::{Running, Waiting, Failed, Done, Idle}` on `main`. | **Read** | `src/terminal/status.rs`, `src/lib.rs` (`shown_state`) |
| Roles (`console`, `worker`, `reviewer`) and `--role` are on `main`, resolved only at launch. `SavedTab` has no `role` field, so tabs do **not** remember their role across restarts today. | **Read** | `src/roles.rs`, `src/new_work.rs`, `src/store.rs` (`SavedTab`) |
| Message queue on `main` persists waiting messages in `msg-queue-restart.json` (lock: `msg-queue-restart.lock`). | **Read** | `src/msg_queue.rs`, [message-queue.md](message-queue.md) |
| `main` depends on `rusqlite` `0.40.2`, not `rsqlite`. | **Read** | `Cargo.toml` |
| `origin/feat/profile-mailbox-502` (PR #506) adds `rsqlite` (`rsqlite-db`, pinned commit) and `src/local_store/` (including `CommitObserver` / `run_tx_reconcile_with_observer`). Its doc keeps mailbox and task receipts in **separate** DB, lock, marker, and bell files. | **Read** | `git show origin/feat/profile-mailbox-502:...` |
| `origin/feat/task-live-503` has **no** `rsqlite` dependency in `Cargo.toml` and **no** `src/local_store/` directory, and `src/task_receipts/mod.rs` does not export `persistent`. However, `src/task_receipts/persistent.rs` already exists on that branch (including a `wip` commit) and imports `crate::local_store::...` (`EngineKind::Rsqlite`, `CommitObserver`, `StoreHandle`). Its `src/task_receipts/git_verify.rs` already defines `PrProvider::{GitHub, GitLab}` and `CliPrVerifier` (`gh` / `glab`). | **Read** | `git show origin/feat/task-live-503:...` |
| In real hidden-terminal runs (one or two runs each), Claude Code, Codex, and `agy` emitted `working` within ~0.1 s and `done` once at turn end; persistent-mode Codex was **not** reliably distinguishable from active `working`. | **Read** (recorded on #510) | [#510](https://github.com/chrischeng-c4/rusterm/issues/510), [message-queue.md](message-queue.md) |
| No live measurement was performed for this document. | **Not measured** | Docs-only task |
| A 30 s quiet debounce and a cap of 1 automatic reminder per assignment are reasonable starting defaults. | **Assumed** | To be tuned after design approval |
| Every worker task (code or document) requires at least an open GitHub PR or GitLab MR containing the delivered commit; investigations without a change belong to a planner or reviewer, not a task tab. | **Owner rule** | Console instruction, 2026-12-31 |

## 1. Marking a tab as a task tab

**Proposal:**

- Launching a tab with `--role worker` (or MCP `role: "worker"`) marks the tab with persisted role `worker`.
- Tabs opened with `--role console`, designated as the workspace console (`console_tab_id`, [question-forwarding.md](question-forwarding.md)), plain shells, `--role reviewer`, and temporary `rusterm tty` tabs are **not** task tabs.
- **Persistence across restart:** add an optional `role` field (`console` / `worker` / `reviewer`) to `SavedTab` in `src/store.rs` (`workspaces.json` v2). Absent fields load as unset (`None`), so existing saved files continue to load. Older Rusterm versions ignore unknown fields on load and drop them on the next save (same downgrade caveat as [profile-roles.md](profile-roles.md)).
- **Role vs. active task:** a persisted `worker` role means the tab is *eligible* to hold tasks. A tab is only checked for "not delivered" when it has an **active, unaccepted task** in the #503 store (`Assigned` or `Returned`).
- **Task-tab scope:** task tabs are for tasks that produce a repository change delivered via a GitHub pull request (PR) or GitLab merge request (MR) — code or document. Investigations without a change belong to a planner or reviewer, not to a task tab.
- **Worker tab opened without a task:** stays in a neutral state (no "not delivered" mark, no reminder). It can receive a task assignment later via #503.
- **Tab opened by hand (no `--role`):** a tab opened without `--role`, or a plain shell where the user types `claude`, `codex`, or `agy` manually, is **not** marked as a task tab. It stays unmarked unless a user or console later assigns a task to it explicitly (or opts it in — out of scope for v1).
- **Identity safety:** reusing a numeric session id, renaming a tab, reopening a tab, or changing the conversation cannot inherit an old role-task acceptance. Task identity stays bound to `TabBinding` as defined in #503.

## 2. "Not delivered" state and reminders

### 2.1 When the check runs

When a tab has an active task in state `Assigned` or `Returned` (and no `Submitted`, `Blocked`, or `Accepted` record for that assignment), evaluate whether it counts as **"not delivered"**:

| Observed tab state | Runs "not delivered" check? | Reason |
| --- | --- | --- |
| `Status::Done` (OSC 7501 `State::Done`), `subtasks == 0`, no active prompt | **Yes** | The agent finished its turn without delivering a PR/MR containing the commit (or submitting a blocked report). Local commits alone count as "not delivered". |
| `Status::Idle` after previously observing `Status::Running` for this assignment, `subtasks == 0` | **Yes** | The agent returned to idle without delivering a PR/MR containing the commit (or submitting a blocked report). |
| `Status::Failed` (OSC 7501 `State::Error`) | **Yes** (flagged as stopped with error) | The agent stopped without delivering. Keep visually distinct from a clean stop if the design chooses. |
| `Status::Waiting` (`State::Blocked`: `permission`, `question`, `auth`) | **No** | Waiting on the user; never interrupt or mark undelivered. |
| Open `ask.user` question (local or forwarded to console, [question-forwarding.md](question-forwarding.md)) | **No** | Waiting on the user's answer. |
| `Status::Running` with `subtasks > 0` or running background work (e.g. `agy` background task) | **No** | Work is still running. |
| Codex `effort: persistent` reporting `Status::Running` | **No** | Persistent-mode `Sleeping` / waiting inside a turn is not reliably distinguishable from active work ([message-queue.md](message-queue.md)). |
| Window or daemon restart (before fresh live state is reported) | **No** | Restored `last_status` is not live evidence. Re-check only after the live tab reports state again. |
| Worker tab with no active task, or task is `Submitted` / `Blocked` / `Accepted` | **No** | Nothing is owed for that turn. |

Note: the check is **not** a substitute for #503's close-eligibility gate. Passing delivery submission still requires console review and full Phase A/B checks before a user can close a tab.

### 2.2 Reminders (safety and rate limit)

- **Single delivery path:** if reminders are enabled, every reminder **must** go through the existing per-tab message queue (`src/msg_queue.rs`, [message-queue.md](message-queue.md)). No second PTY-injection path is allowed.
- **Draft and question safety:** a reminder must never be typed into a user draft, half-line, menu, shell mode, waiting question, or permission prompt, and must not scroll a scrolled-up terminal (reuses `msg_queue` box-check and `Hold` behavior). Message bodies and drafts are never copied into task records or logs.
- **Rate limit (assumed default, subject to owner decision):** wait a quiet debounce window (proposed: 30 s) after the eligible stop state begins so an immediate `report` call or follow-up turn is not raced. Send **at most 1 automatic reminder per assignment** while the task remains in `Assigned` or `Returned` with no new report. A fresh reminder budget opens only on a new assignment or an explicit console `Return`.
- **Fallback when disabled:** show only the calm "not delivered" indicator on the tab / task view (no automatic message sent).

## 3. Fixed evidence by task kind (delta against #503)

Reuse #503's shared schema (`TaskRecord`, `DeliveryRecord`, `CheckRecord`, `EvidenceRef`, `DecisionRecord`, `ReportKind::{Delivery, Blocked}`) and `PrProvider::{GitHub, GitLab}` / `CliPrVerifier` (`gh` and `glab`).

**Owner rule (two distinct steps):**

1. **Delivery (leaves "not delivered"):** every worker task — code **or** document — must reference a **GitHub PR or GitLab MR** that contains the delivered commit. An **open PR/MR (including a draft)** counts as a delivery. Local commits alone, pushed branches without a PR/MR, or on-disk files alone do **not** count as delivered and keep the tab in "not delivered".
2. **Closing the tab (#503 close list):** unchanged from #503 — closing a worker tab still requires the **merged PR/MR** containing the submitted revision (including squash merges), a clean worktree, console acceptance, and all live safety checks.

An investigation without a repository change is work for a planner or reviewer, **not** for a task tab, so no investigation work kind is added to #503. A blocked report stays separate (`ReportKind::Blocked`) and is never a delivery.

Only the gaps below are missing in `origin/feat/task-live-503`'s `src/task_receipts/`:

| Task kind | Maps to #503 today | What is missing in #503 |
| --- | --- | --- |
| **Code change** | `WorkKind::CodeChange` + `CheckedRevision::Code { repo_root, branch, commit_sha }` + `PrProvider::{GitHub, GitLab}` (`gh` / `glab`). Close-eligibility requires clean worktree + merged PR/MR containing the commit (including squash merge). | 1. Separate **delivery** check allowing an open/draft PR/MR that contains the delivered commit, while keeping **close** eligibility strict (merged PR/MR only).<br>2. Wiring (`local_store`, `persistent.rs`, CLI/MCP, live `PrVerifier`). |
| **Document** | Same `WorkKind::CodeChange` + `CheckedRevision::Code` + GitHub PR or GitLab MR path. (Currently `WorkKind::NonCode` + single-file `CheckedRevision::Artifact` exists in #503, but an artifact without a PR/MR does **not** satisfy the worker delivery rule.) | 1. Require PR/MR containment (open/draft for delivery, merged for close) for document tasks instead of standalone `Artifact` delivery.<br>2. Optional label/sub-kind to distinguish docs from code if UI or checks differ.<br>3. Convention to record `./scripts/ci-docs.sh` pass status inside `checks`. |
| **Investigation without a change** | **Out of scope for task tabs.** | Not a worker task-tab delivery; assign to a planner or reviewer instead. No `WorkKind::Investigation` is proposed. |

Blocked reports stay separate (`ReportKind::Blocked`) and cannot be accepted as deliveries.

## 4. Order of work and source conflicts

Planned order (all **outside 0.10.0 / #538** unless the owner moves it):

1. **Extract `local_store` from PR #506** as a small PR: `src/local_store/` (including `CommitObserver` / `run_tx_reconcile_with_observer`, which `persistent.rs` already requires) plus the pinned `rsqlite-db` dependency in `Cargo.toml`. Leave `src/mailbox/` and `src/lib.rs` wiring out of this PR.
2. **Connect #503 to `local_store`**: wire `src/task_receipts/persistent.rs` into `src/task_receipts/mod.rs` and `src/lib.rs`, exposing assign, deliver, accept, and return. Add the two-step PR/MR rule (open/draft PR or MR containing the commit for delivery; merged PR or MR for close) for both code and document tasks. Keep task records in their own DB/lock/marker/bell files (`task-receipts.*`).
3. **Task tab mark and "not delivered"**: persist `role` on `SavedTab`, detect stop-without-delivery, show the mark, and optionally enqueue a reminder via `src/msg_queue.rs`. **Because the mark is visible, the owner must approve a new Folio design before tests and code.** (The existing approved `design-rusterm-task-receipts-503` v1 covers the close-list dialog, not the task tab mark or "not delivered" state.)
4. **Mailbox and queue storage**: land the mailbox (#502) and replace `msg-queue-restart.json` so no queued message is kept in two places.

### Contradictions and gaps found in the sources

1. **`local_store` on `origin/feat/task-live-503`:** `origin/feat/task-live-503` has no `rsqlite` dependency and no `src/local_store/` directory, yet its `src/task_receipts/persistent.rs` already imports `crate::local_store::...`. Step 1 directly unblocks it.
2. **One store vs. separate DBs in Step 4:** [message-queue.md](message-queue.md) (Decision 3) says lasting shared storage comes with `#502` ("one store for both"), and PR #506 review asks whether the mailbox store replaces `msg-queue-restart.json`. However, `docs/profile-mailbox.md` on `origin/feat/profile-mailbox-502` and `src/task_receipts/persistent.rs` share the `local_store` **code** across **separate** DB files, locks, markers, and bells — and `feat/profile-mailbox-502` does not migrate `msg-queue-restart.json` yet. Step 4 needs an explicit decision on whether queued messages move into the mailbox DB or a dedicated queue DB so no message lives in two places.
3. **Queue-first rule and PR #506 conflict:** [#510](https://github.com/chrischeng-c4/rusterm/issues/510) and [#538](https://github.com/chrischeng-c4/rusterm/issues/538) note that #502 and #503 must be fitted to `src/msg_queue.rs`, and PR #506 currently conflicts with `main` in `src/lib.rs`.
4. **Role persistence:** [profile-roles.md](profile-roles.md) treats `--role` as launch-time only, and `SavedTab` has no `role` field. Step 3 must add persistence before a restarted tab can keep its task-tab status.

## 5. Decisions for the owner

| # | Question | Recommendation |
| --- | --- | --- |
| 1 | **Who accepts evidence?** Console only (as #503 implements) or also a `reviewer` role tab? | **Console only** in v1. Matches #503 and #499, and keeps `reviewer` read-only (#515). A reviewer can report findings back to the console via `msg send`. |
| 2 | **Send a reminder automatically?** Auto-enqueue a reminder via `msg_queue`, or show "not delivered" only? | **Indicator only by default** (off by default). If enabled per profile, cap at 1 automatic reminder per assignment after a 30 s quiet window, routed through `msg_queue`. |
| 3 | **Is every worker tab a task tab?** | **Yes, `--role worker` marks it as a worker tab**, but "not delivered" triggers **only** when a task is assigned (`Assigned` or `Returned`). Unassigned worker tabs stay neutral. |
| 4 | **Single DB vs. separate DBs for mailbox and message queue?** | **Keep `task-receipts.*` separate** (matches #503/#502 isolation), and decide before Step 4 whether `msg-queue-restart.json` moves into the mailbox DB (one store for all messages) or its own `local_store` DB. |
