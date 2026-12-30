# Agent model and effort catalog

Issue: [#516](https://github.com/chrischeng-c4/rusterm/issues/516) (part of [#517](https://github.com/chrischeng-c4/rusterm/issues/517)). Code: `src/agent_catalog.rs`.

Rusterm queries each interactive agent for its available models and reasoning effort levels, caches the last successful answer for offline use, and validates `(agent, model, effort)` selections without hardcoding compatibility tables.

## Sources

| Agent | How the list is read | Parsing |
| --- | --- | --- |
| `agy` | `agy models` (tab-separated) | Names include effort (for example `gemini-helium-high`). Rusterm splits on the final `-` when the suffix is a known effort level (`low`, `medium`, `high`, `xhigh`, `max`). Names that do not split are kept as-is with unknown supported efforts (`efforts_known: false`). |
| `codex` | `codex debug models` (JSON) | Reads `models[].slug`, `display_name`, `supported_reasoning_levels[].effort`, `default_reasoning_level`, and `visibility`. Entries with `visibility: "hide"` are omitted from default listings but remain recognized when explicitly requested. Missing, extra, or differently typed fields are ignored without crashing. |
| `claude` | Built-in small list | Claude Code has no list command. Rusterm keeps a small built-in list of aliases (`fable`, `opus`, `sonnet`, `haiku`) with the five levels in `src/effort.rs`. Any other full model name is allowed and marked `unverified`. |

Only `claude` has a built-in list.

## Query safety and environment

- Queries run off the UI thread with a timeout (10 s) and an output size cap (1 MiB stdout, 16 KiB stderr).
- Concurrent queries for the same agent deduplicate into a single subprocess run.
- External output is untrusted: control characters, empty or `-`-prefixed IDs, whitespace in IDs, and overlong names/display names are rejected or stripped. Model and effort counts are capped.
- Subprocesses look up executables via the existing `PATH` rules and strip tab/session variables (`RUSTERM_*`, such as `RUSTERM_SESSION_ID`).

## Cache and offline behavior

- The last successful result per agent and its UTC timestamp are stored in `agent-catalog.json` inside the channel data folder.
- Writes are atomic (`temp` + `rename` + `sync_all`) with mode `0600`.
- A corrupt or unreadable cache file is treated as missing so startup is never blocked.
- Freshness TTL is **24 hours**. When a cache entry is older than 24 hours, Rusterm tries to refresh it.
- If a query fails (offline, timeout, missing binary, invalid output, or size limit), Rusterm falls back to the last cached entry when available and emits a warning containing the cache date (`YYYY-MM-DD`). If no cache exists, it emits an unavailable warning.

## Validation rules

- Unknown agent names, empty/`-`-prefixed/control-character model names, and invalid effort tokens are rejected before launch.
- When a requested model is in the catalog (including hidden `codex` models) and its supported efforts are known, any unsupported effort is rejected with the model's supported list.
- For `codex`, `--effort <level>` translates to `-c model_reasoning_effort=<level>`. `persistent` is allowed only when the catalog confirms that the specified model supports it.
- Models not listed in the catalog are allowed and labeled `unverified`.
- Stale or offline catalogs warn; they do not block launching.
- Rusterm never silently swaps an agent, model, or effort.

## CLI inspection

```sh
rusterm agent models [--agent claude|agy|codex] [--refresh] [--json]
```

Prints each agent's source (`builtin`, `live`, `cache`, or `unavailable`), cache date, staleness, warnings, and visible models with their supported efforts. Hidden `codex` models are excluded from this display.

## Codex `persistent` measurement

Not yet measured interactively in this branch: the real-agent check of `codex -c model_reasoning_effort=persistent` (and message queueing behavior from [#510](https://github.com/chrischeng-c4/rusterm/issues/510)) requires running the real `codex` binary outside the sandbox.

## Rationale

Querying the agents directly avoids maintaining stale combo matrices in Rusterm whenever models or effort levels change. Caching the last good output keeps validation useful offline while flagging outdated data explicitly. Allowing unlisted names as `unverified` avoids blocking new models before a catalog refreshes, while refusing confirmed invalid combinations catches typos before creating a worktree or tab.
