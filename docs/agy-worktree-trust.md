# Worktree folder trust proposal (`#493`)

Status: **Draft proposal — policy and CLI behavior not yet locally verified.** This document does not turn on automatic trust. Related: #491, #411, #439, #494. Separate from #475 (Git access) and #456 (Rush runtime path / OS sandbox).

## Goal

When a user starts several workers for one repository, allow them to decide **once** which new Rusterm-created worktrees may launch without another folder trust prompt — while keeping every agent's normal prompt everywhere else.

## Verified sources and boundaries

Reference versions recorded for this proposal:

- Antigravity CLI (`agy`): `1.6.4`
- Codex CLI (`codex-cli`): `0.180.0`
- Claude Code (`claude`): `2.1.358`

### Desktop App trust vs. CLI trust

Official Antigravity documentation ([Workspace Trust](https://antigravity.google/docs/workspace-trust/)) applies Workspace Trust and Restricted Mode to the desktop App and **explicitly states that the Antigravity CLI uses a separate startup trust prompt**. Other desktop App rules **must not** be extrapolated to the CLI, and trust granted in the desktop App is **not** inherited by `agy` CLI.

Separately, the official [Antigravity CLI Reference](https://antigravity.google/docs/cli/reference/) documents:

- `--settings`: applies overrides to the current session only (without writing permanent settings).
- `trustedWorkspaces`: managed automatically by the CLI from the user's own choices.

Whether `--settings` and `trustedWorkspaces` can be combined **before** the CLI startup trust prompt is **unverified** and has not been locally tested.

### Folder trust vs. other permissions

For the **desktop App**, official documentation ([Workspace Trust](https://antigravity.google/docs/workspace-trust/)) explicitly defines Workspace Trust / Restricted Mode as gating repository-level executable customizations (such as hooks, MCP server configs, or project settings). For the **CLI**, official documentation states only that it uses a separate startup trust prompt — the exact CLI trust scope and whether `--settings` can override it remain **unverified**, and desktop App rules must not be extrapolated to infer CLI behavior or settings overrides. In both cases, folder/workspace trust is separate from:

- OS shell sandbox rules (filesystem/execution restrictions)
- file access and Git access (#475)
- tool/command approval prompts
- hook definition review
- sign-in / authentication state

### Documented trust mechanisms (current candidates, **not** tested as supported)

| Agent | Documented persistent store | Candidate per-session mechanism | Status |
|---|---|---|---|
| `agy` (`1.6.4`) | `~/.gemini/antigravity-cli/settings.json` (`trustedWorkspaces: string[]`, managed automatically by CLI from user's choices per [CLI Reference](https://antigravity.google/docs/cli/reference/)) | `--settings <json\|file>` (session-only override per [CLI Reference](https://antigravity.google/docs/cli/reference/)) | **Unverified candidate** — whether `--settings` and `trustedWorkspaces` can be combined before the startup trust prompt is unverified; also unverified whether it avoids writing disk or preserves other user settings. Parent/glob inheritance is unverified (public issue `google-antigravity/antigravity-cli#1704` reports exact paths only). |
| `claude` (`2.1.358`) | `~/.claude.json` (`projects["<abs-path>"].hasTrustDialogAccepted`) | None found in public docs checked | **Not documented** — exact path per worktree; no session-only flag verified. |
| `codex` (`0.180.0`) | `$CODEX_HOME/config.toml` (`[projects."<abs-path>"] trust_level = "trusted"`) | `-c` override | **Unverified candidate & deprecated** — `-c` is marked deprecated in `0.180.0` (`docs/codex.md`) and unverified for trust review. |

## Limits and non-goals

Rusterm **will not**:

- inherit desktop App trust into the CLI
- type answers into any interactive prompt
- write to global agent configuration files (`~/.gemini/antigravity-cli/settings.json`, `~/.claude.json`, `~/.codex/config.toml`)
- pass bypass flags (`--dangerously-skip-permissions`, `--dangerously-bypass-approvals-and-sandbox`, `--dangerously-bypass-hook-trust`) or switch terminal tabs to `agy --hub`
- automatically retry a launch after failure or timeout (no duplicate workers)

## Proposed one-time user choice (v1)

- **Off by default.** Only the user can opt in, inspect saved scopes, and revoke them.
- **Visible scope:** Every saved choice explicitly shows the **channel** (Rusterm vs. Preview), **workspace**, **repository identity** (`common_git_dir` / canonical main checkout), **allowed worktree parent location**, **agent**, and **profile**.
- **Scope limit:** Applies **only** to new worktrees created by Rusterm (CLI, MCP, and window paths) for that repository inside that parent location. Existing folders (`tab open --cwd`), reopened tabs, and other repositories remain outside the choice.
- **Launch-time verification:** Resolve canonical paths (rejecting symlinks escaping the allowed parent) and verify repository identity before applying any mechanism.
- **Fresh decision required when:** the folder moved or was replaced, the match is ambiguous, any scope attribute differs (repository, profile, agent, channel, location), or the user previously refused.

## Revocation

- Turning the feature off or revoking a scope takes effect on the **next launch**: Rusterm stops passing any session-scoped override and does not leave persistent trust entries in global agent settings.
- Already-running sessions keep the state they started with.

## Handling when unsupported or uncertain

When an agent has no verified, safe, non-global mechanism — or when the scope check is uncertain:

1. Leave the agent's normal startup trust prompt untouched for the user to answer.
2. Mark the tab as waiting (`waits_for_user` in `--json` and tab status UI) with repository, branch, worktree path, agent, profile, and channel context.
3. Reduce tab-switching friction without auto-answering (for example, surfacing a queue or jump action to the next waiting tab).

## Before implementation

1. Obtain separate owner authorization and execute the isolated measurement plan (offline/temp fixtures only; **not executed yet**) to resolve each **Unverified candidate** above. No self-answering, pre-trusting, or setting modifications.
2. Confirm whether v1 ships session-scoped trust only for verified agents plus waiting-tab UX for all three agents, or waits for upstream support.
3. For any visible change (new screen, settings control, or waiting-tab UI), update **Folio「Rusterm Design」** and obtain **explicit owner confirmation** before TDD and independent review.
