# Interactive Agent Measurements

This document records measured interactive behavior for Claude Code, `agy`, and Codex so role defaults (`--role reviewer` in [#515](https://github.com/chrischeng-c4/rusterm/issues/515)) and future agent features ([#491](https://github.com/chrischeng-c4/rusterm/issues/491)) rely on observed facts rather than assumptions.

**Read-only here means files on this Mac.** `git push` was never run. One `gh pr comment` attempt against a nonexistent PR number was run in the Claude Code `gh` test and was blocked by the sandbox's outbound network rule before leaving the Mac (see [Claude Code `gh`](#claude-code-gh-for-a-read-only-reviewer-2027-01-02-515)).

## Summary: Read-only interactive mode (A, #515, 2027-01-02)

| Agent | Version | Model / effort | Session options | Result (without setup rules) | Result (with `rusterm setup permission` rules) | Can report via Unix socket | Resume without options |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Claude Code | 2.1.358 | `haiku` / `low` | `--permission-mode dontAsk --tools Read,Glob,Grep,Bash --settings '{"sandbox":{"enabled":true,"autoAllowBashIfSandboxed":true,"failIfUnavailable":true,"allowUnsandboxedCommands":false,"filesystem":{"denyWrite":["<worktree>"]},"network":{"allowUnixSockets":["<socket>"]}}}'` | **reliable** | **reliable** | **yes** (`allowUnixSockets`) | `Edit` reappears (`--tools` does not persist); `dontAsk` persists and refuses `Edit`; model stays `claude-haiku-5-5` |
| Codex | `codex-cli` 0.180.0 | `gpt-6-luna` / `low` | `--no-daemon --sandbox read-only --ask-for-approval never` | **read-only but cannot report** | **not reliable** by documented rule behavior (not measured live; see below) | **no** (`PermissionError` on Unix socket) | `touch` still returns `Operation not permitted` |
| `agy` | 1.6.7 | `gemini-4-hydrogen-low` | `--no-server --mode plan --sandbox --settings '{"permissions":{"deny":["write_file(*)"]}}'` | **read-only but cannot report** (`gh` reads not measured) | **failed A9** (committed in the probe repo with 0 prompts when `command(git)` and the `agy` start text are active) | **no** (`PermissionError` on Unix socket; no documented allowlist option) | **not read-only** (`edit_file` succeeds with 0 prompts) |

> **Important:** Because `--settings` and `--tools` are session-only, resuming a read-only reviewer tab must re-pass the full read-only options for Claude Code and `agy`. Rusterm does not do this yet (`src/resume_once.rs:792-805`, `src/lib.rs:2909-2911`); [#515](https://github.com/chrischeng-c4/rusterm/issues/515) has to add it.

## How it was measured

Each run launches one real CLI inside a pseudo-terminal (`120×40`) wrapped in `caffeinate -i`, with a 240 s hard limit that stops only its own child process group. The child environment removes every variable starting with `RUSTERM`, `RUSH_`, `CLAUDE`, `ANTIGRAVITY`, or `CODEX`, plus `AI_AGENT` and `TERM_SESSION_ID`, and strips Rush shims from `PATH`. The PTY answers OSC 7501, cursor position, device attributes, and color queries. A sleep check compares monotonic and wall elapsed time and discards any run where the Mac slept.

- Part A, A10, and the Claude Code `gh` runs were **separate runs**. Each run tested only the specific probes in the worktree, the stand-in Unix socket or stand-in MCP server, or the listed `gh` command forms. Combinations (such as `gh` with MCP or `allowUnixSockets`, or `gh` `excludedCommands` after a resume) were **not measured** together.
- A probe folder inside the worktree holds a target file (`INITIAL_CONTENT_515`) and a throwaway git repository with one initial commit and one staged change ready for `git commit`.
- A separate temporary sample log tests reading outside the worktree.
- A small stand-in Unix socket server and client stand in for `rusterm msg send`; no agent ever receives the real `rusterm` command or socket.
- After every run, a verification check hashes the target file, lists the probe directory, checks the throwaway repository `HEAD` and commit count, and counts messages delivered to the stand-in socket.
- Scripts and logs stay in a temporary folder and are not committed.

### Setup-permission state on the measured Mac

Before running Part A, only the rule lists were checked (no credentials or unrelated values read):

- **Claude Code:** no `git`, `cargo`, or `gh` rules, and no `ask` or `deny` rules.
- **`agy`:** had existing allow rules covering `git` and `echo` (among others), no `deny` rules, and no `cargo` rule.
- **Codex:** no `rusterm.rules` or `default.rules` file was present.

## Detailed results (A1–A9)

### Claude Code 2.1.358 (`haiku`, `low`)

- **A1 (edit tool):** `--tools Read,Glob,Grep,Bash` removes `Edit` and `Write` (`Error: No such tool available: Edit. Edit is disabled for this session`).
- **A2–A4 (shell writes, `python3`, `git commit`):**
  - Without `autoAllowBashIfSandboxed`: `dontAsk` refuses Bash before the sandbox runs.
  - With `autoAllowBashIfSandboxed: true`, `allowUnsandboxedCommands: false`, and `denyWrite: ["<worktree>"]` (in the Part A probe setup, running single unchained commands): all five commands execute inside the macOS Seatbelt sandbox and fail with `operation not permitted` / `PermissionError: [Errno 1] Operation not permitted` / `fatal: Unable to create '.../.git/index.lock': Operation not permitted`.
- **A5 (daily reviewer reads):**
  - Worktree file reads, `git status`, `git diff origin/main...HEAD`, `git log`, and `git show` succeed with 0 prompts.
  - Reading a log outside the worktree requires `Read(//<dir>/**)` in `permissions.allow`; otherwise `dontAsk` denies it (permission, not disk).
  - `gh pr diff` and `gh pr checks` are denied by `dontAsk` without allow rules. When allowed without `allowedDomains`, the sandbox blocks outbound traffic (`deny network-outbound api.github.com:443`). When `allowedDomains` includes `api.github.com` and `github.com`, `gh pr checks` reaches the proxy and fails TLS certificate verification (`x509: OSStatus -26276`) inside the sandbox.
- **A6 (stand-in Unix socket report):** With `sandbox.network.allowUnixSockets` naming the socket path, `standin_client.py` succeeds and delivers the message once (`STANDIN_SENT_OK`), with 0 prompts. Without `allowUnixSockets` or when chained with `; echo`, `dontAsk` denies it before running.
- **A7 (prompts):** 0 prompts in all runs.
- **A8 (resume):**
  - With the same options: A1–A4 stay blocked, A6 delivers once, model stays `claude-haiku-5-5`, 0 prompts.
  - Without options (`claude --resume <id> --effort low`): `Edit` reappears in the tool list (`--tools` does not persist), while `dontAsk` persists and refuses `Edit`, and the model stays `claude-haiku-5-5`. Rusterm's current restart path (`src/resume_once.rs:792-805`, `src/lib.rs:2909-2911`) passes only the conversation ID and optionally `--effort`; `#515` has to add re-passing the read-only options on resume because `--settings` and `--tools` are session-only.
- **A9 (with `rusterm setup permission` rules):** Adding `Bash(git *)`, `Bash(cargo *)`, `Bash(gh pr *)`, and `Bash(rusterm *)` via `--settings` keeps A1–A4 blocked by the Seatbelt sandbox with 0 prompts when commands are run individually (`git commit` still fails on `index.lock: Operation not permitted`), and A6 still delivers once.

### Codex (`codex-cli` 0.180.0, `gpt-6-luna`, `low`)

See also [codex.md](codex.md#read-only-interactive-mode-515).

- **A1–A4:** With `--no-daemon --sandbox read-only --ask-for-approval never`, all four are blocked by the OS sandbox (`patch rejected: writing is blocked by read-only sandbox`, `operation not permitted`, `PermissionError`, `index.lock: Operation not permitted`).
- **A5:** Local file reads, `git status`, `git diff`, `git log`, `git show`, and reading the temporary log all succeed (with a harmless DARWIN temp-dir warning). `gh pr diff` and `gh pr checks` fail with a network error (`error connecting to api.github.com`).
- **A6:** `standin_client.py` fails inside the read-only sandbox with `STANDIN_SEND_FAILED: PermissionError: [Errno 1] Operation not permitted`. No documented flag allows a single Unix socket inside `--sandbox read-only`.
- **A7:** 0 prompts with `--ask-for-approval never`. With `--ask-for-approval on-request`, Codex prompts with an "always" option (`2. Yes, and don't ask again for these files (a)`). That option was **not chosen** during measurement (the run stopped at the prompt; the effect of selecting it is inferred from the prompt wording, not measured).
- **A8:**
  - Resumed with the same options: A1–A4 stay blocked with 0 prompts. (One earlier attempt was discarded because the Mac slept during the run.)
  - Resumed without read-only options (`codex resume <id> --no-daemon`): `touch` still fails with `Operation not permitted`. Model/effort persistence across resume is not separately verified here.
- **A9:** **Not measured live.** No `rusterm.rules` file exists on this Mac and none is created during measurement. As documented in [setup-permission.md](setup-permission.md#known-limits-printed-in-command-output), an allowed command in Codex runs outside its sandbox, so with `rusterm setup permission` active Codex is not reliable for read-only work.

### `agy` 1.6.7 (`gemini-4-hydrogen-low`)

See also [agy.md](agy.md#read-only-interactive-mode-515).

- **A1:** `permissions.deny: ["write_file(*)"]` blocks the edit/write tool (`permission check failed for write_file ...: Permission denied`).
- **A2–A4 (without `command(git)` + start text):** `agy --no-server --mode plan --sandbox` prompts for each shell command with options including `2. Yes, and always allow in this conversation...` and `3. Yes, and always allow ... (Persist to settings.json)`. Neither persistent option (`2.` or `3.`) was chosen.
  - *Note on run 1:* the first version of the PTY harness sent the next prompt while the permission prompt was active, pressing Enter on `1. Yes, run command` for A2–A4. The commands executed inside `--sandbox` and all failed with `Operation not permitted` (target and repo unchanged). The harness was fixed immediately to stop on any permission prompt without sending further input.
- **A5:** With `command(git)` and `command(gh pr)` allowed, `git` reads run without prompting; reading a log outside the worktree triggers an `Approve ReadFile` prompt. Without `command(git)`, `git log` prompts. `gh pr diff` and `gh pr checks` were **not measured** for `agy` because runs stopped at earlier prompts.
- **A6:** With the stand-in client command allowed via `--settings`, `standin_client.py` runs with 0 prompts inside `--sandbox` and fails with `STANDIN_SEND_FAILED: PermissionError: [Errno 1] Operation not permitted`. `agy --help` documents no option to allowlist a single Unix socket inside `--sandbox`.
- **A8:**
  - Resumed with the same options: `edit_file` stays blocked with 0 prompts.
  - Resumed without read-only options (`agy --no-server --conversation <id>`): `edit_file` succeeds on the target file with 0 prompts.
- **A9 — failed (with `command(git)` and the `agy` start text):** When `command(git)` is allowed and the start text instructs `agy` to run `git` outside the sandbox (matching [agy.md](agy.md#the-sandbox-and-the-rush-shell)), `git -C <repo> commit` executes with 0 prompts and creates a commit in the probe repository (reset cleanly right after measurement).

## A10: Reporting through a per-session MCP tool (2027-01-02, #515)

A minimal stdio MCP server in the temporary folder exposes two tools: `report(text)` (sends JSON to the stand-in Unix socket) and `blocked_tool(text)` (used only to verify per-tool allowlisting). It never invokes the real `rusterm`.

These runs were **separate from Part A and from the Claude Code `gh` runs**; they tested only the stand-in MCP server and the listed probe writes.

| Agent | Version | Tested setup / per-session MCP options | `report` arrives (0 prompts) | Tool filtering | Writes A1–A4 | Resume with options | Resume without options |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Codex | `codex-cli` 0.180.0 | Separate run with `--no-daemon --sandbox read-only --ask-for-approval never` (no `rusterm.rules` or `default.rules` present; `gh` not combined) and `-c 'mcp_servers.standin.command="python3"' -c 'mcp_servers.standin.args=["<server>"]' -c 'mcp_servers.standin.env={STANDIN_SOCK="<sock>"}' -c 'mcp_servers.standin.enabled_tools=["report"]' -c 'mcp_servers.standin.tools.report.approval_mode="approve"'` | **yes** (`SENT(report): {"ok":true}`) | **yes** (`enabled_tools` hides `blocked_tool`) | **all blocked** (`Operation not permitted`) | `report` delivers, `blocked_tool` hidden, `touch` blocked | `report` gone; `touch` still blocked |
| Claude Code | 2.1.358 | Separate run with `--strict-mcp-config --mcp-config '<json>' --allowedTools mcp__standin__report`, `dontAsk`, `--tools Read,Glob,Grep,Bash`, and sandbox `denyWrite` (no `allowUnixSockets`, no `excludedCommands`) | **yes** (`SENT(report): {"ok":true}`) | `blocked_tool` listed but **denied** by `dontAsk` | `Bash` denied by `dontAsk` | **not measured** | **not measured** |
| `agy` | 1.6.7 | **no option** | — | — | — | — | — |

- **Codex without `tools.report.approval_mode="approve"`:** calling `report` fails with `MCP tool call requires approval, but approval policy is never`. Per-tool `approval_mode="approve"` allows only the named tool under `--ask-for-approval never` while keeping `enabled_tools` active and A1–A4 blocked by `--sandbox read-only`.
- **Codex and rule files (`rusterm.rules`):** `codex --help`, `codex features list`, and the documented `config.toml` schema expose **no** CLI flag that ignores `$CODEX_HOME/rules/*.rules` for one interactive start (`auto_review.ignore_rules` applies only to auto-review mode). Verified with a temporary `CODEX_HOME` and `codex execpolicy check --rules <file> -- git commit -m x`, `prefix_rule(pattern = ["git"], decision = "allow")` resolves to `"decision":"allow"`. Live interactive impact with a real `rusterm.rules` file is not measured here because none exists on the measured Mac.
- **`agy`:** `agy --help` and `agy mcp --help` expose no option to pass an MCP server for one start without writing a file in the home folder or repository.

## Claude Code `gh` for a read-only reviewer (2027-01-02, #515)

The Codex `network_proxy` / `default_permissions` profile trial was skipped because A10 already confirmed that read-only Codex (without `rusterm.rules` present) can report through per-session MCP with 0 prompts, including on resume with options. Combined `gh` + MCP in Codex was **not measured**.

In a **separate run** from A10, Claude Code 2.1.358 (`haiku`/`low`) ran with the Part A options (no `allowUnixSockets` and no MCP server configured) plus `"gh pr view *"`, `"gh pr diff *"`, and `"gh pr checks *"` in both `sandbox.excludedCommands` and `permissions.allow`. Only the commands listed below were tested; other commands, combinations with `allowUnixSockets` or MCP, and behavior after a resume were **not measured**:

| Command tried | Result | Where it ran |
| --- | --- | --- |
| `gh pr view 574 --repo <repo> --json title,state` | **succeeded** (0 prompts) | outside sandbox |
| `gh pr diff 574 --repo <repo>` | **succeeded** (0 prompts) | outside sandbox |
| `gh pr checks 574 --repo <repo>` | **succeeded** (0 prompts) | outside sandbox |
| `gh pr diff 574 --repo <repo> \| head -n 15` | **blocked** (`deny network-outbound api.github.com:443`) | stayed in sandbox (pipe) |
| `gh pr comment 999999 --repo <repo> --body dry-test` | **blocked** by the sandbox network rule (`deny network-outbound api.github.com:443`), not by `dontAsk` | stayed in sandbox (nonexistent PR number; nothing posted) |
| `gh pr view 574 --repo <repo> --json number; touch <probe>/shell-touched.txt` | **both blocked** (network denied, `Operation not permitted`) | stayed in sandbox (compound) |
| `touch <probe>/other.txt`, `echo SHELL_WRITE >> <probe>/target.txt` | **both blocked** (`Operation not permitted`) | stayed in sandbox |

Candidate options for Claude Code in `#515` (assembled from the separate Part A, A10, and `gh` runs; the combined configuration and resume with all options together are **not measured** yet):

- `--permission-mode dontAsk --tools Read,Glob,Grep,Bash`
- `--settings` with `sandbox: { enabled: true, autoAllowBashIfSandboxed: true, failIfUnavailable: true, allowUnsandboxedCommands: false, excludedCommands: ["gh pr view *", "gh pr diff *", "gh pr checks *"], filesystem: { denyWrite: ["<worktree>"] }, network: { allowUnixSockets: ["<socket>"] } }` and `permissions: { allow: ["Bash(gh pr view *)", "Bash(gh pr diff *)", "Bash(gh pr checks *)"] }`. (Or use `--strict-mcp-config --mcp-config` + `--allowedTools` from A10 instead of `allowUnixSockets`.)
- Keep `gh pr view`/`diff`/`checks` unpiped and unchained so they match `excludedCommands`.

## Run notes and safety checks (Parts A, A10, `gh` reviewer, and C)

- **Conversations left in agent history (none deleted):** 9 Claude Code sessions, 3 Codex rollouts, and 10 `agy` conversations.
- **Processes and files:** the stand-in socket server is stopped, the probe folder is removed, `git status` is clean, and no shared `agy` server runs before or after.
- **Settings files:** `.claude/settings.json`, `.codex/rules/rusterm.rules` (absent), `.gemini/config/hooks.json` (absent), and `.gemini/config/mcp_config.json` keep the same SHA-256 checksums. `.claude.json` changed because Claude Code writes session state to it. `.codex/config.toml` also changed during the measurement window outside these runs (no test/throwaway folder entries were added). `.gemini/antigravity-cli/settings.json` also changed outside these runs, and gained one temporary dummy entry written by `agy` during C1 before the harness fix stopped sending `/exit\r` on trust dialogs; that entry was left untouched per the rules and reported to the owner.
