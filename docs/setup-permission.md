# `rusterm setup permission`

Issues: [#578](https://github.com/chrischeng-c4/rusterm/issues/578) (part of #517), [#546](https://github.com/chrischeng-c4/rusterm/issues/546) (part of #538).

## Goal

One command prepares a Mac so that Claude Code, `agy`, and Codex allow what an
agent needs while iterating, and nothing that can start an arbitrary program or
escape Codex's sandbox. A person can read in plain words what each agent does
without asking, what asks first, which own rules allow more, and can bring an
old #546 policy up to date.

Rusterm still never writes approval settings, trust hashes, sign-ins, or bypass
flags when launching an agent ([agent-launch.md](agent-launch.md)). This
command is the one exception, and only a person at a terminal may run it.

## Commands

```sh
rusterm setup permission [--agent claude|agy|codex] [--dry-run] [--json]
rusterm setup permission --check [--agent claude|agy|codex] [--verbose] [--json]
rusterm setup permission --undo [--agent claude|agy|codex] [--dry-run] [--json]
```

- Default mode shows planned additions, removals (when upgrading from an older
  policy version), and known limits for each selected, installed agent, and asks
  for confirmation (`[y/N]`) once before writing.
- `--check` compares each agent's file against the current policy, writes
  nothing, and exits `1` when any entry is missing, when old Rusterm-added
  rules remain, or when a target file cannot be read safely. It prints three
  plain-word sections per agent (**without asking**, **asks first**, and **own
  rules that allow more**, derived from the same `POLICY` list as the rules).
  By default, only the count of wider own rules is printed because user rules
  can hold private paths; `--verbose` and `--json` print the rule strings.
  Own wider rules do **not** change the exit code.
- `--dry-run` shows what would change (including with `--undo`), asks nothing,
  and writes nothing.
- `--undo` removes only the rules that Rusterm added and that are still in the
  file. It **never** writes a backup back over a file. It deletes a file only if
  Rusterm created it and nothing except Rusterm's own text remains. Any backup
  created before apply stays on disk for the user, and `--undo` prints its path.
- In `--json` write modes (default apply and `--undo`), the planned preview and
  known limits are printed to `stderr` before the `[y/N]` prompt so `stdout`
  remains valid JSON for the final result.
- There is no `--yes` flag (passing `--yes` is rejected with exit code `2`) and
  no MCP tool.

## Files written

| Agent | File | Format |
| --- | --- | --- |
| Claude Code | `~/.claude/settings.json` | `permissions.allow` and `permissions.ask` (`Bash(...)`) |
| `agy` | `~/.gemini/antigravity-cli/settings.json` | `permissions.allow` and `permissions.ask` (`command(...)`) |
| Codex | `$CODEX_HOME/rules/rusterm.rules` (default `~/.codex/rules/rusterm.rules`) | `prefix_rule(pattern = [...], decision = "allow" \| "prompt")` |

For upgrades and `--undo`, the command stores a versioned manifest in
`~/.rusterm/setup-permission.json` (or `~/.<channel>/setup-permission.json` for
other channels; current `version` is `2`, and a missing `version` is the #546
version `1` format) and writes a `0600` backup next to each existing file before
replacing it. Backups are never automatically restored over user files and stay
on disk until the user removes them. Codex rules live in a dedicated
`rusterm.rules` file so `default.rules` and `config.toml` are never touched.

## Policy by what can be lost (single source in `src/setup_permission.rs`)

No entry allows an interpreter, shell, `xargs`, `find`, `env`, `exec`, `sudo`,
or `eval`, and no entry allows the whole of `rusterm`, `git`, or `gh`.

| Group | Entries | Why |
| --- | --- | --- |
| **Allowed, all agents** | `rusterm`: `msg`, `ask`, `help`, `inside`, `agent models`, `tab list`, `tab status`, `tab read`, `tab wait`, `ws list`, `ws discover`, `profile current`. `gh`: `pr view`, `pr list`, `pr diff`, `pr checks`, `pr status`; `issue view`, `issue list`, `issue status`; `run view`, `run list`, `run watch`; `search`; `release list`, `release view`; `repo view` | Read-only or queued coordination commands; in Codex these cannot work inside the read-only sandbox and do not write user files or run arbitrary commands. |
| **Allowed, Claude Code and `agy` only (not Codex)** | `git`: `status`, `diff`, `log`, `show`, `rev-parse`, `ls-files`, `ls-tree`, `blame`, `merge-base`, `describe`, `cat-file`, `shortlog`, `branch --show-current`, `worktree list`, `remote -v`, `add`, `commit`, `fetch`, normal `push`. `gh`: `pr create`, `pr edit`, `pr comment`, `pr ready`; `issue comment`, `issue create`, `issue edit`. Repository check scripts: `./scripts/ci-docs.sh`, `./scripts/ci-files.sh`, `./scripts/ci-gate.sh`, `./scripts/ci-names.sh`, `./scripts/check-app.sh`, `./scripts/check-dmg.sh`, `./scripts/release-check.sh`, `./scripts/test-part.sh`. `cargo` (except `publish`) | In Codex, an allowed command runs **outside** its sandbox, so allowing `git`, `cargo`, scripts, or `gh` writes would break read-only Codex reviewers (#515). Reading with `git` already works inside Codex's sandbox. |
| **Allowed, Claude Code only** | `rusterm wt new`, `rusterm tab open` (without `--cmd`), `git grep`, `git ls-remote` | `agy` and Codex compare only command prefixes, so they cannot catch `--cmd` on `tab open`, `-O`/`--open-files-in-pager` on `git grep`, or `--upload-pack` on `git ls-remote`. |
| **Ask first, all agents** | `rusterm tty`, `rusterm tab send`, `rusterm setup`, `rusterm update`, `rusterm upgrade`; `gh api`, `gh pr merge`, `gh pr close`, `gh issue close`, `gh issue delete`, `gh release create`/`edit`/`delete`/`upload`/`delete-asset`, `gh workflow run`; `cargo publish`; `git tag`, `git push --tags`/`--follow-tags`/`--mirror`/`--prune`/`--force`/`--force-with-lease`/`--force-if-includes`/`-f`/`--delete`/`-d`, `git reset --hard`, `git clean`, `git branch -D`/`--delete --force`/`--force --delete`, `git stash clear`; `./scripts/draft-release.sh`, `./scripts/package-dmg.sh`, `./scripts/bundle-app.sh`, `scripts/bundle-app.sh`, `./scripts/create-signing-identity.sh` | "Ask" (or Codex `prompt`) beats "allow" in all three agents. Keeping `git` and `gh` ask rules protects users who also have wider own rules. |
| **Ask first, `agy` and Codex only** | `rusterm tab open` (whole command) | Prefix matching cannot see `--cmd` placed after other flags. |
| **Ask first, Claude Code only** | `rusterm tab open` with `--cmd` or `--cmd=*` in any place; `git grep` with `-O`/`--open-files-in-pager`/`--textconv`; `git diff`/`log`/`show` with `--output`/`--ext-diff`/`--textconv`; `git ls-remote`/`fetch` with `--upload-pack`; `git push` with `--exec`/`--receive-pack`; `git cat-file` with `--textconv`/`--filters`; plus trailing-flag globs for force push, tags, `cargo +* publish`, `git reset * --hard`, and `git branch * -D` / `--delete * --force` | Claude Code glob rules can match flags placed after positional arguments or with `=`. |
| **Left out on purpose** | `git checkout`, `switch`, `restore`, `rebase`, `merge`, `pull`, `config`, `remote add`, `worktree add`/`remove`, `branch` with a name; `rusterm tab close`, `tab rename`, `ws create`, `restart`; `gh run cancel`/`delete`/`rerun`; and all other subcommands | Agents decide by their own default rules. (For `cargo`, Claude Code and `agy` allow all subcommands except `publish`, including `yank`; Codex has no `cargo` allow rule.) |

### Dangerous-flag audit for `git` reading commands

Checked against `git <cmd> -h` and `man` pages:

| Command | Dangerous flags | Claude Code | `agy` | Codex |
| --- | --- | --- | --- | --- |
| `git grep` | `-O` / `--open-files-in-pager` (runs arbitrary pager), `--textconv` | Allowed, ask rules for `-O`/`--open-files-in-pager`/`--textconv` | **Left out** (prefix match cannot catch `-O`; `agy` searches files inside the sandbox) | Not allowed |
| `git ls-remote` | `--upload-pack` (runs arbitrary remote helper) | Allowed, ask rules for `--upload-pack` | **Left out** (prefix match cannot catch `--upload-pack`) | Not allowed |
| `git diff`, `git log`, `git show` | `--output` (writes any file), `--ext-diff`, `--textconv` | Allowed, ask rules for all three flags (leading, trailing, and `=`) | Allowed (core review commands; prefix limit documented) | Not allowed |
| `git fetch` | `--upload-pack` | Allowed, ask rules for `--upload-pack` | Allowed (explicitly in policy; prefix limit documented) | Not allowed |
| `git push` | `--exec`, `--receive-pack` (plus force/tag/mirror/prune/delete) | Allowed, ask rules for all | Allowed (prefix limit documented) | Not allowed |
| `git cat-file` | `--textconv`, `--filters` | Allowed, ask rules for both | Allowed (prefix limit documented) | Not allowed |
| `git remote -v` | `git remote -v update` (prefix match!) | Allowed as exact `Bash(git remote -v)` only (no ` *`) | Allowed (`command(git remote -v)` prefix-matches `update`; limit documented) | Not allowed |
| `git branch --show-current` | None (rejects mixing with `-D`) | Allowed as exact `Bash(git branch --show-current)` only (no ` *`) | Allowed | Not allowed |

## How each agent handles joined commands, redirects, and wrappers

- **Claude Code:** splits plain joined commands (`&&`, `||`, `;`, `|`). Each
  segment is checked against `ask` and `allow` (`ask` wins across segments).
  Redirects, full paths (`/usr/bin/git status`), and wrappers (`env git status`)
  do not match `Bash(...)` rules.
- **Codex:** splits only plain words joined with `&&`, `||`, `;`, or `|`. A
  redirect (`>`), variable, or loop makes the whole line one command that
  matches no rule.
- **`agy`:** compares the command prefix (`command(<prefix>)`). Joined commands,
  redirects, full paths, and wrappers do not match.

Keep `rusterm`, `gh`, and `git push` as standalone commands without pipes,
redirects, or a leading `cd` when the tab is already in the right folder.

## Bringing an old #546 list up to date

The manifest (`~/.rusterm/setup-permission.json`) records `version` (`2` for
#578; a missing `version` means #546 version `1`).

1. Run `rusterm setup permission --check` (read-only) to see what is missing,
   what old Rusterm-added rules would be removed, and how many own rules allow
   more than the policy.
2. Run `rusterm setup permission` once in a terminal. It shows both additions
   and removals, asks once, creates a `0600` backup for each existing file, and:
   - removes **only** old entries that the manifest says Rusterm added and that
     are no longer in the policy;
   - keeps every user-owned rule untouched — including a rule with the same text
     as an old #546 rule if it was already there before the first run, rules
     added later, and all user `ask` and `deny` entries;
   - ignores (without error) any old rule the user already removed, and drops
     it from the manifest so `--undo` never brings it back.
3. Running `rusterm setup permission` a second time makes no changes.
4. Running `rusterm setup permission --undo` afterward removes all remaining
   Rusterm-added rules and returns files to the state from before the first run
   (as far as the user changed nothing).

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
- Codex apply validates both the existing file (if present) and the candidate
  output file (after both removals and additions) using `codex execpolicy check`
  in an isolated temporary `HOME` and `CODEX_HOME`. Codex `--undo` does **not**
  require `codex`.
- Switching `CODEX_HOME` and running setup again keeps separate manifest entries
  (one entry per file path) so earlier paths remain undoable.
- Before every write or delete — including the manifest file itself — the
  command re-reads the file and compares existence, device, inode, mode, and
  SHA-256 checksum against what was planned.
- Write-ahead manifest save happens before changing each settings file; if
  writing the settings file fails right after, the previous manifest entry and
  version are restored. When writing one file fails, the other files and their
  manifest entries stay consistent.
- Writes are atomic (temp file in the same directory, sync, preserve Unix mode
  `0o777`, rename).
- An agent whose binary is not found on `PATH` is named and skipped.
- Already-complete files are left untouched on a second run.

## Refusing calls from an agent

Write modes (default apply and `--undo` without `--dry-run`) refuse to run
when any of these checks triggers:

1. **No terminal**: either `stdin` or `stdout` is not a TTY.
2. **Environment markers** for Claude Code, `agy`, or Codex (see
   `CLAUDE_ENV_VARS`, `AGY_ENV_VARS`, `CODEX_ENV_VARS` in
   `src/setup_permission.rs`).
3. **Ancestor processes**: walking up to 32 parent processes via
   `/bin/ps -ww -o ppid=,command= -p <pid>` finds `claude`, `agy`,
   `antigravity`, or `codex` (including as the script argument of `node`).
4. **Rusterm tab program**: when `RUSTERM_SESSION_ID` belongs to the calling
   control socket and `tab.status` reports `program` as `claude`, `agy`, or
   `codex`.

Read-only modes (`--check` and `--dry-run`) write nothing and may run without
a terminal.

## Known limits (printed in command output)

- An allowed command of Codex runs outside of its sandbox; Codex therefore
  allows only safe `rusterm` commands and read-only `gh` commands (no `git`,
  `cargo`, scripts, or `gh` writes).
- `agy` compares only the start of a command, so trailing flags (`git push
  origin x --force`), single-tag pushes (`refs/tags/...`, `tag ...`),
  `--force-with-lease=<value>`, `cargo +<toolchain> publish`, `git diff`/`log`/
  `show` `--output` and `--ext-diff`, `git fetch --upload-pack`, `git push
  --exec`/`--receive-pack`, and `git remote -v update` are not caught there.
- Joined commands with redirects, full paths, or wrappers like `env git ...` do
  not match rules; keep `rusterm`, `gh`, and `git push` as plain standalone
  commands.
- The rules guard against mistakes. They are not a security boundary.
- Tabs of `agy` and Codex have to be started again.

## Verification status

- **Codex (`codex execpolicy check`):** verifies every Codex policy entry plus
  the 70 single-command rows of the command table directly with the installed
  `codex` binary (when present on `PATH`; the test prints a notice when
  `codex` is absent). The 3 compound/redirect rows (`&&` × 2, `>` × 1) are split
  by the local model of Codex's documented rule matcher, with each plain
  segment evaluated by `codex execpolicy check` (not Codex's own shell
  splitter).
- **Claude Code and `agy` command table:** checked in `tests/setup_permission.rs`
  against a local model of their **documented matching rules**. That table test
  is **not** Claude Code's or `agy`'s own runtime answer.
- **Claude Code (`claude --settings`) and `agy` (`agy --settings`):** offline
  load-and-parse checks in a temporary `HOME` (with negative controls verifying
  invalid entries are flagged). These do **not** prove runtime precedence when
  `allow` and `ask` both match.
- Tests never touch the real home directory or real agent settings
  ([test-homes.md](test-homes.md)), and never call external models.
