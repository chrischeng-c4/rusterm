# Many Claude conversations, few at work

**Status: draft, 2026-12-24. A plan, no code. The user has decided the points marked in section 13; the rest is not approved.** The version and the place in an epic are not decided. The screens are only described; artboards come before any of them is built.

Issue: [#277](https://github.com/chrischeng-c4/rusterm/issues/277). Related: [#241](https://github.com/chrischeng-c4/rusterm/issues/241) (finished tabs and sleep, PR #242), [#252](https://github.com/chrischeng-c4/rusterm/issues/252) (mailbox, PR #253), [#217](https://github.com/chrischeng-c4/rusterm/issues/217) ([start when shown](restart-window.md)), [#96](https://github.com/chrischeng-c4/rusterm/issues/96) (deliver when idle).

## 1. The problem

An outside program can serve many conversations with Claude, for example 50, of which two or three work at a time. With one tab for each conversation:

- each `claude` stays in memory, about 300 MB each ([#217](https://github.com/chrischeng-c4/rusterm/issues/217): 111 processes, about 30 GB), and nearly all of them only wait;
- the list of tabs is too long to see which conversation needs the user.

## 2. Recommendation

**A conversation is not a tab.** The outside program starts Claude for one message and lets it end. A tab exists only while the user looks at a conversation or works in it. The user tries A and D by hand before one of them is chosen (step 0). The shorter tab list (step 4) is built first, because it helps in every way. After that Rusterm adds three small things, in this order:

1. Open a conversation by its id in a tab, once and guarded.
2. A command that runs Claude on a conversation only while nothing else has it. Without it, answers get lost without an error (section 4).
3. A list of the conversations that need the user, with **Take over** and **Give back**.

If the user stays with one tab for each conversation, the sleep of #241 and a shorter tab list are the way (section 6).

| Way | Memory for 50 conversations, 3 at work | Who protects against two writers | A question while nobody watches | Rusterm part |
|---|---|---|---|---|
| **A. One run for each message** (`claude -p --resume`), recommended | about 0.9 GB | Nobody today | Refused by rule and reported | Steps 1 to 3 |
| **B. Tabs that sleep** | about 0.9 GB, plus those that are not asleep yet | The guard of Rusterm | Waits in the tab | #241, and section 6 |
| **C. A few sessions for all conversations** | about 0.9 GB | Not needed | Waits | None |
| **D. Background sessions of Claude Code** (`claude --bg`) | about 0.9 GB, plus those used in the last hour | Claude Code | Waits, shown as `blocked` | A list, and `claude attach` in a tab |

The numbers are 3 × 300 MB, not a measurement.

- **C is not recommended.** Contents of different conversations mix, each message carries the history of all of them, and one long answer holds up the others.
- **D was not in the first proposal and deserves a trial.** Claude Code already does much of what is planned here. Section 7 says why it is not the first choice.

## 3. What is there, what is missing

| Need | Today | Missing | Belongs to |
|---|---|---|---|
| A tab without a process | Saved tabs start when they are shown; a text starts them (#217) | Putting a running tab to sleep | **#241**, step 2 |
| Marks for finished work | | The rule about pull requests | **#241**, step 3 |
| Notice that a conversation runs elsewhere | `src/resume_guard.rs` sees tabs, terminals, background jobs and `claude -p` runs | A way for an outside program to ask it | Here, step 2 |
| Open a conversation by id | `tab open --cmd "claude --resume <id>"` types the line **without the guard** | The guarded form | Here, step 1 |
| Attach to a background job | The notice of the tab names the job and the line `claude attach <id>` | A list of such jobs | Here, step 5 |
| Find a tab in a long list | ⌘P searches all tabs, ⌘J goes to the next one that waits, tabs sort by status | Folding quiet tabs away | Here, step 4 |
| Messages between agents, answers to an outside program | `msg send` types into a terminal | Mailbox, addresses, allowed pairs | **#252** |
| Typing only when a tab is idle | `--when-idle` changes nothing | The gate | **#96** |

**What must not be planned twice**

- **Sleep** itself: ending Claude cleanly, the look at the input box, the warning about 30 days. All of it is #241.
- **Text between agents** is #252. In way A no mailbox is needed: the program passes the message when it starts the run, and reads the answer from its output. The list in step 3 carries a state, never a message.
- #231 (input waits for `rustermd`) is about keys of a tab and does not overlap.
- Hive runs task graphs in git worktrees and is off by default. It does not fit conversations.

**#241 does not cover this case by itself.** Its marks need a merged pull request, and it never marks a tab on the default branch or outside a repository. A conversation that only waits is not finished work. The sleep can be reused, the rule cannot.

## 4. Two writers on one conversation

The docs of Claude Code say: "If you resume the same session in two terminals or two `claude -p` runs at the same time, both write to one transcript. When you resume that session later, messages from one of them can be missing." ([sessions](https://code.claude.com/docs/en/sessions#branch-a-session))

Tried with a stand-in for the API (section 9):

| Situation | What Claude Code 2.1.358 did |
|---|---|
| A second `claude -p --resume` while the first one works | Both answered with success. **The message of the second one was gone from the conversation afterwards** |
| `claude -p --resume` while a terminal has the conversation open and idle | It answered with success. **The message was gone** after the terminal went on |
| `claude --resume` in a terminal while a `-p` run works | It opened, without the answer that was on its way. One line says that the conversation is open elsewhere |
| `claude -p --resume` while a **background session** has it | Refused, exit code 1, nothing written |
| `claude --bg --resume` while a background session has it | It started **a copy with a new id**, and said so |

So "pause while the user has it" is not a courtesy. Without it, answers are sent that the conversation does not know.

### Can Rusterm find a conversation that runs without a tab?

- **While it runs: yes.** A `-p` run writes a session file with its conversation id, and the guard counts it as held. This file is not documented. The supported way is `claude agents --json`; in the trial it listed the `-p` run too, which the docs do not promise.
- **Between two runs: no.** There is no process, only a transcript. Rusterm does not search transcripts: it could not tell which ones matter, and they are private. It knows such a conversation only when it is told (step 3).
- **Each login has its own folder.** A conversation belongs to one Rusterm profile, and the program has to use the same one.

### Taking over and giving back

There is no stored "taken" flag that can be left behind. **A living Claude is the hold.** A lock for each conversation closes the gap between the check and the start.

1. The user presses **Take over**, or something runs `rusterm tab open --resume <id>`. If a tab has the conversation, it is shown.
2. If a run is at work, the tab says so and waits for its end. It is not stopped: a stopped run leaves its turn unfinished.
3. The guard looks, and `claude --resume <id>` starts in the tab.
4. From now on `rusterm conversation run` refuses with an exit code of its own. The outside program keeps its messages.
5. **Give back** ends Claude in the tab and closes the tab. Ending Claude or closing the tab does the same; a closed tab lives for 60 s, and so long the conversation is still taken.
6. The next run continues with everything that was said in the tab.

Limits:

- An outside program that does not use the command is not stopped. Rusterm can only refuse its own side.
- After "Stop all", a crash or a restart of the Mac nothing holds the conversation, and automatic answers go on. The tab stays, not started, and resumes the newest state when it is shown.
- What Claude says in the tab is not sent anywhere by Rusterm. Whether the program sends it on is its own matter.
- A tab that stays open keeps the conversation paused. The list shows since when.

## 5. Permissions when nobody watches

**The user decides before the run, with rules. No text in a conversation is an approval**, and Rusterm never answers a permission question.

| Way | What happens | Fits |
|---|---|---|
| Rules and `--permission-mode dontAsk`, or `--permission-prompts none` | What is allowed runs, everything else is refused, and the run goes on. The result lists the refusals in `permission_denials` | **First version.** The program reports "needs the user: permission" |
| A hook that answers `defer` | The run ends at that call and the call stays open. A later `-p --resume` can allow or deny it | Later. How a terminal goes on with such a call is not documented |
| `--permission-prompt-tool` | The program answers. The run waits meanwhile, and keeps its memory and its place | Programs with a screen of their own |
| `auto` mode | A classifier decides | Not alone, when people other than the user write in the conversation |

Three points that are easy to miss:

- **`-p` skips the question whether the folder is trusted.** Only trusted folders may be used.
- **A takeover does not keep the limits of the run.** `--tools`, `--allowedTools` and `--disallowedTools` have to be passed again. In the trial, a terminal after a run in `dontAsk` started in `auto`. So limits belong into the settings of the folder, not into flags. This matters most when strangers have written in the conversation. **It holds today, before any step of this plan exists:** whoever resumes such a conversation in a terminal by hand should first put the limits of its runs into the settings of the folder, because the terminal may start in `auto`.
- **Without a person there is no `AskUserQuestion`** with `--permission-prompts none`. Questions come as plain text, and the program has to recognize them or ask for a structured result (`--json-schema`).

## 6. Way B: tabs that sleep

Smallest Rusterm part, after sleep by hand exists (#241, step 2):

- **Sleep when quiet.** A setting for each tab or workspace, off by default: a tab that was quiet for a chosen time goes to sleep, with all the conditions of #241 (no draft, no question, nothing in the background).
- **A shorter list.** The tabs in use stay visible, and the quiet ones are folded into one line. This is useful without any other step, and it is built first: [quiet-tabs.md](quiet-tabs.md).

Limits that stay:

- Text that wakes a tab waits 60 s at most, then it has failed. Held texts are not saved, and the window has to be open.
- Texts start tabs without a limit: 40 texts for 40 sleeping tabs start 40 Claudes. Only pinned tabs start in groups of 4. This way needs a limit too.
- The outside program types into a terminal and gets no answer back. A question that waits blocks the next text.
- The tabs stay, so there are still 50 of them.

## 7. Way D: background sessions of Claude Code

Claude Code can run sessions without a terminal ([agent view](https://code.claude.com/docs/en/agent-view), a research preview). Its supervisor may stop a session that is finished or waits for the next message and had nobody attached for an hour, and starts it again when needed. `claude agents --json --all` is the supported way to read the states, with `blocked` and the reason. `claude attach` opens the running session itself, so taking over needs no second process.

| Better than A | Worse than A |
|---|---|
| Claude Code itself refuses a second writer (tried) | The next message needs `claude stop` first, else it goes to a copy with a new id (tried) |
| A permission question waits for the user and is listed | No documented field says that the user is attached, so the program could stop a session that the user has open |
| Rusterm needs no report from the program | No structured answer. The session has to send it with a tool, or a `Stop` hook has to pass it on |
| Attach and detach are take over and give back | Up to an hour of memory after each message, unless it is stopped; more small requests to the model for names and summaries |
| | A research preview: it may change |

It is the better way when most conversations need permissions from the user. When most are question and answer, A is simpler. The list of step 3 is made so that both can fill it.

## 8. What stays with the outside program

- Receiving and sending messages, and the map from its conversations to Claude ids. It can choose the id with `--session-id`.
- The queue: one run at a time for each conversation, a limit for all together, and trying again after "taken".
- The rules for permissions, and what counts as "needs the user".
- **A new conversation for each question or topic**, with the standing knowledge in a file. This is right, for three reasons: contents stay apart, a short history costs less with each message, and nothing depends on one old transcript. The file should be the `CLAUDE.md` of the folder or one that Claude is told to read. Text from `--append-system-prompt` is recorded with the first request, and a later change does not reach that conversation before it is compacted.
- **The 30 days.** Claude Code deletes a conversation that was not used for `cleanupPeriodDays`. What has to stay belongs into the file.

A run costs no more tokens than a message to an open session: the prompt cache is not part of the process, and `-p` runs use the same lifetime (one hour on a subscription within its usage). Starting took about 0.4 s in the trial, without MCP servers, hooks or a long history. With them it takes longer; this was not measured.

## 9. Facts about Claude Code, and where they come from

Version 2.1.358, 2026-12-24. **Tried** means: with a temporary home and configuration folder, a made-up key and a stand-in for the API on this Mac. No real conversation, setting or account was used.

| Fact | Source |
|---|---|
| `-p --resume <id>` continues the conversation under the same id | [headless](https://code.claude.com/docs/en/headless#continue-conversations); tried |
| `-p` sessions are not in the picker of `claude --resume`, but open by id | [sessions](https://code.claude.com/docs/en/sessions#where-the-session-picker-looks); by id tried |
| Two writers lose messages; the cases of section 4 | [sessions](https://code.claude.com/docs/en/sessions#branch-a-session); tried |
| `-p` waits for background work, 10 minutes by default and longer for some kinds | [headless](https://code.claude.com/docs/en/headless#background-tasks-at-exit); not tried |
| `SIGTERM` leaves the turn unfinished | [headless](https://code.claude.com/docs/en/headless#stop-a-run-with-sigterm); not tried |
| `dontAsk`, `--permission-prompts none`, `permission_denials` | [headless](https://code.claude.com/docs/en/headless#turn-off-permission-prompts-in-unattended-runs), `claude --help`; not tried |
| `defer`, only with `-p` | [hooks](https://code.claude.com/docs/en/hooks#defer-a-tool-call-for-later); not tried |
| Flags for tools are not restored on resume | [sessions](https://code.claude.com/docs/en/sessions#flags-to-pass-again-when-you-resume); not tried |
| A terminal after a `-p` run in `dontAsk` or `acceptEdits` started in `auto` | Tried, without settings of a user |
| `claude agents --json` lists interactive and background sessions | [agent view](https://code.claude.com/docs/en/agent-view#list-sessions-as-json); tried. That it lists `-p` runs: tried only |
| The supervisor may stop a quiet session after an hour | [agent view](https://code.claude.com/docs/en/agent-view#the-supervisor-process); not tried |
| `sessions/<pid>.json` and its fields | Not documented; read by `src/claude_session.rs`; tried |

## 10. What the user sees with 50 conversations

Described only.

- **Sidebar:** one row, `Conversations`, with the number of those that need the user. No row and no tab for each conversation. Without a reported conversation the row is not there.
- **The page:** a search field and four groups. `Needs you` (3) is open, with name, reason (permission, question, error) and since when, the oldest first. `Working` (2). `You have it` (1), with since when. `Quiet` (44) is folded to one line.
- **A row** has one action: **Take over**, or **Show tab** when a tab has it. No text of the conversation is shown.
- **In the tab** a line says `You have this conversation. Automatic answers are paused.` with **Give back**. While a run is at work: `Claude is answering. This tab opens when it is done.`
- **Notification:** one for a conversation that starts to need the user. Several within a short time become one.
- **An outside program that is gone:** a state that was not renewed for a day is shown as old, not as true.

## 11. Steps

Each one is useful alone and can be the last one.

| Step | What | Useful because | Needs |
|---|---|---|---|
| **0** | A trial of A and D by hand, with test conversations | Shows how often a permission question comes up, which decides between A and D | Nothing |
| **1** | `rusterm tab open --resume <id>`, also in MCP: shows the tab that has it, else waits for a run, asks the guard and opens it | Any conversation can be opened by id without a second writer | Text of the tab while it waits: artboard |
| **2** | `rusterm conversation run <id> -- <program> …`: takes the lock, asks the guard, runs, and refuses with its own exit codes for "taken", "at work" and "cannot tell". Works with the window closed | Ends the silent loss of section 4 | Step 1 shares the lock |
| **3** | `rusterm conversation report <id> …` and the page with Take over and Give back | The user sees the 3 of 50 that need them | Artboards |
| **4, built first** | Quiet tabs are folded ([quiet-tabs.md](quiet-tabs.md), [#279](https://github.com/chrischeng-c4/rusterm/issues/279)) | Helps everyone with many tabs, also without A | Artboards |
| **5** | Background sessions of Claude Code in the same page | Way D without a report | Step 0 says that it is worth it |
| **B** | Sleep when quiet, and a limit for tabs that texts start | Way B | #241, step 2 |

**Step 3 keeps little:** id, profile, folder, name, state, reason, time. No text of a message, in a file that only the user can read. Any program of the same macOS user can write it, as with the mailbox ([#252](https://github.com/chrischeng-c4/rusterm/issues/252)), so a report never starts or permits anything. It only shows a row.

## 12. Acceptance criteria

With a stand-in for `claude` and made-up folders; no test reads the real `~/.claude` (#183).

**Step 1**
- [ ] A conversation without a tab opens in one tab, in the given folder and profile. A second call shows the same tab and starts nothing.
- [ ] While a `-p` run has the conversation, no second `claude` starts. The tab opens it after the run has ended, once.
- [ ] A conversation in another terminal is not opened, and the answer says why. For a background session it names `claude attach`.
- [ ] An id that is not valid is refused before anything is typed.

**Step 2**
- [ ] Of 20 calls at the same time for one conversation, one program runs at a time.
- [ ] While a tab, a terminal or a background session has the conversation, the program is not started, and the exit code says "taken".
- [ ] When the guard cannot tell, the program is not started, with another exit code.
- [ ] A tab that is opened between the check and the start of the program waits, and the other way round.
- [ ] The lock is free after the command or its program was killed, and not while the program still runs.
- [ ] Output, input and exit code of the program pass unchanged. It works with the window closed.

**Step 3**
- [ ] 50 reported conversations make no tab and no process.
- [ ] The groups and their numbers follow the reports; `Needs you` is ordered by the time of waiting.
- [ ] Take over opens the conversation as in step 1. Give back ends Claude, and the next `conversation run` starts.
- [ ] A report with an unknown state or a text that is too long is refused. No report starts a program.
- [ ] A state that is older than a day is shown as old.
- [ ] The window reads the file on a worker thread.

**Step 4:** in [quiet-tabs.md](quiet-tabs.md) and #279.

**Way B**
- [ ] A tab goes to sleep only after the chosen time and only when #241 allows it. The setting is off by default.
- [ ] 40 texts for 40 sleeping tabs start no more than the limit at a time, and none is lost because it waited for its turn.

## 13. Decisions of the user

| # | Decision | Result |
|---|---|---|
| 1 | A, B or D | **Try A and D by hand first, then decide between them** (step 0). 2026-12-24 |
| 2 | Messages that arrive while the user has the conversation | **They wait until it is given back.** 2026-12-24 |
| 3 | Giving back | **Only by the user. Not by time.** 2026-12-24 |
| 4 | A permission question without the user | **Refused, the run goes on, and the user is told ("Needs you").** 2026-12-24 |
| 5 | The list shows names and reasons, no text | Open. Recommendation: yes |
| 6 | Which step is built first | **Step 4**, the shorter tab list: [#279](https://github.com/chrischeng-c4/rusterm/issues/279), [quiet-tabs.md](quiet-tabs.md). 2026-12-24 |
| 7 | Version, and place in an epic | Step 4: the version after 0.9.0, 2026-12-24. The other steps and the epic are open |

## 14. Open points

- The guard watches a conversation for 2 s when it was written in the last minute. For quick messages `conversation run` should know that the last writer was its own run.
- How the tab gets the profile of a conversation when the program gives none.
- Codex and Antigravity: the guard knows only Claude Code. Steps 3 and 4 do not depend on it.
- Memory of a `-p` run at work was not measured; about 300 MB is the size of an open session.
