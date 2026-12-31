# Agent model and effort catalog

Issue: [#516](https://github.com/chrischeng-c4/rusterm/issues/516) (part of [#517](https://github.com/chrischeng-c4/rusterm/issues/517)). Code: `src/agent_catalog.rs`.

Rusterm queries each interactive agent for its available models and reasoning effort levels, caches the last successful answer per agent for offline use, and validates `(agent, model, effort)` selections without hardcoding compatibility tables.

## Sources

| Agent | How the list is read | Parsing |
| --- | --- | --- |
| `agy` | `agy models` (tab-separated) | Every model row must contain a tab (`\t`) and a valid ID. Names include effort (for example `gemini-helium-high`). Rusterm splits on the final `-` when the suffix is a known effort level (`low`, `medium`, `high`, `xhigh`, `max`). Names that do not split are kept as-is with unknown supported efforts (`efforts_known: false`). |
| `codex` | `codex debug models` (JSON) | Reads `models[].slug`, `display_name`, `supported_reasoning_levels[].effort`, `default_reasoning_level`, and `visibility`. Entries with `visibility: "hide"` are omitted from default listings but remain recognized when explicitly requested. Missing, extra, or differently typed fields are ignored without crashing; wrong-typed or all-invalid effort arrays are marked unknown (`efforts_known: false`), not none. |
| `claude` | Built-in small list | Claude Code has no list command. Rusterm keeps a small built-in list of aliases (`fable`, `opus`, `sonnet`, `haiku`) with the five levels in `src/effort.rs`. Any other full model name is allowed and marked `not verified`. |

Only `claude` has a built-in list.

## Query safety and environment

- Queries run off the UI thread with a timeout (10 s) and an output size cap (1 MiB stdout, 16 KiB stderr).
- Each query runs in its own process group. On timeout, overflow, or wait error, Rusterm sends `SIGKILL` to the whole process group and bounds pipe reads so lingering child processes cannot hang the caller.
- Concurrent queries for the same agent deduplicate into a single subprocess run.
- External output is untrusted: control characters, empty or `-`-prefixed IDs, whitespace in IDs, and overlong names/display names are rejected or stripped. Display names and program error text are also cleaned of control characters on read and display. Model and effort counts are capped.
- Subprocesses look up executables via the existing `PATH` rules and strip tab/session variables (`RUSTERM_*`, such as `RUSTERM_SESSION_ID`).

## Cache and offline behavior

- Each agent has its own cache file in the channel data folder: `agent-catalog-<agent>.json` (for example `agent-catalog-agy.json` and `agent-catalog-codex.json`). Concurrent refreshes of different agents never overwrite each other.
- Each file stores the UTC timestamp (`fetched_at`), the resolved program path and modification time, `CODEX_HOME` (for Codex), and the parsed models.
- Writes are atomic (`temp` + `rename` + `sync_all`) with mode `0600`.
- A corrupt or unreadable cache file is treated as missing so startup is never blocked.
- Freshness TTL is **24 hours**. A cache entry is also treated as stale when `fetched_at` is in the future, when the resolved program path or modification time changes, or (for Codex) when `CODEX_HOME` changes.
- A tab with a different `PATH` can resolve a different version of the agent; the path and modification time check refreshes the cache when that happens.
- If a query fails (offline, timeout, missing binary, invalid output, empty list, or size limit), Rusterm keeps the existing cache file untouched and falls back to it with a warning containing the cache date (`YYYY-MM-DD`). If no cache exists, it emits an unavailable warning.

## Validation rules

One rule applies to every agent and effort:

- Unknown agent names and empty/`-`-prefixed/control-character model names are rejected before launch.
- Effort syntax is checked before querying: `claude` and `agy` accept only the five words (`low`, `medium`, `high`, `xhigh`, `max`, naming all five on error); `codex` accepts lowercase ASCII letters only so `-c model_reasoning_effort=<level>` cannot be parsed as a number or other TOML.
- Without `--effort`, there is nothing to compare: only the model name syntax is checked and no agent program is invoked.
- An effort is refused **only** when a **fresh** list (live or younger than 24 h and matching program metadata) knows the model with `efforts_known: true` and does not include the requested effort. The refusal names the program that was asked and lists the supported efforts.
- A stale list, no list, an unlisted model, unknown supported efforts, or an effort without a model is allowed with a `not verified` warning.
- For `codex`, `--effort <level>` translates to `-c model_reasoning_effort=<level>`.
- Rusterm never silently swaps an agent, model, or effort.

## CLI inspection

```sh
rusterm agent models [--agent claude|agy|codex] [--refresh] [--json]
```

Prints each agent's source (`builtin`, `live`, `cache`, or `unavailable`), cache date, staleness, warnings, and visible models with their supported efforts. Hidden `codex` models are excluded from this display.

## Codex `persistent` measurement

Measured with real Codex `0.180.0` (`codex --no-daemon -c model_reasoning_effort=persistent`, 2026-12-31, `tests/msg_queue_real_agents.rs`, passed in 102 s):

- Starts and becomes ready like any other level. A 700-word story took 76 s; the turn then ended by itself and reported `done` and `idle` (it does not keep the tab busy after finishing).
- Two messages sent while working were `queued` within 10 ms without interrupting the turn, then arrived once each in order after the turn ended.
- A message sent while a draft was in the input box waited and arrived after the draft was cleared, leaving the draft untouched.
- Not shown by this test: whether Codex actually reasoned at the `persistent` level (the test does not read the active level from the screen and uses the machine's default model).

## Rationale

Querying the agents directly avoids maintaining stale combo matrices in Rusterm whenever models or effort levels change. Keeping one cache file per agent avoids cross-agent write races. Allowing unlisted or stale choices with a `not verified` warning avoids blocking work when offline or when a catalog lags behind a release, while refusing confirmed mismatches against a fresh catalog catches typos before creating a worktree or tab.
