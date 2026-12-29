# Profile Mailbox Specification

> **Status**: Target specification for Rusterm **#502** (documentation only). No code wiring, CLI/MCP integration, or verification results are claimed by this document.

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
- **Caller authority**: Commands carry no caller identity fields. Rusterm resolves the caller solely from the **verified originating tab** (open, non-temporary, matching channel and profile) — never substituting the currently focused tab. Closed tabs, temporary TTY tabs, unknown callers, wrong channels, and self-claimed caller flags/fields are refused.
- **Server-owned route revisions**: Only the server side may advance route revisions. Clients cannot set or bump route revisions directly.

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

> **Note**: The `list` (`1..1000`) and `read` (`1..100`) limits above are currently **proposed** defaults pending final confirmation.

- **Idempotency**:
  - `send` / `reply` with `--key` verify full caller identity, `profile_id`, target/`reply_to_id`, `wants_answer`, and payload fingerprint (when present). Matching retries return the original `message_id` without duplicating mail or extending retention; mismatches return `Conflict`/`Forbidden`.
  - `read` with `--key` requires an open caller in an active profile, verifies participant ownership, preserves exact batch order, reports explicit `body_status` (`available`, `purged`, or `metadata_removed`), propagates read/corrupt errors rather than skipping entries, and rejects scope/limit mismatches.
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
- **Output failure handling**: When `stdout` serialization, write, or flush fails (or when a post-commit permission check fails), mutating operations such as `send` or `read` may already have committed and must **not** unconditionally report `not_done`:
  - If the commit is **known to have succeeded**, preserve **"committed + reason"** (outcome **`done`** with the underlying failure reason, without echoing body text) and return a **non-zero exit code**.
  - If the commit state cannot be reconciled and is **unknown**, return outcome **`unknown`** (`OutcomeUnknown`, exit code `3`) and reconcile with the original idempotency key — never blindly re-send.
- **Exit codes** (aligned with Rusterm command outcomes):
  - `0` — `done` (command and output succeeded)
  - `1` — `not_done` (or non-zero output failure when paired with a known-committed `done` outcome)
  - `3` — `unknown` (`OutcomeUnknown`, including reconciliation failure after an uncertain commit)

## 7. Verification Rules

Target verification criteria to be implemented and run with isolated temporary stores and synthetic data (never real user data or Hive):

1. New connection verifies `PRAGMA journal_mode = DELETE` and `PRAGMA secure_delete = ON` readback `1`.
2. Pre-open `format` marker checks, missing DB refusal, corrupt DB preservation, schema/table verification, and refusal to initialize over existing store files.
3. Full `send`, `status`, `list`, `read` (fresh + keyed replay), `show`, `reply`, and `withdraw` round-trip with distinct read/reply/withdraw states and closed-tab reply behavior.
4. Stable `tab_id` across rename, restart, reused names, and reused numeric session IDs; refusal of ambiguous destinations, cross-profile/cross-channel callers, closed callers, temporary TTY callers, and self-claimed caller fields.
5. Idempotency deduplication, fingerprint/scope mismatch rejection, cancellation and deadline checks both while waiting and immediately upon lock acquisition with no long-lived background waiters left behind, bounded busy retries across open/tables/meta/`BEGIN`/`op`/`COMMIT`, `OutcomeUnknown` preservation on reconciliation failure, and non-truncating `bell` failure reporting.
6. Retention boundaries (14-day unread expiry, 7-day read body retention from `max(first_read, last_active_reply)`, non-extending reopen/retry, 30-day metadata expiry) and raw-byte zero-residue checks for short, overflow, reopened, and rolled-back writes.
7. Body redaction across `Debug`, `MailAuditRecord`, non-body outputs, and parse errors; control-character escaping in human and JSON output; non-zero exit on stdout write/flush failure.
8. Concurrent multi-thread and multi-process contention with zero message loss, single claim per message in sequence order, and read-only `PRAGMA integrity_check == "ok"` on a byte copy of the closed database.
