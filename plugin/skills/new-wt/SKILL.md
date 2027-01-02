---
name: new-wt
description: Start a separate piece of work in a new git worktree, a new Rusterm tab and a new interactive agent session (claude, agy or codex). Use when the user asks to do something "in a new worktree", "in a new tab" or "in parallel", or to hand off a task to another session.
argument-hint: "[task]"
---

Use this only when authorized or requested by the user for a task that stands on its own and may run beside this session. For a quick question or a small edit, do it here or with a subagent. To start an interactive agent in a folder that already exists (without creating a new worktree), use `rusterm tab open --cwd <dir> --agent claude|agy|codex` instead.

1. Choose a short name, for example `fix-login`. It becomes the worktree and the branch, and both must be new.
2. Preserve the user's requested `--agent` (`claude`, `agy` or `codex`) and optional `--role` (`console`, `worker`, `reviewer` or `planner`). Pass `--agent` explicitly when no `--role` is given so you do not start `claude` by mistake when another agent was requested. With `--role`, CLI flags override the profile's saved role defaults, which override built-in defaults; changing `--agent` drops the role's prior model and effort. Note that `--role planner` writes files and is not a read-only role (`read_only: false`). `--role reviewer` runs read-only when its agent supports it (`claude`, and `codex` unless a rule file allows a command outside the short list) and refuses unsupported agents (`agy`) unless the user explicitly asks for `--writable` (MCP `writable: true`, reporting `read_only: false`); never pass `--writable` on your own. `--model` and `--effort` are optional — omit them unless the user specified them (Haiku/Sonnet/Opus examples apply to Claude only; for `codex`, `--effort` accepts lowercase letters and maps to `-c model_reasoning_effort=<level>`, and `persistent` warns that messages queue; run `rusterm agent models` to inspect available models and efforts). Do not change profile role defaults yourself — only the user changes them.
3. Write the first task into a file. The new session sees nothing of this conversation, so give the goal, the files to read, the limits, and what "done" means.
4. Pick one of the three commands below matching the requested agent (follows the workspace's `worktree_layout`; do not create an agent-private worktree or switch to `--print` mode):

```sh
rusterm wt new <name> --agent claude --model <model> --effort <level> --prompt-file <file> --bg
rusterm wt new <name> --agent agy --model <model> --effort <level> --prompt-file <file> --bg
rusterm wt new <name> --agent codex --model <model> --effort <level> --prompt-file <file> --bg
```

Add `--ws <ws>` for another workspace, `--base <ref>` to start somewhere else than the latest `origin/main`.

5. Check the tab with the id that the command printed. It may wait for an answer, for example whether to trust the folder; tell the user when it does.

```sh
rusterm tab read <id>
```

6. When the command ends with exit code 3, nobody knows whether the tab was opened. Do not run it again. Look first:

```sh
rusterm tab list --json
```

The worktree is there, and the agent may run in its tab already. In a tab that opens late it does not start. Start it in the worktree only when no tab has one, or ask the user.

7. Report the worktree, the branch, the tab and the session name. When the command fails, say what it left in place; delete nothing unless the user asks.
