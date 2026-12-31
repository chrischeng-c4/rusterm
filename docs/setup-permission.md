# `rusterm setup permission`

Issue: [#546](https://github.com/chrischeng-c4/rusterm/issues/546) (part of #538).

## Goal

One command prepares a Mac so that Claude Code, `agy`, and Codex share the same
permission policy: agents run everyday iteration commands without repeated
prompts, and ask first before releasing, publishing, tagging, merging, closing
issues, installing the app, force-pushing, mirroring, pruning, or deleting a
remote branch.

Rusterm still never writes approval settings, trust hashes, sign-ins, or bypass
flags when launching an agent ([agent-launch.md](agent-launch.md)). This
command is the one exception, and only a person at a terminal may run it.

## Commands

```sh
rusterm setup permission [--agent claude|agy|codex] [--dry-run] [--json]
rusterm setup permission --check [--agent claude|agy|codex] [--json]
rusterm setup permission --undo [--agent claude|agy|codex] [--dry-run] [--json]
```

- Default mode shows the planned changes and known limits for each selected,
  installed agent and asks for confirmation (`[y/N]`) before writing.
- `--check` compares each agent's file against the policy, writes nothing, and
  exits `1` when any entry is missing or any target file cannot be read safely.
- `--dry-run` shows what would change (including with `--undo`), asks nothing,
  and writes nothing.
- `--undo` removes only the rules that Rusterm added and that are still in the
  file. It **never** writes a backup back over a file. It deletes a file only if
  Rusterm created it and nothing except Rusterm's own text remains. Any backup
  created before apply stays on disk for the user, and `--undo` prints its path.
- In `--json` write modes (default apply and `--undo`), the planned preview and
  known limits are printed to `stderr` before the `[y/N]` prompt so `stdout`
  remains valid JSON for the final result.
- Re-running setup after removing a previously added rule merges into the
  existing manifest entry so `--undo` still knows every entry Rusterm added.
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
replacing it. Backups are never automatically restored over user files and stay
on disk until the user removes them. Codex rules live in a dedicated
`rusterm.rules` file so `default.rules` and `config.toml` are never touched.

## Policy (single source in `src/setup_permission.rs`)

### Allowed while iterating

| Command | Note |
| --- | --- |
| `rusterm` | Overridden by `ask` rules for `rusterm update` and `rusterm upgrade`. |
| `cargo` | All Cargo subcommands except `cargo publish` (and `cargo +* publish` in Claude Code). |
| `git` | Normal `git` including normal `git push`; overridden by `ask` rules below. |
| `gh pr` | Overridden by `ask` rules for `gh pr merge` and `gh pr close`. |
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
| Publishing | `cargo publish` (plus Claude Code glob `cargo +* publish`) |
| Installing the app | `rusterm update`, `rusterm upgrade`, `./scripts/bundle-app.sh`, `scripts/bundle-app.sh`, `./scripts/create-signing-identity.sh` |
| Merging or closing a pull request | `gh pr merge`, `gh pr close` |
| Closing or deleting an issue | `gh issue close`, `gh issue delete` |
| Forced push, mirror, prune | `git push --mirror`, `git push --prune`, `git push --force`, `git push --force-with-lease`, `git push --force-if-includes`, `git push -f` (plus Claude Code globs for `--force-with-lease=*`) |
| Deleting a remote branch | `git push --delete`, `git push -d` |
| Local destructive cleanup | `git reset --hard`, `git clean` (including `git clean -n`), `git branch -D`, `git branch --delete --force`, `git branch --force --delete`, `git stash clear` |

For Claude Code only, additional glob patterns (`Bash(git push * --force)`,
`Bash(git push * --force *)`, and the same shape for `--force-with-lease`,
`--force-with-lease=*`, `--force-if-includes`, `-f`, `--mirror`, `--prune`,
`--delete`, `-d`, `--tags`, `--follow-tags`, `refs/tags/*`, `tag *`,
`cargo +* publish`, `git reset * --hard`, `git branch * -D`,
`git branch * --delete * --force`, and `git branch * --force * --delete`)
also match flags or refspecs placed after positional arguments such as
`git push origin main --force`.

Because `agy` and Codex compare command prefixes only, we do not enumerate
open-ended forms for them: trailing flags (`git push origin x --force`,
`git reset origin/main --hard`, `git branch topic --delete --force`),
single-tag pushes (`git push origin refs/tags/...`, `git push origin tag ...`),
`git push --force-with-lease=<value>`, and `cargo +<toolchain> publish` are
documented as known limits in both this doc and the command output.

Out of scope (left as-is by owner decision): `cargo yank`, `rusterm tab close`,
`git worktree remove --force`, and `git restore .`.

## Safety rules

- Existing rules in `allow`, `ask`, and `deny` are never removed or weakened.
- Unknown keys in `settings.json` are preserved untouched.
- Sign-ins, trusted folders (#493), and bypass flags are never written.
- A target file or parent directory beneath its recorded base directory (`HOME`
  or `CODEX_HOME`) that is a symlink is refused. On `--undo`, the parents of
  the stored path are checked against the stored base directory in the same way
  as apply; if the path is not beneath that base directory, `--undo` refuses to
  touch it.
- Hard-linked files (`nlink > 1`), non-regular files, read-only files,
  oversized files (> 1 MiB, checked for both input and resulting output),
  invalid UTF-8, invalid JSON (including JSON with comments), or unexpected JSON
  schema (`permissions` not an object, or `allow`/`ask`/`deny` containing
  non-strings) are left untouched with a clear error, while the other agents are
  still processed.
- Codex `--undo` removes only Rusterm's own recorded lines (and the managed
  header when Rusterm added it and no Rusterm-managed lines remain) and does
  **not** require `codex` or call `codex execpolicy check`. It deletes the file
  only if Rusterm created it and nothing else remains in it.
- Codex apply validates the file using the installed `codex` binary itself
  (`codex execpolicy check --rules <file> -- true` with an isolated temporary
  `HOME` and `CODEX_HOME`), for both the existing file (if present) and the
  candidate output file (before writing). If `codex` rejects a file or cannot
  be asked, the file is left untouched and an error is reported.
- Switching `CODEX_HOME` and running setup again keeps separate manifest entries
  (one entry per file path) so earlier paths remain undoable.
- Before every write or delete — including the manifest file itself — the
  command re-reads the file and compares existence, device, inode, mode, and
  SHA-256 checksum against what was planned. If anything differs, it stops for
  that file and says so.
- On apply, the manifest entry is saved **before** the settings file is written.
  If writing the settings file fails right after, the command attempts to
  restore the previous manifest entry so it does not claim rules that were never
  added. If a crash leaves a stale entry anyway, `--undo` with nothing to remove
  clears that entry so rules the user adds later are never removed.
- Writes are atomic (temp file in the same directory, sync, preserve current
  Unix permission bits `0o777`, rename). Special permission bits, ACLs, and
  extended attributes are not copied on rename. JSON object key order is
  normalized when a JSON file is rewritten; rule array order is preserved.
- Codex `--undo` preserves existing line endings (CRLF/LF and missing trailing
  newline) and removes the managed header line when this command added it and no
  Rusterm-managed rules remain. It needs no check by `codex`.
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
- `agy` and Codex compare the start of a command, so trailing flags (`git push origin x --force`), single-tag pushes (`refs/tags/...`, `tag ...`), `--force-with-lease=<value>`, and `cargo +<toolchain> publish` are not caught there.
- `rusterm tty` and `rusterm tab open --cmd` can start any program, so an allowed `rusterm` goes around the list. They stay allowed in the first version; the output says so.
- After a crash between saving the manifest and writing the settings file, a rule that the user adds alone with the same text before the first `--undo` is taken for a rule of Rusterm.
- The rules guard against mistakes. They are not a security boundary.
- Tabs of `agy` and Codex have to be started again.

## Verification status

- **Codex (`codex execpolicy check`)**: verifies the actual generated
  `rusterm.rules` file against every policy entry plus precedence and
  prefix-matching spot checks (confirming `prompt` overrides `allow`,
  confirming narrowed `gh run cancel` has no matching rule, and confirming
  trailing `--force` is not caught by prefix matching).
- **Claude Code (`claude --settings`)**: offline load-and-parse check in a
  temporary `HOME` (with a positive check confirming the CLI reaches
  `"Not logged in"` with no skipped/invalid warnings, and a negative control
  confirming invalid entries are flagged). This test does **not** prove any
  decision when `allow` and `ask` both match.
- **`agy` (`agy --settings`)**: offline load-and-parse check in a temporary
  `HOME` (with a positive check confirming the CLI reaches
  `"authentication required"` with no settings error, and a negative control
  confirming invalid entries are rejected). This test does **not** prove any
  decision when `allow` and `ask` both match.
- Tests never touch the real home directory or real agent settings
  ([test-homes.md](test-homes.md)), and never call external models.
