# `rusterm setup permission`

Issue: [#546](https://github.com/chrischeng-c4/rusterm/issues/546) (part of #538).

## Goal

One command prepares a Mac so that Claude Code, `agy`, and Codex share the same
permission policy: agents run everyday iteration commands without repeated
prompts, and ask first before releasing, publishing, tagging, merging, closing
issues, installing the app, force-pushing, or deleting a remote branch.

Rusterm still never writes approval settings, trust hashes, sign-ins, or bypass
flags when launching an agent ([agent-launch.md](agent-launch.md)). This
command is the one exception, and only a person at a terminal may run it.

## Commands

```sh
rusterm setup permission [--agent claude|agy|codex] [--dry-run] [--json]
rusterm setup permission --check [--agent claude|agy|codex] [--json]
rusterm setup permission --undo [--agent claude|agy|codex] [--json]
```

- Default mode shows the planned changes and known limits for each selected,
  installed agent and asks for confirmation (`[y/N]`) before writing.
- `--check` compares each agent's file against the policy, writes nothing, and
  exits `1` when any entry is missing or any target file cannot be read safely.
- `--dry-run` shows what would change (including with `--undo`), asks nothing,
  and writes nothing.
- `--undo` removes only what this command added. If a modified file has not
  changed since the command wrote it and its backup is intact, the exact
  original bytes are restored. If the user edited the file afterward, only the
  entries recorded in the manifest are removed so newer user rules stay intact.
- There is no `--yes` flag (passing `--yes` is rejected with exit code `2`) and
  no MCP tool.

## Files written

| Agent | File | Format |
| --- | --- | --- |
| Claude Code | `~/.claude/settings.json` | `permissions.allow` and `permissions.ask` (`Bash(...)`) |
| `agy` | `~/.gemini/antigravity-cli/settings.json` | `permissions.allow` and `permissions.ask` (`command(...)`) |
| Codex | `$CODEX_HOME/rules/rusterm.rules` (default `~/.codex/rules/rusterm.rules`) | `prefix_rule(pattern = [...], decision = "allow" \| "prompt")` |

For `--undo`, the command stores a manifest in
`~/.rusterm/setup-permission.json` (or `~/.<channel>/setup-permission.json` for
other channels) and writes a `0600` backup next to each existing file before
replacing it. Codex rules live in a dedicated `rusterm.rules` file so
`default.rules` and `config.toml` are never touched.

## Policy (single source in `src/setup_permission.rs`)

### Allowed while iterating

| Command | Note |
| --- | --- |
| `rusterm` | Overridden by `ask` rules for `rusterm update` and `rusterm upgrade`. |
| `cargo` | Overridden by `ask` rule for `cargo publish`. |
| `git` | Normal `git` including normal `git push`; overridden by `ask` rules below. |
| `gh pr` | Overridden by `ask` rule for `gh pr merge`. |
| `gh issue` | Overridden by `ask` rules for `gh issue close` and `gh issue delete`. |
| `gh run` | Read/watch GitHub Actions runs. |
| `gh search` | Search GitHub. |
| `gh release list`, `gh release view` | Reading releases only. |
| `./scripts/ci-docs.sh`, `./scripts/ci-files.sh`, `./scripts/ci-gate.sh`, `./scripts/ci-names.sh`, `./scripts/check-app.sh`, `./scripts/check-dmg.sh`, `./scripts/release-check.sh`, `./scripts/test-part.sh` | Repository check scripts. |

### Ask first

In all three agents, an `ask` (or Codex `prompt`) rule beats an `allow` rule.

| Category | Commands |
| --- | --- |
| Tags | `git tag`, `git push --tags`, `git push --follow-tags` |
| Releases | `gh release create`, `gh release edit`, `gh release delete`, `gh release upload`, `gh release delete-asset`, `./scripts/draft-release.sh`, `./scripts/package-dmg.sh` |
| Workflows | `gh workflow run` |
| Publishing | `cargo publish` |
| Installing the app | `rusterm update`, `rusterm upgrade`, `./scripts/bundle-app.sh`, `scripts/bundle-app.sh`, `./scripts/create-signing-identity.sh` |
| Merging a pull request | `gh pr merge` |
| Closing or deleting an issue | `gh issue close`, `gh issue delete` |
| Forced push | `git push --force`, `git push --force-with-lease`, `git push --force-if-includes`, `git push -f` |
| Deleting a remote branch | `git push --delete`, `git push -d` |

For Claude Code only, additional glob patterns (`Bash(git push * --force)`,
`Bash(git push * --force *)`, and the same shape for `--force-with-lease`,
`--force-if-includes`, `-f`, `--delete`, `-d`, `--tags`, and `--follow-tags`)
also match flags placed after positional arguments such as
`git push origin main --force`. `agy` and Codex match command prefixes only.

Scripts and bare `ask` rules in Claude Code emit both `Bash(<cmd>)` and
`Bash(<cmd> *)` so invocations with no arguments are also matched.

## Safety rules

- Existing rules in `allow`, `ask`, and `deny` are never removed or weakened.
- Unknown keys in `settings.json` are preserved untouched.
- Sign-ins, trusted folders (#493), and bypass flags are never written.
- A target file that is a symlink, not a regular file, read-only, oversized
  (> 1 MiB), invalid UTF-8, invalid JSON, or has an unexpected schema (for
  example `permissions` not an object, or rule lists containing non-strings) is
  left untouched with a clear error, while the other agents are still processed.
- Writes are atomic: write to a temporary file in the same directory, sync, and
  rename into place.
- An agent whose binary is not found on `PATH` is named and skipped.
- Already-complete files are left untouched on a second run.

## Refusing calls from an agent

Because `rusterm` itself is on the allowed list, write modes (default apply and
`--undo` without `--dry-run`) refuse to run when any of these checks triggers:

1. **No terminal**: either `stdin` or `stdout` is not a TTY.
2. **Environment markers**:
   - Claude Code: `CLAUDECODE`, `CLAUDE_CODE_SESSION_ID`,
     `CLAUDE_CODE_ENTRYPOINT`, `CLAUDE_CODE_EXECPATH`, or `CLAUDE_PID` is set.
   - `agy`: `ANTIGRAVITY_AGENT`, `ANTIGRAVITY_CONVERSATION_ID`,
     `ANTIGRAVITY_TRAJECTORY_ID`, `ANTIGRAVITY_ROOT_CONVERSATION_ID`,
     `ANTIGRAVITY_AGENTAPI_EXE`, `ANTIGRAVITY_CSRF_TOKEN`, or
     `ANTIGRAVITY_LS_ADDRESS` is set.
   - Codex: `CODEX_THREAD_ID`, `CODEX_SANDBOX`,
     `CODEX_SANDBOX_NETWORK_DISABLED`, or `CODEX_CI` is set.
3. **Ancestor processes**: walking up to 32 parent processes with
   `/bin/ps -ww -o ppid=,command= -p <pid>` finds `claude`, `agy`,
   `antigravity`, or `codex` (including as the script argument of `node`).
4. **Rusterm tab program**: when `RUSTERM_SESSION_ID` belongs to the calling
   control socket and `tab.status` reports `program` as `claude`, `agy`, or
   `codex`.

Read-only modes (`--check` and `--dry-run`) write nothing and may run without
a terminal.

### How reliable is this detection?

- **Confirmed live**: Claude Code and `agy` environment variable names were
  observed directly in live sessions. Parent process walking matches how
  `rusterm update` checks callers (`src/update_cli.rs`).
- **Not confirmed live**: Codex child-shell environment variables were taken
  from Codex documentation and source conventions rather than a signed-in Codex
  session on this Mac. Ancestor process detection and `tab.status` still catch
  Codex when run directly under `codex`.
- **Cannot be detected reliably**: an agent that clears its environment and
  launches the command detached from its process tree (for example through
  `rusterm tab open --cmd` or `rusterm tty`, which spawn under `rustermd`), or
  an agent running under a renamed executable name. The command checks are a
  guardrail against accidental self-modification, not a security boundary.

## Known limits (printed in command output)

- An allowed command of Codex runs outside of its sandbox.
- `agy` and Codex compare the start of a command, so `git push origin x --force` is not caught.
- `rusterm tty` and `rusterm tab open --cmd` can start any program, so an allowed `rusterm` goes around the list. They stay allowed in the first version; the output says so.
- The rules guard against mistakes. They are not a security boundary.
- Tabs of `agy` and Codex have to be started again.

## Verification status

- **Codex (`codex execpolicy check`)**: verifies the actual generated
  `rusterm.rules` file against allow and prompt cases, including confirming that
  `prompt` overrides `allow` and documenting that trailing `--force` is not
  caught by prefix matching.
- **Claude Code (`claude --settings`)**: verifies JSON schema acceptance in a
  temporary `HOME` with no warnings. Runtime rule matching against live tool
  prompts requires a signed-in session and is not proven automatically.
- **`agy` (`agy --settings`)**: verifies JSON schema acceptance in a temporary
  `HOME` with no parse error. Runtime rule matching against live tool prompts
  requires a signed-in session and is not proven automatically.
- Tests never touch the real home directory or real agent settings
  ([test-homes.md](test-homes.md)).
