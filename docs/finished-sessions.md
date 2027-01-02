# Finished sessions: how Rusterm can tell, and what it offers

Issue: #241. Research and proposal, 2026-12-23. No code yet. Planned for after 0.8.1.

The owner asked whether Rusterm can detect that the work of a tab is done (issue closed, pull request merged), and then compact the conversation to save tokens, or close the tab.

## 1. Decisions of the owner, 2026-12-23

| Question | Decision |
|---|---|
| Main action for a finished tab | **Put it to sleep.** Close is the second choice in the menu. Compact is not offered |
| Who acts | Rusterm **marks and suggests only**. The user acts, with one action for all finished tabs. An automatic option may come later |
| Earlier parts | None. Sleep by hand and "Merged" in the Inspector also wait until after 0.8.1 |

"Pull request" below also means a GitLab merge request.

## 2. The rule

The first row that applies wins.

| Level | Condition |
|---|---|
| **Never marked** | A pinned tab, a shell, a tab on the default branch or on a detached `HEAD`, a folder in no repository |
| **In work** | The agent is running, waiting or failed, has sub-tasks, or was used in the last 10 minutes (proposed value); or the folder has changed or untracked files; or the branch has commits that its pull request does not contain |
| **Waits for something outside** | The branch has an open pull request, also a draft |
| **Finished** | The newest pull request of the branch is merged and contains the local `HEAD` |
| **Probably finished** | The pull request was closed without a merge; or there is none, and an issue that is tied to the tab for certain (section 3.2) is closed |
| **In work** | Everything else. Missing evidence is never "finished" |

A lookup that failed (no remote, `gh` missing or signed out, offline) gives no mark. An old "merged" answer stays valid while `HEAD` is the same, because a merge is final.

Only "Finished" is part of the action for all tabs. "Probably finished" is shown and handled one by one.

### Checked by hand against the tabs of this Mac, 2026-12-23

| Tab | Facts | Level |
|---|---|---|
| `bundle-rush`, `context-usage` | Merged, `HEAD` equals the head of the pull request, clean, idle or done | Finished |
| `github-dmg`, `sibling-main` | Merged, `HEAD` is 3 and 2 commits **behind** the head of the pull request (among them "Update branch" on GitHub), clean | Finished |
| `profile-shortcuts` | Pull request #220 is an open draft | Waits for something outside |
| `typing-stalls` | Two merged pull requests, now on a new branch without one, and a question waits | In work |
| `agent-mailbox` | Status done, 2 changed files, no pull request | In work |
| `surface-upgrade` | Status done, clean, no commits, no pull request | In work (no evidence) |
| The console tabs | On `main`, or running | Never marked, or in work |

`typing-stalls` shows why the rule looks at the current branch only: new work on a new branch ends "finished" by itself.

### What a mistake costs

| Mistake | With sleep | With close |
|---|---|---|
| Marked as finished, but is not | The tab loads again when shown. A background command would be lost, which is why a running one blocks the mark | After 60 s the process is gone and the tab has lost its place |
| Finished, but not marked | About 300 MB stay in use | The same |

The first kind is worse, so the rule prefers no mark.

## 3. Signals

### 3.1 Overview

