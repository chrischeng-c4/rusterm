# Rusterm Documentation

Technical documentation for Rusterm's runtime architecture, invariants, and operations. Visible UI screens live in Folio; this folder covers how Rusterm behaves under the hood.

## Start here (10-minute reading path)

1. [architecture.md](architecture.md) — Processes, sockets, ownership, failure modes, guarantees, and primary entrypoints.
2. [test-homes.md](test-homes.md) — Short mandatory `HOME` isolation rules for tests.
3. [ci.md](ci.md) — Short guide to CI stages, `gate`, and why doc-only PRs skip macOS runners.

## Read next, by task

- Changing control socket RPCs, CLI, or MCP tools: [control-plane.md](control-plane.md).
- Changing window/daemon transport or non-blocking reads: [window-and-rustermd.md](window-and-rustermd.md).
- Working with Rush runtime layout or bundling: [rush-runtime.md](rush-runtime.md) *(zh-Hant)* and [bundled-rush.md](bundled-rush.md) *(zh-Hant)*.

## Status legend

| Label | Meaning |
| --- | --- |
| `active` | Matches current code. |
| `partial` | Core design still holds, but specific sections or counts lag behind code (tracked in #522). |
| `embedded` | Compiled into the binary via `include_str!` and listed in `scripts/ci-files.sh` `read_by_code` (changes run macOS CI). |
| `historical` | Kept as a record of finished migrations or proposals; do not treat as current behavior. |
| `zh-Hant` | Existing Traditional Chinese operational doc (kept in Chinese without translation). |

> Files listed in `scripts/ci-files.sh` `read_by_code` (`agent-context.md`, `agent-guide.md`, `agent-pipeline.md`, `rename.md`) trigger macOS CI when modified.

## Planned canonical docs

Not written yet (listed without links to avoid broken references):

- `docs/status-and-messaging.md` — Status detection, draft safety, send-once, `unknown`, and message queue (planned, #524).

## All documents

### Architecture, lifecycle, and runtime

- [architecture.md](architecture.md) — `active` — Processes, IPC sockets, spawn/death rules, guarantees, and entrypoints.
- [storage.md](storage.md) — `active` — On-disk files, schemas/versions, locks, atomic writes, Keychain layout, and foreign files (#525).
- [lifecycle-and-state.md](lifecycle-and-state.md) — `active` — Tab lifecycle (kept vs. lost), version compatibility matrices, and Release/Preview isolation.
- [window-and-rustermd.md](window-and-rustermd.md) — `active` — Non-blocking window mirror and `rustermd` transport design.
- [restart-window.md](restart-window.md) — `active` — Window restart, update prompt, and restore-on-show flow.
- [performance-and-troubleshooting.md](performance-and-troubleshooting.md) — `active` — UI non-blocking rules, budgets (incl. open-files limit), App Nap, slow records, and safe troubleshooting.
- [open-files.md](open-files.md) — `active` (`zh-Hant`) — Redirects to [performance-and-troubleshooting.md](performance-and-troubleshooting.md#why-rustermd-raises-its-open-file-soft-limit-srcopen_filesrs).
- [preview.md](preview.md) — `active` (`zh-Hant`) — Redirects to [lifecycle-and-state.md](lifecycle-and-state.md#release-vs-preview-channel-isolation).
- [profiles.md](profiles.md) — `active` (`zh-Hant`) — Short overview of profile directories and v2 format.
- [profile-roles.md](profile-roles.md) — `active` — Profile role defaults (`console`, `worker`, `reviewer`, `planner`), `--role` launch, and compatibility (#519, #543).
- [profile-shortcuts.md](profile-shortcuts.md) — `active` — Profile keyboard shortcuts and width thresholds.
- [app-nap.md](app-nap.md) — `active` — Keeping hidden windows awake against macOS App Nap.
- [slow-record.md](slow-record.md) — `active` — Formats for `slow.jsonl` and `turns.jsonl` latency diagnostics.
- [system-metrics.md](system-metrics.md) — `active` — Zero-subprocess system and agent resource sampling.

### Control plane, CLI, MCP, and security

- [control-plane.md](control-plane.md) — `active` — Control socket JSON-RPC, CLI commands, and MCP server specification.
- [security.md](security.md) — `active` — Trust boundaries, peer UID checks, `_caller` scoping, private TTY, credentials, Hive sandbox, and signing/update checks.
- [agent-context.md](agent-context.md) — `embedded` (`read_by_code`) — Short startup context injected into agents.
- [agent-guide.md](agent-guide.md) — `embedded` (`read_by_code`) — Full agent CLI/MCP guide and exit codes (`rusterm help agent`).
- [private-tty.md](private-tty.md) — `active` (`zh-Hant`) — Redirects to [security.md](security.md#3-private-tty-isolation).
- [worktree-layout.md](worktree-layout.md) — `active` — `<repo>/main` and parallel git worktree conventions.
- [new-work.md](new-work.md) — `active` — `rusterm wt new` and `/rusterm:new-wt` workflow.
- [agent-launch.md](agent-launch.md) — `active` — Unified interactive agent launch specification.
- [setup-permission.md](setup-permission.md) — `active` — One permission policy for Claude Code, `agy`, and Codex (`rusterm setup permission`, #546).
- [agent-catalog.md](agent-catalog.md) — `active` — Agent model/effort catalog queries, per-agent caching, and unified validation (#516).
- [start-hook.md](start-hook.md) — `active` — Delivering agent startup context via `SessionStart` hooks.

### Messaging, questions, and auto-nudge

- [message-and-draft.md](message-and-draft.md) — `active` — Delivering messages without destroying user drafts.
- [message-queue.md](message-queue.md) — `active` — Message queue and steer design (#510).
- [ask-user.md](ask-user.md) — `active` — `ask.user` request validation and hook specification.
- [question-forwarding.md](question-forwarding.md) — `active` — Forwarding worker questions to the workspace console (#499).
- [auto-nudge.md](auto-nudge.md) — `active` — Auto-Ask Nudge and Judge specification.

### Agents, terminal, and UI

- [agents.md](agents.md) — `active` — Measured interactive agent capabilities, including read-only reviewer launch (#515).
- [folder-trust.md](folder-trust.md) — `active` — Measured folder-trust behavior for Claude Code, `agy`, and Codex (#493).
- [agy.md](agy.md) — `active` — Antigravity CLI (`agy`) tab integration design and measurements.
- [codex.md](codex.md) — `active` — Codex CLI (`codex`) tab integration design and measurements.
- [context-usage.md](context-usage.md) — `active` — Claude Code context usage via `statusline-tap`.
- [terminal-input-and-rendering.md](terminal-input-and-rendering.md) — `active` — Mouse, selection, IME, `!` paste, and font rendering.
- [pane-names.md](pane-names.md) — `active` — Tab and sender naming rules (#471).
- [inspector.md](inspector.md) — `active` — Tab Inspector technical design.
- [inspector-questions.md](inspector-questions.md) — `active` — Questions page inside the Tab Inspector (#501).
- [pull-request-lookup.md](pull-request-lookup.md) — `active` — Background pull request lookup via `gh`/`glab`.
- [md3-adoption.md](md3-adoption.md) — `active` — Material Design 3 component adoption boundaries.
- [design-versions.md](design-versions.md) — `active` — Design versioning workflow and `design/v*/` snapshots.

### Rush, packaging, updates, and Hive

- [rush-runtime.md](rush-runtime.md) — `active` (`zh-Hant`) — Rush runtime directories, repair, and fallback behavior.
- [rush-upgrade.md](rush-upgrade.md) — `active` (`zh-Hant`) — Rusterm and Rush pairing and upgrade steps.
- [bundled-rush.md](bundled-rush.md) — `active` (`zh-Hant`) — Bundled Rush layout, signing, and licensing.
- [update.md](update.md) — `active` (`zh-Hant`) — `rusterm update` installation and verification flow.
- [release-dmg.md](release-dmg.md) — `active` (`zh-Hant`) — GitHub Actions DMG packaging workflow.
- [hive.md](hive.md) — `active` (`zh-Hant`) — Local Hive workflow preview (disabled by default).
- [agent-pipeline.md](agent-pipeline.md) — `embedded` (`read_by_code`) — Short Hive pipeline submission summary.

### CI and testing

- [ci.md](ci.md) — `active` — CI stages, `gate`, and doc-only PR rules.
- [test-homes.md](test-homes.md) — `active` — Keeping every test isolated from the user's real `HOME`.

### Historical records

- [rename.md](rename.md) — `historical` (`read_by_code`) — Rename migration record and trial notes (0.7.1); editing it runs macOS CI.
- [ember-bridge.md](ember-bridge.md) — `historical` — Unimplemented Ember task-bridge proposal (0.7.0 era).
- [upgrading-to-profiles.md](upgrading-to-profiles.md) — `historical` (`zh-Hant`) — Legacy v1-to-v2 profile upgrade guide (note: `CLAUDE_CONFIG_DIR` isolation and `.stopping` behavior still apply).
