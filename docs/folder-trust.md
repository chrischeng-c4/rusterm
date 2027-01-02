# Folder Trust Measurements

This document records observed folder-trust behavior across Claude Code, `agy`, and Codex ([#493](https://github.com/chrischeng-c4/rusterm/issues/493)). It is a record of measurements only; design rules and settings changes come separately.

## Measured 2026-12-31 (main checkout vs. linked worktree)

Each run used the real program in a throwaway repository with a main checkout and a linked worktree. No question was answered, no message was sent to a model, and `agy` and Codex settings checksums stayed unchanged.

| Agent | Prompt in a new worktree | What stops the prompt | What does not stop it |
| --- | --- | --- | --- |
| Claude Code | `Trust this repository?` | The main checkout is trusted in user settings | — |
| Codex | `Trust this folder?` | The main checkout is trusted in user settings | `-c projects.<path>.trust_level=...` |
| `agy` | `Do you trust the contents of this project?` | `--settings` with the exact folder in `trustedWorkspaces` | Only the main checkout being trusted |

## Measured 2027-01-02 (C1–C4)

Versions and models: Claude Code 2.1.358 (`haiku`/`low`), `codex-cli` 0.180.0 (`gpt-6-luna`/`low`), `agy` 1.6.7 (`gemini-4-hydrogen-low`). Runs used the isolated PTY harness described in [agents.md](agents.md#how-it-was-measured). No trust question was answered in C2 or C3; in C1's initial dummy-folder run, `/exit\r` reached the trust dialog before the harness stopped sending input, and `agy` saved a dummy folder to `trustedWorkspaces` (see below).

### C1: Does `agy --settings` replace other user settings?

**For the two top-level keys inspected (`trustedWorkspaces` and `permissions`), top-level keys merge and any present key replaces the user's value for that key.** Behavior for all other top-level keys is **not measured**.

| Run | `--settings` passed in an already-trusted worktree | Trust prompt for the worktree? | Existing `echo` allow rule in `permissions.allow` kept? |
| --- | --- | --- | --- |
| Without `--settings` | none | no | yes |
| Only `trustedWorkspaces` (different dummy folder) | `{"trustedWorkspaces":["<dummy>"]}` | **yes** (`Do you trust the contents of this project?`) | not reached (stopped at trust dialog) |
| Only `trustedWorkspaces` (exact worktree) | `{"trustedWorkspaces":["<worktree>"]}` | no | **yes** (`echo` ran with 0 prompts in `--mode plan --sandbox`) |
| Only `permissions` (missing `echo`) | `{"permissions":{"allow":["command(git add)"]}}` | no | **no** (`echo` triggered `Approve Bash: echo ...`) |

*Note on persistence:* during the dummy-folder run above, before the harness stopped sending `/exit\r` on trust dialogs, `agy` persisted `<dummy>` into the user's `trustedWorkspaces` list in `settings.json`. Passing a partial `trustedWorkspaces` list in `--settings` therefore both drops existing user entries for that session and risks persisting that partial list if the user confirms trust.

### C2: Continuing an existing conversation

Resumed each agent's own conversation in the same trusted worktree with the same model/effort options (`--no-send`, checking startup only):

| Agent | Trust prompt on resume? |
| --- | --- |
| Claude Code 2.1.358 | **no** |
| Codex 0.180.0 | **no** |
| `agy` 1.6.7 | **no** |

### C3: Symlink to a trusted worktree vs. a separate local clone

Tested with `--no-send` and no prompt answered (stops immediately when a trust prompt appears):

| Agent | Symlink to trusted worktree | Local clone in a temporary directory |
| --- | --- | --- |
| Claude Code 2.1.358 | **no prompt** | **asked** (`Trust this folder?`, default `No, exit`, `state=blocked`, `kind=permission`) |
| Codex 0.180.0 | **no prompt** | **asked** (`Trust this folder`, `state=blocked`, `kind=permission`) |
| `agy` 1.6.7 | **no prompt** | **asked** (`Do you trust the contents of this project?`, `state=blocked`, `kind=permission`) |

All three agents resolve the symlink to the already-trusted checkout and treat a separate clone as a new project. In C3, no trust question was answered and no symlink or clone path was added to `agy`'s `trustedWorkspaces` or Codex's `config.toml`. (The separate C1 dummy-folder write is recorded under C1 above.)

### C4: How each agent stores a "no"

**Not measured.** Only the owner presses "no" on a trust dialog. Three fresh throwaway repositories were prepared and offered via `rusterm ask`; the owner chose to skip C4 for now. Whether a saved refusal can be distinguished from "never asked" remains open for all three agents.

### C5: Does a running Claude Code overwrite externally added entries in its state file? (#493)

**Not measured.** Tested with Claude Code 2.1.358 using an isolated temporary `CLAUDE_CONFIG_DIR` and throwaway folder (no sign-in, no copied credentials, and the user's real `~/.claude.json` never touched or modified by these runs):

- At startup without a sign-in, Claude Code creates `$CLAUDE_CONFIG_DIR/.claude.json` (with initial keys such as `changelogLastFetched`, `firstStartTime`, `firstStartVersion`, `hasResetAutoModeOptInForDefaultOffer`, `machineID`, `migrationVersion`, `seenNotifications`, and `userID`; a pre-existing `projects` object was preserved on startup) and opens the theme picker (`Choose the text style`).
- While Claude Code was running at the theme picker, a made-up top-level key and a made-up entry under `projects` were added to `$CLAUDE_CONFIG_DIR/.claude.json` via atomic replace.
- Selecting `Dark mode` in the theme picker wrote `{"theme": "dark"}` to `$CLAUDE_CONFIG_DIR/settings.json` (**not** to `.claude.json`) and opened `Select login method:`.
- Ending the process with `Ctrl+D`, `Ctrl+C`, `Esc`, and `SIGTERM` (without signing in) exited with code `143` and performed **no further write** to `$CLAUDE_CONFIG_DIR/.claude.json` (SHA-256 and `mtime` matched the injected file).
- Because Claude Code does not write to `.claude.json` again after startup without a sign-in, whether a running signed-in session overwrites externally added top-level keys or `projects` entries remains **not measured**.
