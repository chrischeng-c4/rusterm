# Profile Mailbox Specification

> **Status**: Implementation and targeted verification live on `feat/profile-mailbox-502` for Rusterm **#502** / **#506** (shared `rusterm::local_store`, `rusterm::mailbox`, CLI/MCP 7 operations, `LiveMailHub`, per-window deactivation flushing, and `control` timeout/outcome handling). Verification is recorded **per commit** in [Section 8](#8-current-verification-status-and-unverified-scope); every candidate commit still requires its own full-suite run and independent review before merge or release.

## 1. Overview and Scope

The Profile Mailbox gives known tabs on the same Mac, within the same Rusterm channel and profile, persistent asynchronous messaging that survives window and daemon restarts.

- **Same Mac, channel, and profile**: Messages are strictly scoped to one Rusterm channel (`Rusterm` or `Rusterm Preview`) and one profile (`RUSTERM_PROFILE_ID`).
- **Non-disruptive delivery**: Sending or receiving mail never starts a program, moves focus, writes to a terminal PTY, or touches an active input draft.
- **Separate storage**: Mail uses a dedicated database file in a private channel directory (`0700` directory, `0600` files) using rollback journal mode (`journal_mode = DELETE`) with `PRAGMA secure_delete = ON` verified on every new connection. Existing workspace state and Hive storage (`runs.sqlite3`) remain separate.
- **Engine pin**: Uses `rsqlite-db` from `https://github.com/chrischeng-c4/rsqlite.git` pinned at commit `d266e5d2ed01e58ba6716eea9faa4b7633273185`.

### Out of Scope

- Cross-profile or cross-channel messaging, external programs, and sub-addresses.
- Broadcast messaging (`@all`).
- Graphical inbox or conversation views and automatic idle reminders.
- Task workflow semantics: reading, reopening, or replying to a letter never implies task assignment, takeover, acceptance, completion, or user permission.

## 2. Shared Storage Foundation (`rusterm::local_store`)