| Signal | Source | Reliable? | Cost and age |
|---|---|---|---|
| State of the pull request | `gh`, `glab` | Yes for merged. Today's lookup asks for `--state=open` only, so a merged one looks like none | Network, see 3.3 |
| Commits that are not in the pull request | Local git against the head commit of the pull request | Yes, also after a squash. If that commit is not in the local repository, only an equal id counts | Local |
| Changed files | `git status`, with `GIT_OPTIONAL_LOCKS=0` | Yes | Local. Only for tabs that pass the other checks |
| State of the agent | OSC 7501 | Good. Claude Code reports a running background shell as working ("1 shell still running") | Already there |
| Question that waits | OSC 7501 `blocked` | Good for permission and choice. **A question in plain text looks like "done"** | Already there |
| Time in the state | `Session.status_since` | Since the last change. It is empty for `idle` and is not kept over a restart, so a time of last use is needed | Small addition |
| Background tasks and wake-ups | `background_tasks` and `session_crons` of the `Stop` hook. The docs name this use: to tell "session is done" from "session is paused waiting for background work" | Good | Needs a hook of Rusterm. A later step |
| Draft in the input box | Only the screen (#238) | Weak | Looked at once, before the action |
| Messages that wait | #34, #96 | Not there yet | |
| Linked issue | See 3.2 | Weak | In the same request |

**`git cherry` and "merged into main" do not work here.** Pull requests are squashed: `git cherry` names 14 commits of `bundle-rush` as not merged, though all of them are. The comparison with the head of the pull request is right for merge, squash and rebase.

### 3.2 Issues

An issue cannot be the main signal in this repository:

- Of the 60 newest pull requests, one has a formal link to an issue (`closingIssuesReferences`). The others say "Part of", "Refs" or "Issue" in the text.
- The owner closes issues by hand, later. #174, #202, #209, #222 and #234 were all open although their pull requests were merged.

So a closed issue only supports a mark, and an open issue does not prevent one. An issue is tied to a tab for certain only by a formal link of the pull request, or when it was given at the start. `rusterm wt new` has no option for that today; `--issue <number>` would be a small addition. A number in free text is not enough.

### 3.3 Requests for 100 tabs

- One GraphQL request can ask for many branches and issues of a repository. Tried with 3 branches and 3 issues: 1 point of 5000 per hour, 0.7 s.
- One request for each repository every 10 minutes is enough. With 5 repositories that is 30 requests an hour, whatever the number of tabs. A larger request may cost more than 1 point; this was not measured.
- Only quiet tabs on another branch than the default are asked for. "Merged" is kept for that commit and not asked again.
- The lookup of the Inspector (selected tab, 60 s) stays as it is.
- `gh event listen` (gh 2.107.0) waits for events without polling. It does not fit: one pull request for each subscription, a limited number for each account, 24 hours, `github.com` only, and missed events are not sent again.

## 4. Compact: almost never

**A session that is idle uses no tokens. Compacting a finished session only costs.**

The docs of Claude Code ([prompt caching](https://code.claude.com/docs/en/prompt-caching)):

> After a break longer than the cache lifetime, there is no cache left to read, so the summarization request reprocesses that history as uncached input. This is why `/compact` costs the most when you resume an old session.

The [costs page](https://code.claude.com/docs/en/costs) says: "`/compact` reads the conversation it summarizes, so compacting a large context is itself a large request."

The cache of the main conversation lives one hour on a subscription within its usage, and five minutes with an API key or usage credits.

### Estimate for 300,000 tokens

[List prices](https://platform.claude.com/docs/en/about-claude/pricing) of Opus 5.6 per million tokens: input $4, one-hour cache write $8, cache read $0.20, output $20. Assumed: a summary of 8,000 tokens, and 40,000 tokens in the context afterwards (the median of 18 compactions on this Mac was 38,603).

| Case | Cost |
|---|---|
| Leave it, let it sleep, or close it, and never return | $0 |
| Compact while the cache is warm | $0.06 + $0.16 = **$0.22** |
| Compact after the cache expired | $1.20 + $0.16 = **$1.36** |
| First message after the cache expired, not compacted | **$2.40** |
| The same, compacted before | $0.32, plus the compaction |

- **After the cache expired,** compacting in advance never helps. When the user returns, `/compact` costs the same then, and it is known that it is needed.
- **While it is warm,** it pays when the chance of a return is above about 11 % (0.22 / (2.40 − 0.32)). A finished session is the one with the smallest chance.
- **Claude Code has this already.** [Idle compaction](https://code.claude.com/docs/en/settings-reference#idlecompaction) is on by default, for a context of 200,000 tokens or more, after about an hour, with the one-hour cache. It does not know whether the work is finished.
- A compaction also loses detail for good. Sleep and close do not.

**Not known:**

- How the limits of a subscription count cache reads against other tokens. The dollars above are API prices.
- Why idle compaction left no record here. `bundle-rush` (309,232 tokens), `context-usage` (306,226), `profile-shortcuts` (347,234) and `sibling-main` (210,126) were idle for 5 to 22 hours, the Mac did not sleep, and no setting turns it off. None has a `compact_boundary` record after its last request.

## 5. Sleep and close

What is saved is memory. On 2026-12-23 this Mac had 152 `claude` processes with about 295 MB each, 43.8 GB in all (sum of the resident sizes; shared memory counts more than once).

| | Sleep | Close (today) |
|---|---|---|
| Memory | Free at once | Free after 60 s |
| Name, place, settings | Stay | Gone from the list |
| Conversation | Resumed when the tab is shown | Resumed by reopening |
| Way back | The tab itself, also after a restart | 60 s live; then the list of closed tabs, which holds 20, opens the newest first and is not saved |
| Many tabs at once | Safe | The 21st pushes out the oldest, and its process is ended at once, without the 60 s |
| Worktree, branch, files | Not touched | Not touched |
| Lost | Background commands, the draft in the input box, the text on the screen | The same after 60 s |

Resuming costs no more tokens than returning to an idle session: the prompt cache is not part of the process, and the docs say that a resumed session reads what is still within its lifetime.

**The 30 days.** Claude Code deletes a conversation that was not used for `cleanupPeriodDays`, 30 by default, without a message. A tab that sleeps longer cannot be resumed. Rusterm must show this before it happens, and must not change the setting by itself. Whether an open, idle session is safe from it is not known.

**Worktrees** are never removed by this feature. A conversation belongs to its folder, so removing the folder makes the resume harder.

### Relation to #217

#217 adds tabs that have a name, a place and a conversation id but no program. A sleeping tab is the same state, reached from a running tab. #217 leaves that out on purpose. It already decides the look (moon icon, dimmer name), the start when the tab is shown, and that text or a message starts the tab. New here:

- Ending Claude Code cleanly, after a last look at the state of section 2 and at the input box. When the input box cannot be read, the tab is left out and named.
- A conversation without a saved id, or one that moved to the background, cannot sleep.
- The reason stays with the tab ("Pull request #211 merged").

## 6. What the user sees

Described only. The artboards come first when the work starts.

- **Tab list:** a small mark on a finished tab, with the reason on hover. "Probably finished" looks different and says why. "Waits for something outside" has no mark, only a line in the Inspector.
- **Sidebar:** the number of finished tabs of a workspace, and one action, "Put 4 finished tabs to sleep".
- **The action** opens a list with name, reason and age, all selected. It is checked again when the user confirms. A tab that changed meanwhile is left out and named.
- **Tab menu:** Sleep, Close, and "Not finished", which removes the mark until the branch or its pull request changes.
- **Inspector:** the pull request line also shows "Merged" and "Closed". Today it is empty then.
- **CLI:** `rusterm tab list --json` gets the level and the reason, and `rusterm tab sleep <id>` is new.

An automatic option can come later as a feature flag with the four levels of `docs/auto-nudge.md`, off by default, for "Finished" and sleep only. Before that, the marks should have been right for some weeks.

## 7. Other agents and hosts

| Case | Behaviour |
|---|---|
| Codex, Antigravity | The same rule. They can sleep only when Rusterm can resume their conversation, which is not checked. Until then: mark and Close |
| GitLab | The same rule with the state, the head commit and the source branch of the merge request. **Not tried:** `glab` is not installed on this Mac. Whether one request can ask for many branches is open |
| No remote | No mark. A merge into the local default branch could be a signal later |
| `gh` missing or signed out, offline | No new marks, and one quiet line as in the Inspector today |
| Several repositories in a workspace | Asked by the repository of the tab's folder, not of the workspace |

## 8. Order of work, after 0.8.1

Each step is useful alone. #217 comes first.

1. The lookup also finds merged and closed pull requests, and the Inspector shows them.
2. Sleep by hand: menu and CLI.
3. The rule, the marks and the reason.
4. The action for all finished tabs.
5. Later: the `Stop` hook, `wt new --issue`, the automatic option.

## 9. Open points

- The 10 minutes of quiet, and the 10 minutes between requests.
- A question in plain text at the end of the last answer looks like "done". Auto-Ask has a classifier for it (`src/auto_nudge.rs`) that could block the mark.
- How Claude Code is ended so that the conversation is complete on disk.
- When the warning about the 30 days appears.
