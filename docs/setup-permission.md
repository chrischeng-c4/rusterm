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
  changed since the command wrote it and both the backup file and its recorded
  SHA-256 checksum match, the exact original bytes are restored. If the backup
  is missing, fails verification, or the user edited the file afterward, only
  the entries recorded in the manifest are removed (with a warning if a backup
  was rejected) so newer user rules stay intact.
- In `--json` write modes (default apply and `--undo`), the planned preview and
  known limits are printed to `stderr` before the `[y/N]` prompt so `stdout`
  remains valid JSON for the final result.
- Re-running setup after removing a previously added rule merges into the
  existing manifest entry (clearing the old backup reference so `--undo`
  removes all accumulated Rusterm entries without overwriting intermediate user
  edits).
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
| `cargo` | All Cargo subcommands except `cargo publish` (and `cargo +* publish` in Claude Code; `+stable`, `+beta`, `+nightly` in `agy` and Codex). |
| `git` | Normal `git` including normal `git push`; overridden by `ask` rules below. |
| `gh pr` | Overridden by `ask` rule for `gh pr merge`. |
| `gh issue` | Overridden by `ask` rules for `gh issue close` and `gh issue delete`. |
| `gh run view`, `gh run list`, `gh run watch` | Read/watch GitHub Actions runs only (`cancel`, `delete`, `rerun` are not allowed). |
| `gh search` | Search GitHub. |
| `gh release list`, `gh release view` | Reading releases only. |
| `./scripts/ci-docs.sh`, `./scripts/ci-files.sh`, `./scripts/ci-gate.sh`, `./scripts/ci-names.sh`, `./scripts/check-app.sh`, `./scripts/check-dmg.sh`, `./scripts/release-check.sh`, `./scripts/test-part.sh` | Repository check scripts. Note: these rules are stored globally and match the same relative path in any repository. |

### Ask first

In all three agents, an `ask` (or Codex `prompt`) rule beats an `allow` rule.

| Category | Commands |
| --- | --- |
| Tags | `git tag`, `git push --tags`, `git push --follow-tags` (plus Claude Code globs for `refs/tags/*` and `tag *`) |
| Releases | `gh release create`, `gh release edit`, `gh release delete`, `gh release upload`, `gh release delete-asset`, `./scripts/draft-release.sh`, `./scripts/package-dmg.sh` |
| Workflows | `gh workflow run` |
| Publishing | `cargo publish`, `cargo +stable publish`, `cargo +beta publish`, `cargo +nightly publish` (plus Claude Code glob `cargo +* publish`) |
| Installing the app | `rusterm update`, `rusterm upgrade`, `./scripts/bundle-app.sh`, `scripts/bundle-app.sh`, `./scripts/create-signing-identity.sh` |
| Merging a pull request | `gh pr merge` |
| Closing or deleting an issue | `gh issue close`, `gh issue delete` |
| Forced push, mirror, prune | `git push --mirror`, `git push --prune`, `git push --force`, `git push --force-with-lease`, `git push --force-if-includes`, `git push -f` (plus Claude Code globs for `--force-with-lease=*`) |
| Deleting a remote branch | `git push --delete`, `git push -d` |

For Claude Code only, additional glob patterns (`Bash(git push * --force)`,
`Bash(git push * --force *)`, and the same shape for `--force-with-lease`,
`--force-with-lease=*`, `--force-if-includes`, `-f`, `--mirror`, `--prune`,
`--delete`, `-d`, `--tags`, `--follow-tags`, `refs/tags/*`, `tag *`, and
`cargo +* publish`) also match flags or refspecs placed after positional
arguments such as `git push origin main --force`. `agy` and Codex match command
prefixes only, so they cannot catch trailing flags, `git push <remote> refs/tags/<tag>`,
`git push <remote> tag <tag>`, `git push --force-with-lease=<ref>`, or arbitrary
custom `cargo +<toolchain> publish`.

Out of scope until the owner decides: local clean-up commands (`git branch -D`,
`git worktree remove --force`, `git stash clear`, `git restore .`), `cargo yank`,
`gh pr close`, and `rusterm tab close --force`.

Scripts and bare `ask` rules in Claude Code emit both `Bash(<cmd>)` and
`Bash(<cmd> *)` so invocations with no arguments are also matched.

## Safety rules

- Existing rules in `allow`, `ask`, and `deny` are never removed or weakened.
- Unknown keys in `settings.json` are preserved untouched.
- Sign-ins, trusted folders (#493), and bypass flags are never written.
- A target file or parent directory beneath `HOME` / `CODEX_HOME` that is a
  symlink, or a target file that is hard-linked (`nlink > 1`), not a regular
  file, read-only, oversized (> 1 MiB, checked for both input and resulting
  output), invalid UTF-8, invalid JSON (including JSON with comments), has an
  unexpected JSON schema (`permissions` not an object, or `allow`/`ask`/`deny`
  containing non-strings), or contains malformed Codex `.rules` syntax
  (unclosed quotes, unbalanced delimiters, or incomplete statements) is left
  untouched with a clear error, while the other agents are still processed.
- Before writing or removing any file after confirmation, the command re-reads
  the path and verifies device, inode, existence, and SHA-256 checksum match
  what was shown; concurrent modifications cause that file to be skipped.
- The manifest directory is verified writable before any config file is
  modified. The manifest is saved after each agent file; if saving fails, that
  agent's file is rolled back so config and manifest stay consistent.
- Writes are atomic (temp file in the same directory, sync, preserve Unix
  permission bits `0o777`, rename). Special permission bits, ACLs, and extended
  attributes are not copied on rename. JSON object key order is normalized when
  a JSON file is rewritten; rule array order is preserved.
- Codex surgical `--undo` preserves existing line endings (CRLF/LF and missing
  trailing newline) and removes the managed header line when this command added
  it.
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
  `rusterm.rules` file against every policy entry plus precedence and
  prefix-matching spot checks (confirming `prompt` overrides `allow` and
  confirming trailing `--force` is not caught by prefix matching).
- **Claude Code (`claude --settings`)**: offline load-and-parse check in a
  temporary `HOME` (with a positive check confirming the CLI reaches
  `"Not logged in"` with no skipped/invalid warnings, and a negative control
  confirming invalid entries are flagged). Does **not** prove runtime rule
  matching or `ask`-beats-`allow` evaluation in a signed-in session.
- **`agy` (`agy --settings`)**: offline load-and-parse check in a temporary
  `HOME` (with a positive check confirming the CLI reaches
  `"authentication required"` with no settings error, and a negative control
  confirming invalid entries are rejected). Does **not** prove runtime rule
  matching or `ask`-beats-`allow` evaluation in a signed-in session.
- Tests never touch the real home directory or real agent settings
  ([test-homes.md](test-homes.md)), and never call external models.