The lower-level persistence primitives are isolated in `src/local_store/` so other local stores (such as **#503**) can reuse only the storage code with completely separate directories, lock files, format markers, bell files, and schemas. Receiving mail never constitutes taking over or accepting work in #503 or any other workflow.

- **Private filesystem guards**: Enforces `0700` directories and `0600` regular files (including SQLite side files `-journal`, `-wal`, `-shm`), refuses symlinks and foreign owners, distinguishes `NotFound` from other metadata errors, propagates directory sync errors, and sets macOS backup exclusion.
- **Pre-open compatibility marker**: Validated under lock before opening SQLite (`channel`, `engine`, `db_id`, `schema_version`, `min_writer_version`, `stage`). Refuses initialization over existing markers, databases, or side files, and refuses missing databases when `stage == ready`.
- **Locking and per-request cancellation**: Because cancellation and deadlines must not block indefinitely inside a kernel `flock(LOCK_EX)` syscall, waiters use bounded, interruptible non-blocking locking:
  - **Within the same process and path**: Waiters are admitted strictly in **arrival order (FIFO)**; cancelling or expiring removes the waiter from the queue without blocking the next waiter or allowing new arrivals to barge ahead.
  - **Across processes**: Mutual exclusion, turn-taking under contention, and bounded interruptible waiting are verified — the specification does **not** claim that the OS kernel guarantees strict FIFO ordering across processes.
  - Lock acceptance requires checking cancellation and deadline **both while waiting and immediately upon acquiring the lock**; if cancelled or expired when the lock is obtained, the lock must be released immediately without executing the operation. No long-lived background waiters may be left behind after cancellation, timeout, or return (waiter cleanup/reclamation is part of acceptance).
- **Integrity-check copy isolation**: `integrity_check_copy` uses only a dedicated private temporary copy created exclusively for that check; cleanup removes only the copy created by that call and must not delete a file replaced mid-check.
- **Transaction recovery**: Bounded deadline- and cancel-aware retries for pre-commit `Busy` across open, table verification, metadata verification, `BEGIN`, operation, and `COMMIT`. Earlier transient `Busy` errors never mask the final outcome. After an uncertain commit, the store reopens and reconciles keyed requests under the same lock; any failure during reopen/reconciliation preserves `OutcomeUnknown`.
- **Post-commit error semantics**: Errors occurring after a confirmed commit (such as post-commit permission checks, bell updates, or output failures) must preserve **"committed + reason"** so callers know the mutation is durable and why the follow-up step failed. Only when the commit state cannot be verified or reconciled may the result be reported as `unknown` (`OutcomeUnknown`).
- **Atomic change signal (`bell`)**: Monotonic opaque counter written atomically (never truncated in place) after committed mutations; contains no letter content. Bell write failures are reported without reversing durable commits.

## 3. Identity, Addressing, and Schema

- **Stable identities**: Every letter binds to normalized lowercase `tab_id` (UUID v4) and `profile_id`. Renaming a tab, moving workspaces, restarting, reusing a tab name, or reusing a numeric `session_id` never redirects existing mail or replies.
- **Monotonic route revisions**: Route registration, rename, close, reopen, and profile deactivation advance route revisions monotonically and reject stale/regressive revisions. A `tab_id` is permanently bound to its first `profile_id`.
- **Destination resolution**: Accepts an exact `tab_id` or an unambiguous `name` (or `workspace:name`) in the caller's profile. Ambiguous names return `AmbiguousTarget` with matching candidates and store nothing.
- **Caller authority and server-side peer verification**: Commands carry no caller identity fields. Existing client-supplied `_caller` metadata derived from environment variables and same-UID Unix socket checks alone are **not sufficient** to prove which tab initiated a request. For mailbox operations on macOS, the server must derive `(channel, profile_id, tab_id)` independently from OS peer credentials and PTY ownership:
  - Inspect the connected socket peer using `LOCAL_PEERPID`, `getsid`, and process start time (`proc_pidinfo`), without reading the peer's `argv`, environment, or terminal output.
  - Match the peer's OS session leader PID and start time against the leader PID and start time recorded when the PTY owner spawned that tab.
  - Accept the caller **only** when **exactly one live tab** matches; re-verify that match **both at enqueue and at execution** inside the locked transaction.
  - Conservatively refuse (`Forbidden`) whenever peer evidence is unavailable or ambiguous, across PTY reattach when the original spawn identity cannot be proven, or when a client runs in an independent OS session.
  - Never substitute the currently focused tab. Closed tabs, temporary TTY tabs, unknown callers, wrong channels, wrong profiles, and self-claimed caller flags/fields are refused.
  - End-to-end peer verification across all three supported agent runtimes (`claude`, `codex`, `agy`) is **not** yet claimed as verified and must be validated separately.
  - Because tabs and local processes still run under the same macOS user account, peer verification is an **application usage and identity contract** rather than an OS-level security isolation boundary.
  - Future verification tests for real CLI/MCP entry points must run synthetic child processes inside independent PTY sessions rather than spoofing positive cases via controller environment variables.
- **Server-owned route revisions and profile deactivation**: Only the server side may advance route revisions. Route registration, rename, close, reopen, and profile deactivation advance `rev` monotonically; any stale or regressive revision update must be rejected without mutating state. A deactivated profile refuses all mailbox operations and cannot be resurrected. A `tab_id` remains permanently bound to its first `profile_id`.

### Tables

| Table | Purpose |
|---|---|
| `mail_meta` | Single-row identity and version check matched against the pre-open `format` marker. |
| `mail_profiles` | Registered profiles with `active` flag and monotonic revision. |
| `mail_routes` | Authoritative tab registry (`tab_id`, `profile_id`, `workspace`, `name`, `numeric_session_id`, `state`, `rev`). |
| `mail_messages` | Letter sequence, identifiers (`message_id`, `thread_id`, `reply_to_id`), participants, snapshots, `wants_answer`, lifecycle `state`, and retention timestamps. |
| `mail_bodies` | UTF-8 body stored separately (`message_id` PK); deleted on withdraw, expiry, or retention purge. |
| `mail_send_keys` | Idempotency ledger keyed by `(from_tab_id, op_kind, idempotency_key)` with domain-separated SHA-256 fingerprint (cleared to `NULL` once body is purged). |
| `mail_read_batches` | Read batch replay ledger keyed by `(reader_tab_id, read_key)` with scope digest, requested limit, and ordered `message_id` list (including empty batches). |

## 4. Lifecycle, Operations, and Idempotency

### States

- **`waiting`**: Stored unread letter within its unread lifetime.
- **`read`**: Claimed by the recipient in a committed transaction (claimed as new at most once).
- **`withdrawn`**: Withdrawn by the original sender while `waiting`; body removed.
- **`expired`**: Unread lifetime elapsed before claim; body removed.
- **Distinct reply state**: `answered` and `reply_count` are derived from non-withdrawn reply rows referencing `reply_to_id`. Claiming, replying, and withdrawing remain distinct.

### CLI and MCP Operations

| CLI Subcommand | MCP Tool | Body Input | Body Output |
|---|---|---|---|
| `mail send <to> [--wants-answer] [--key <k>] [--json]` | `rusterm_mail_send` | CLI: stdin only; MCP: JSON `body` | Never |
| `mail list [--sent] [--limit <1..1000>] [--json]` | `rusterm_mail_list` | None | Never |
| `mail read [--limit <1..100>] [--key <k>] [--json]` | `rusterm_mail_read` | None | Claimed/replayed batch |
| `mail show <message-id> [--json]` | `rusterm_mail_show` | None | Eligible reopened letter |
| `mail status <message-id> [--json]` | `rusterm_mail_status` | None | Never |
| `mail reply <message-id> [--wants-answer] [--key <k>] [--json]` | `rusterm_mail_reply` | CLI: stdin only; MCP: JSON `body` | Never |
| `mail withdraw <message-id> [--json]` | `rusterm_mail_withdraw` | None | Never |

> **Current Code Defaults vs. Approved Specification**: The retention durations in [Section 5](#5-approved-retention-policy) (`14d` unread, `>=7d` read/active-reply, `30d` metadata) are the **approved specification**. By contrast, the numeric quotas and `list`/`read` limits below are **current implementation defaults** (not separately ratified as final product constants):
>
> - **Store quotas (`MailboxLimits::default()` in `src/mailbox/types.rs`)**:
>   - `max_body_bytes`: `65536` (`64 * 1024` UTF-8 bytes)
>   - `max_unread_per_tab`: `100` unread letters per recipient tab
>   - `max_sends_per_minute`: `30` sends per sender tab per minute
>   - `max_messages_per_thread`: `100` messages per thread
>   - `max_read_batches_per_tab`: `1000` keyed read batches per reader tab
> - **`list` / `read` limit ranges and omitted defaults (`src/mailbox/command.rs`, `src/mailbox/store.rs`)**:
>   - `list`: accepted range `1..=1000` (enforced by CLI/MCP parsers; `MailboxStore::list_with_wait_and_bell` clamps via `.min(1000)`), omitted default `50`.
>   - `read`: accepted range `1..=100` (enforced by CLI/MCP parsers and `MailboxStore::read_with_wait`), omitted default `50`.

- **Idempotency**:
  - `send` / `reply` with `--key` verify full caller identity, `profile_id`, target/`reply_to_id`, `wants_answer`, and payload fingerprint (when present). Matching retries return the original `message_id` without duplicating mail or extending retention; mismatches return `Conflict`/`Forbidden`.
  - `read` with `--key` requires an open caller in an active profile, verifies participant ownership, preserves exact batch order, reports explicit `body_status` (`available`, `purged`, or `metadata_removed`), propagates read/corrupt errors rather than skipping entries, and rejects scope/limit mismatches. Replay batches keep only the minimal retry metadata until the **last member message's metadata expires** under the approved retention rules (where each read body's retention anchor is the later of its first successful read or the thread's last active reply, followed by 30 days of metadata retention). While the batch remains alive, any member whose metadata has already been deleted is returned in its original position as `metadata_removed` without resurrecting body text. Empty batches contain only processing status and follow the 30-day metadata retention period. No separate fixed 37-day TTL is claimed as owner-approved; once a batch expires past its members' metadata window (or the 30-day period for empty batches), the batch record is deleted and same-key deduplication is no longer guaranteed.
- **Replies to closed tabs**: Still stored when replying to a previously read letter, returning `recipient_closed: true`.

## 5. Approved Retention Policy

Approved retention rules enforced inside every transaction before returning data:

- **Unread letters (`waiting`)**: Retained for **14 days** from creation. After 14 days, the letter transitions to `expired` and its body is deleted from `mail_bodies`.
- **Read letters (`read`)**: Body retained for **at least 7 days** after the later of:
  - the **first successful read** timestamp (`read_at_ms`), or
  - the **last active (non-withdrawn) reply** timestamp in the same thread.
- **No extension on reopen or retry**: Reopening (`show` / `reopen`) and deduplicated retries (`send --key`, `reply --key`, `read --key`) never update creation or first-read timestamps and never extend retention. Withdrawn replies do not extend retention of parent letters.
- **Processing status / metadata**: Retained for **30 days** after body deletion, expiry, or withdrawal, after which message metadata and associated send keys are deleted.
- **Deletion acceptance target and scope**: Eliminating residual body bytes on delete is an acceptance target verified against the **main database file** across short bodies, long overflow bodies, post-reopen deletions, and rolled-back transactions using `PRAGMA secure_delete = ON` (verified as `1` on every new connection) and rollback journal mode. This does **not** guarantee erasure of external logs, backups, OS snapshots, or already-delivered agent transcripts.

## 6. Body Isolation, Input Validation, and Exit Codes

- **Strict body isolation**: Letter body UTF-8 appears only in the intentional output of `read` and `show`. Bodies are excluded from `send`, `reply`, `status`, `withdraw`, `list`, `bell`, `format`, idempotency ledgers, error messages, and `MailAuditRecord` logs.
- **Redacted `Debug`**: `MailCommand`, `MailOutput`, `LetterView`, `ReadBatchResult`, `MailboxResponse`, and `MailMcpCallResult` redact body text (`<redacted N bytes>`) in `Debug` output.
- **Escaping**: `--json` and MCP outputs JSON-escape control characters. Human-readable `read` and `show` escape control characters while preserving `\n` and `\t` in message bodies.
- **Strict CLI/MCP parsing**: CLI `send`/`reply` accept UTF-8 body exclusively from non-TTY stdin (rejecting body flags, extra positional arguments, empty input, invalid UTF-8, and oversized input without echoing body bytes). Space-separated flags reject missing values when followed by another flag. MCP tool schemas set `additionalProperties: false` and reject self-claimed caller fields (`_caller`, `caller`, `from`, `from_tab_id`, `profile_id`, `channel`).
- **Output failure, post-commit errors, and bell warnings**:
  - When `stdout` serialization, write, or flush fails after a committed mutation, preserve **"committed + reason"** (outcome **`done`**, `audit.ok = false`, explicit `error_code = "output_error"`, `stderr` explicitly noting the operation committed without echoing body text) and return a **non-zero exit code (`1`)**. Never re-execute automatically.
  - When a post-commit check fails (such as `PostCommitPermissionCheck`), CLI `--json` and MCP must emit structured JSON containing `"outcome": "done"`, `"code": "post_commit_error"`, and the publicable failure reason without body text; CLI exits `1`.
  - When `bell` notification persistence fails after a committed mutation (including read calls that claim zero letters while triggering expiry cleanup), the commit remains durable and the failure is surfaced as an explicit `bell_warning` across human CLI (`stderr`), `--json` CLI, and MCP without misreporting the operation as uncommitted.
  - Only when the commit state cannot be verified or reconciled may the result be reported as **`unknown`** (`OutcomeUnknown`, exit code `3`). Reconcile with the original idempotency key — never blindly re-send.
- **Exit codes** (aligned with Rusterm command outcomes):
  - `0` — `done` (command and output succeeded)
  - `1` — `not_done` (or non-zero output failure when paired with a known-committed `done` outcome)
  - `3` — `unknown` (`OutcomeUnknown`, including reconciliation failure after an uncertain commit)

## 7. Verification Rules

Target verification criteria evaluated with isolated temporary stores and synthetic data (never real user data or Hive); see [Section 8](#8-current-verification-status-and-unverified-scope) for current evidence versus unverified scope:

1. New connection verifies `PRAGMA journal_mode = DELETE` and `PRAGMA secure_delete = ON` readback `1`.
2. Pre-open `format` marker checks, missing DB refusal, corrupt DB preservation, schema/table verification, and refusal to initialize over existing store files.
3. Full `send`, `status`, `list`, `read` (fresh + keyed replay), `show`, `reply`, and `withdraw` round-trip with distinct read/reply/withdraw states and closed-tab reply behavior.
4. Stable `tab_id` across rename, restart, reused names, and reused numeric session IDs; refusal of ambiguous destinations, cross-profile/cross-channel callers, closed callers, temporary TTY callers, and self-claimed caller fields.
5. Idempotency deduplication, fingerprint/scope mismatch rejection, cancellation and deadline checks both while waiting and immediately upon lock acquisition with no long-lived background waiters left behind, bounded busy retries across open/tables/meta/`BEGIN`/`op`/`COMMIT`, `OutcomeUnknown` preservation on reconciliation failure, and non-truncating `bell` failure reporting.
6. Retention boundaries (14-day unread expiry, 7-day read body retention from `max(first_read, last_active_reply)`, non-extending reopen/retry, 30-day metadata expiry) and raw-byte zero-residue checks for short, overflow, reopened, and rolled-back writes.
7. Body redaction across `Debug`, `MailAuditRecord`, non-body outputs, and parse errors; control-character escaping in human and JSON output; non-zero exit on stdout write/flush failure.
8. Concurrent multi-thread and multi-process contention with zero message loss, single claim per message in sequence order, and read-only `PRAGMA integrity_check == "ok"` on a byte copy of the closed database.

## 8. Current Verification Status and Unverified Scope

This section tracks implemented behavior and observed synthetic test results **by commit**, separated from scope that has not been verified. Each candidate commit still requires a full-suite run and independent review; results from earlier commits do not carry forward as verified results for later commits.

### Verified in Synthetic Isolated Tests

- **Dual-engine storage qualification (`tests/profile_mailbox_qualification.rs`, commit `8adbefbf`)**: Run against two separate `0700` temporary databases using `rsqlite-db` @ `d266e5d2ed01e58ba6716eea9faa4b7633273185` and `rusqlite 0.40.2` (never dual-writing one file). Three consecutive rounds passed **5 passed / 0 failed / 3 ignored child worker entry points** (spawned by the parent tests via `.alone()` with bounded RAII child cleanup):
  - Every new connection reads back `PRAGMA journal_mode = DELETE` and `PRAGMA secure_delete = ON` (`1`).
  - Short bodies, cross-page overflow bodies, `UPDATE` followed by deletion, reopen, and `MidTransactionBeforeCommit` rollback leave zero raw canary bytes in the main database file (and rollback sidefiles) without `VACUUM`, with raw marker preserved and `integrity_check_copy == "ok"`.
  - `ManualClock` retention checks verify 14-day unread expiry, Day 8 first read retaining 7 days, non-extending Day 10 reply retry, non-extending withdrawn reply, and zero raw residue without `VACUUM`.
  - Multi-thread and multi-process contention cover unique ordered claims, concurrent shared `read_key` deduplication, concurrent distinct-key batch reads with disjoint IDs matching exact sent bodies, and post-reopen replay integrity (`integrity_check_copy == "ok"`).
- **Lifecycle ack, cancellation, deadlines, and control envelope**:
  - `run_mail_job` (commit `9d46e3d5`) captures the exact `lifecycle_gen` inside the same mutex lock as the snapshot and acknowledges only that captured generation after confirmed commit; queued stale `Sync` jobs cannot regress committed newer routes or spuriously advance `rev`/`bell`, and failed/uncommitted/superseded reconciles never acknowledge uncommitted generations.
  - Per-generation retry budget, stale retry eviction, and atomic deactivation capture (commit `be1399a7`, 4 regression cases passed 3 rounds):
    - `is_sync_stale` is enforced uniformly across queued `Sync`, timeout retry, and overflow flush so older generations cannot overwrite already-persisted newer state or bump `rev`/`bell`.
    - Retry budget is tracked per generation (`retry_gen` / `retry_attempt`): only retries within the same generation share the bounded budget, while a newer generation receives a fresh bounded budget.
    - `current_lifecycle_snapshot_with_gen` captures `lifecycle_gen`, routes, and `pending_root_deactivations` in one lock acquisition inside `StoreLock` (avoiding stale empty pending lists taken before lock acquisition and avoiding lock-order inversions or I/O under locks).
  - **Latest confirmed-commit lifecycle handling (`src/mailbox/rpc.rs`, shared `valid_explicit_deactivations` / `confirm_committed_lifecycle`)**:
    - Both `run_sync_job` and `run_mail_job` reset and capture `Option<(u64, Vec<String>)>` at the start of every snapshot callback invocation (retries reset prior state; a `None` snapshot captures nothing).
    - For an existing store and its transaction callback, deactivation progress (`ack_root_deactivations`, `notify_deactivation_ack`) and `ack_lifecycle_gen(gen)` (gated on `is_current_authority()`) advance **only after a confirmed `COMMIT`**: either `Ok(committed_deact)` (using the store's returned list and captured `gen`) or `Err(MailboxError::PostCommit { .. })` (using the captured `gen` and valid explicit deactivation IDs from that winning snapshot callback, without skipping when pending deactivations were present).
    - On `PostCommit`, committed routes and valid explicit deactivations remain protected from regression by older queued `Sync` jobs; `run_sync_job` returns `true` so it does not retry a confirmed commit (returning `false` if no snapshot was captured), while `run_mail_job` still replies `ControlResponse::err(...)` and exits without executing `mail.*` or falsely reporting mail delivered.
    - Inside an existing store's transaction callback, pre-commit failures, `Busy`, rollbacks, `OutcomeUnknown`, and `None` snapshots acknowledge nothing.
    - Separately, when `run_sync_job` confirms no mailbox database exists at all (`format` is `NotFound` and `refuse_existing_store_files` finds no DB, side files, symlinks, or I/O errors), it acknowledges pending valid deactivations without creating a database or writing unnecessarily; unreadable, unknown, corrupt, incomplete-commit, or I/O error states never use this path.
    - The two `PostCommit` + explicit deactivation regressions were verified RED on `baacb895`; after the fix, targeted verification (18/18, RPC 56, and Clippy) passed prior to the single-line `rustfmt` cleanup.
  - Ordinary `rename`/`close` sync failures without `pending_deact` or `mail.*` traffic enter bounded retry (`MAX_SYNC_RETRIES = 5`, backoff `20ms..320ms`) and stop after budget exhaustion without busy-looping or creating unused databases.
  - Cold `open_or_init_store_with_cancel` enforces a single monotonic `Instant` deadline from per-root `init_lock` through `ensure_private_dir`, `open_existing_until` / `init_new_until`, and `StoreLock::acquire_until`, rejects mismatched channels on both fast-path and queued-waiter lookups without mutating existing routes/bell, and re-checks cancellation/deadline immediately upon acquiring the lock (including poisoned guards).
  - `control::handle_client` emits the mail-specific envelope (`ok: true`, inner `ok: false`, `outcome: "done"`, `code: "post_commit_error"`) when a timeout hits after a confirmed commit, including commits completing between the first check and `time_out_with_committed`; unstarted cancellations report `NotDone`, and unverifiable outcomes stay `Outcome::Unknown`.
  - Per-window `DeactFlushTracker` owned by `Sessions` isolates queued/in-flight/retry profile deactivation flushes across windows sharing the same UI thread and retries after a first `Saver::writing` failure on the next successful save without reopening.
- **Full-suite checkpoint on `b47866a8`**: Reported **4173 passed** with one failure: `slow_record_tests::each_receiver_of_the_window_names_its_cause`. Static cause tags (`slow_record::came("profile")`) were subsequently added to the `deact_flush_rx` and `mail_deact_ack_rx` receivers in `src/lib.rs` (commit `e9e41e08`).
- **Full-suite checkpoint on `d2cb7706`**: Isolated full-suite run across **149 suites** passed **4174 passed / 0 failed / 68 ignored**. This result applies strictly to `d2cb7706` and does not imply verification of `#509`, installed apps, or the three real agent runtimes.
- **End-to-end wiring and quiet foreground PTY (`tests/mailbox_wiring_e2e.rs`: 11 tests; `tests/mailbox_lifecycle_e2e.rs`: 7 tests)**:
  - Covers bidirectional CLI/MCP round-trips of all 7 operations, idempotent retries, human-readable formatting, broken stdout pipe (`EPIPE`) post-commit error recovery, cross-window root isolation, reopen durability, and refusal of missing store roots or self-claimed caller fields.
  - `busy_draft_recipient_receives_mail_without_pty_input_focus_or_process_change` passed **3 consecutive single-test rounds** using a real foreground synthetic Python PTY stand-in (`tcgetpgrp == getpgrp`, `OSC 7501 app=claude:state=working`), actual `Event::Text` unsent draft typing (no Enter), focus held on a third tab, nonce-verified live PID/PGID/draft stability, zero new raw PTY input bytes, and both CLI and MCP letters arriving as `waiting` and readable after controlled release. (The initial sandboxed attempt failed opening `/dev/tty` with `EPERM`; the test passed under the same isolated conditions once `/dev/tty` access was permitted.)

### Explicitly Not Yet Verified

- Three logged-in real agent runtimes (`claude`, `codex`, `agy`).
- WAL journal mode, high-volume throughput, and long-duration soak testing.
- Non-macOS or multi-platform behavior.
- Live installed app (`Rusterm.app` / `Rusterm Preview.app`) and release/DMG packaging state.
- Full-suite verification and independent review for any subsequent candidate commit after `d2cb7706` (no result is assumed before it runs).
